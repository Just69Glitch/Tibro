//! Films by what is in them, because names and folders change, and the marks that belong to them.
use crate::{
    Error, MAX_DOCUMENT, SourceIdentity, Store, corrupt,
    format::{
        array, boolean, field, optional, parse_source, preflight_with_limit, source_value, string,
        uint,
    },
    read_bounded_document,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

pub(super) const OWNED: [&str; 3] = ["films.json", "films.previous.json", "films.pending.json"];
/// Of those without marks, as many as the state remembers. What somebody marked stays.
const MAX_UNMARKED: usize = 256;
const MAX_FILMS: usize = 4000;
pub const MAX_MARKS: usize = 1000;
/// In bytes.
pub const MAX_MARK_NAME: usize = 400;
pub const MARK_ICONS: u8 = 24;
/// Marks had a number from this list before they could have any colour. 0 is a chapter.
pub const USUAL_MARK_COLORS: [[u8; 3]; 12] = [
    [0xe2, 0xb8, 0x66],
    [0xe5, 0x60, 0x4d],
    [0x4c, 0xaf, 0x6e],
    [0x4a, 0x9f, 0xe0],
    [0xa7, 0x79, 0xe0],
    [0xe0, 0x7a, 0xb0],
    [0xee, 0x8a, 0x3c],
    [0xf4, 0xe0, 0x4d],
    [0xa6, 0xd5, 0x4a],
    [0x35, 0xbf, 0xb3],
    [0x5f, 0x6e, 0xe6],
    [0xa3, 0xad, 0xb8],
];
const PIECE: u64 = 64 * 1024;
const PIECES: u64 = 5;

/// A place in a film that has a name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mark {
    pub at_ms: u64,
    pub name: String,
    /// Without one it is a chapter.
    pub color: Option<[u8; 3]>,
    /// Its shape, 0 is a dot.
    pub icon: u8,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    /// In the order of the film.
    pub list: Vec<Mark>,
    /// The chapters of the film were changed: they are in the list, and those in the file no
    /// longer count.
    pub chapters_edited: bool,
}
impl Marks {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
    fn check(&self) -> Result<(), Error> {
        if self.list.len() > MAX_MARKS {
            return Err(Error::Bounds("a film has at most 1000 marks"));
        }
        for mark in &self.list {
            if mark.name.len() > MAX_MARK_NAME
                || mark.name.contains('\0')
                || mark.icon >= MARK_ICONS
            {
                return Err(corrupt("invalid mark"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Film {
    identity: SourceIdentity,
    print: String,
    marks: Marks,
}
/// The one used last comes last.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Films(Vec<Film>);

/// The same for the same content, wherever the file is. Reads a few pieces, not the whole film.
pub fn film_print(path: &Path) -> Result<String, Error> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut hash = Sha256::new();
    hash.update(len.to_le_bytes());
    if len <= PIECE * PIECES {
        std::io::copy(&mut file.take(PIECE * PIECES), &mut hash)?;
    } else {
        let mut piece = vec![0; PIECE as usize];
        for at in 0..PIECES {
            file.seek(SeekFrom::Start((len - PIECE) / (PIECES - 1) * at))?;
            file.read_exact(&mut piece)?;
            hash.update(&piece);
        }
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

impl Films {
    pub fn knows(&self, film: &SourceIdentity) -> bool {
        self.0.iter().any(|known| known.identity == *film)
    }
    /// Whether it is worth looking into the file.
    pub fn maybe_moved(&self, film: &SourceIdentity) -> bool {
        !self.knows(film) && (self.0.iter()).any(|known| known.identity.byte_len == film.byte_len)
    }
    /// Where the same film was last.
    pub fn find(&self, print: &str) -> Option<&SourceIdentity> {
        let known = self.0.iter().rfind(|known| known.print == print);
        known.map(|known| &known.identity)
    }
    pub fn marks(&self, film: &SourceIdentity) -> Marks {
        let known = (self.0.iter()).rfind(|known| known.identity.same_film(film));
        known.map(|known| known.marks.clone()).unwrap_or_default()
    }
    /// Under its new name it has the marks from before.
    pub fn add(&mut self, film: SourceIdentity, print: String) {
        let marks = (self.0.iter())
            .rfind(|known| known.identity.same_film(&film) || known.print == print)
            .map(|known| known.marks.clone())
            .unwrap_or_default();
        self.0.retain(|known| {
            known.identity != film
                // The file has other content now. What nobody marked need not be kept.
                && !(known.identity.canonical_path == film.canonical_path && known.marks.is_empty())
        });
        self.0.push(Film {
            identity: film,
            print,
            marks,
        });
    }
    /// The file is no longer where it was.
    pub fn drop_place(&mut self, film: &SourceIdentity) {
        self.0.retain(|known| known.identity != *film);
    }
    /// The film has to be known.
    pub fn set_marks(&mut self, film: &SourceIdentity, mut marks: Marks) -> Result<(), Error> {
        marks.list.sort_by_key(|mark| mark.at_ms);
        marks.check()?;
        let known = (self.0.iter_mut()).find(|known| known.identity == *film);
        known
            .ok_or_else(|| corrupt("marks of an unknown film"))?
            .marks = marks;
        Ok(())
    }
    /// The places of a film and of its copies.
    pub fn copies(&self, film: &SourceIdentity) -> Vec<SourceIdentity> {
        let mine = |known: &&Film| {
            known.identity.same_film(film) || known.identity.canonical_path == film.canonical_path
        };
        let prints: Vec<&str> = (self.0.iter().filter(mine))
            .map(|known| known.print.as_str())
            .collect();
        let copies = (self.0.iter()).filter(|known| prints.contains(&known.print.as_str()));
        copies.map(|known| known.identity.clone()).collect()
    }

    fn encode(&mut self) -> Result<Vec<u8>, Error> {
        loop {
            let films: Vec<Value> = (self.0.iter())
                .map(|film| {
                    let marks: Vec<Value> = (film.marks.list.iter())
                        .map(|m| {
                            let color = (m.color).map_or(json!(0), |[r, g, b]| {
                                json!(format!("#{r:02x}{g:02x}{b:02x}"))
                            });
                            json!({"at_ms":m.at_ms,"name":m.name,"color":color,"icon":m.icon})
                        })
                        .collect();
                    json!({
                        "source": source_value(&film.identity),
                        "print": film.print,
                        "marks": marks,
                        "chapters_edited": film.marks.chapters_edited,
                    })
                })
                .collect();
            let bytes = serde_json::to_vec(&json!({"version":1,"films":films}))
                .map_err(|error| corrupt(&error.to_string()))?;
            let unmarked = (self.0.iter()).filter(|film| film.marks.is_empty()).count();
            if unmarked <= MAX_UNMARKED && self.0.len() <= MAX_FILMS && bytes.len() <= MAX_DOCUMENT
            {
                return Ok(bytes);
            }
            // The oldest go, several at a time, but never what somebody marked.
            let (mut too_many, before) = (
                unmarked.saturating_sub(MAX_UNMARKED).max(unmarked / 20 + 1),
                self.0.len(),
            );
            self.0.retain(|film| {
                let goes = too_many > 0 && film.marks.is_empty();
                too_many -= usize::from(goes);
                !goes
            });
            if self.0.len() == before {
                return Err(Error::Bounds("there is no room for more marks"));
            }
        }
    }
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        preflight_with_limit(bytes, 4096)?;
        let value: Value =
            serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
        let version = uint(field(&value, "version")?)?;
        if version != 1 {
            return Err(Error::UnsupportedVersion(version));
        }
        let film = |value: &Value| {
            let print = string(field(value, "print")?)?;
            if print.len() != 64 || !print.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(corrupt("invalid film print"));
            }
            let small =
                |value: &Value| u8::try_from(uint(value)?).map_err(|_| corrupt("invalid mark"));
            let mark = |value: &Value| {
                Ok(Mark {
                    at_ms: uint(field(value, "at_ms")?)?,
                    name: string(field(value, "name")?)?,
                    color: color(field(value, "color")?)?,
                    // Marks had no shape at first.
                    icon: optional(value, "icon", small)?.unwrap_or(0),
                })
            };
            let marks = Marks {
                list: array(field(value, "marks")?, MAX_MARKS)?
                    .iter()
                    .map(mark)
                    .collect::<Result<_, Error>>()?,
                chapters_edited: boolean(field(value, "chapters_edited")?)?,
            };
            marks.check()?;
            Ok(Film {
                identity: parse_source(field(value, "source")?)?,
                print,
                marks,
            })
        };
        let films = array(field(&value, "films")?, MAX_FILMS)?;
        Ok(Self(films.iter().map(film).collect::<Result<_, Error>>()?))
    }
}

fn color(value: &Value) -> Result<Option<[u8; 3]>, Error> {
    let wrong = || corrupt("invalid mark");
    let Some(text) = value.as_str() else {
        let usual = match uint(value)? {
            0 => return Ok(None),
            number => usize::try_from(number - 1).map_err(|_| wrong())?,
        };
        return (USUAL_MARK_COLORS.get(usual).copied().map(Some)).ok_or_else(wrong);
    };
    let digits = text.strip_prefix('#').filter(|digits| digits.len() == 6);
    let number = digits.and_then(|digits| u32::from_str_radix(digits, 16).ok());
    let [_, r, g, b] = number.ok_or_else(wrong)?.to_be_bytes();
    Ok(Some([r, g, b]))
}

fn read(path: &Path) -> Result<Option<Films>, Error> {
    read_bounded_document(path, MAX_DOCUMENT, "film list exceeds 2 MiB", Films::decode)
}

impl Store {
    pub fn load_films(&self) -> Result<Films, Error> {
        self.ensure_open()?;
        let primary = match read(&self.directory.join(OWNED[0])) {
            Ok(Some(films)) => return Ok(films),
            missing_or_corrupt @ (Ok(None) | Err(Error::Corrupt(_))) => missing_or_corrupt,
            Err(error) => return Err(error),
        };
        match read(&self.directory.join(OWNED[1]))? {
            Some(films) => Ok(films),
            None => primary.map(Option::unwrap_or_default),
        }
    }
    pub fn save_films(&mut self, films: &mut Films) -> Result<(), Error> {
        let bytes = films.encode()?;
        self.check_owned_paths(&OWNED)?;
        self.save_family_with_reader(
            &OWNED,
            &bytes,
            |path| read(path).map(|films| films.map(|_| ())),
            true,
        )
    }
}
