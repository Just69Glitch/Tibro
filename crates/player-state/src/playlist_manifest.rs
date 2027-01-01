//! Bounded durable occurrence collection, independent of playback histories.
use crate::{
    Error, ItemId, Recovery, Store, corrupt, field,
    playlist::{
        AppendItem, Direction, MAX_PLAYLIST_ITEMS, PlaylistError, SortKey, SortMode, validate_item,
    },
    string, uint,
};
use serde_json::Value;
use std::{
    collections::HashSet,
    io::{self, Write},
};

pub const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
pub(super) const OWNED: [&str; 3] = [
    "playlist.json",
    "playlist.previous.json",
    "playlist.pending.json",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistManifest {
    pub rows: Vec<AppendItem>,
    pub sort: SortMode,
    pub selected: Option<ItemId>,
}
impl PlaylistManifest {
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_rows()
            .map_err(|error| corrupt(&error.to_string()))?;
        self.write(&mut BoundedWriter::counting())
    }
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate_rows()
            .map_err(|error| corrupt(&error.to_string()))?;
        let mut out = BoundedWriter {
            len: 0,
            bytes: Some(Vec::new()),
        };
        self.write(&mut out)?;
        Ok(out.bytes.expect("encoding writer owns bytes"))
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        crate::preflight_with_limit(bytes, MAX_PLAYLIST_ITEMS)?;
        let value: Value =
            serde_json::from_slice(bytes).map_err(|error| corrupt(&error.to_string()))?;
        let version = uint(field(&value, "version")?)?;
        if version != 1 {
            return Err(Error::UnsupportedVersion(version));
        }
        exact_fields(&value, &["version", "rows", "sort", "selected"])?;
        let rows = crate::array(field(&value, "rows")?, MAX_PLAYLIST_ITEMS)?
            .iter()
            .map(|row| {
                exact_fields(row, &["id", "path", "name"])?;
                Ok(AppendItem {
                    id: ItemId(string(field(row, "id")?)?),
                    path: string(field(row, "path")?)?.into(),
                    name: match field(row, "name")? {
                        Value::Null => None,
                        name => Some(string(name)?),
                    },
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let result = Self {
            rows,
            sort: parse_sort(
                field(&value, "sort")?
                    .as_str()
                    .ok_or_else(|| corrupt("expected sort string"))?,
            )?,
            selected: match field(&value, "selected")? {
                Value::Null => None,
                selected => Some(ItemId(string(selected)?)),
            },
        };
        result.validate()?;
        Ok(result)
    }
    pub(crate) fn validate_rows(&self) -> Result<(), PlaylistError> {
        if self.rows.len() > MAX_PLAYLIST_ITEMS {
            return Err(PlaylistError::CapacityExceeded);
        }
        let mut ids = HashSet::with_capacity(self.rows.len());
        for row in &self.rows {
            validate_item(&row.id, &row.path, row.name.as_deref())?;
            if !ids.insert(row.id.0.as_str()) {
                return Err(PlaylistError::DuplicateItemId);
            }
        }
        if let Some(selected) = &self.selected
            && !ids.contains(selected.0.as_str())
        {
            return Err(PlaylistError::MissingItem);
        }
        Ok(())
    }
    fn write(&self, writer: &mut BoundedWriter) -> Result<(), Error> {
        self.write_json(writer)
            .map_err(|_| Error::Bounds("playlist manifest exceeds 2 MiB"))
    }
    fn write_json(&self, writer: &mut BoundedWriter) -> io::Result<()> {
        writer.write_all(b"{\"version\":1,\"rows\":[")?;
        for (index, row) in self.rows.iter().enumerate() {
            if index != 0 {
                writer.write_all(b",")?;
            }
            writer.write_all(b"{\"id\":")?;
            write_string(writer, &row.id.0)?;
            writer.write_all(b",\"path\":")?;
            // validate_rows established Unicode and text bounds before writing.
            write_string(writer, row.path.to_str().expect("validated manifest path"))?;
            writer.write_all(b",\"name\":")?;
            match &row.name {
                Some(name) => write_string(writer, name)?,
                None => writer.write_all(b"null")?,
            }
            writer.write_all(b"}")?;
        }
        writer.write_all(b"],\"sort\":")?;
        write_string(writer, sort_string(self.sort))?;
        writer.write_all(b",\"selected\":")?;
        match &self.selected {
            Some(id) => write_string(writer, &id.0)?,
            None => writer.write_all(b"null")?,
        }
        writer.write_all(b"}")
    }
}

fn exact_fields(value: &Value, fields: &[&str]) -> Result<(), Error> {
    let object = value
        .as_object()
        .ok_or_else(|| corrupt("expected manifest object"))?;
    if object.len() != fields.len() || fields.iter().any(|field| !object.contains_key(*field)) {
        return Err(corrupt("invalid manifest object fields"));
    }
    Ok(())
}
fn sort_string(mode: SortMode) -> &'static str {
    match mode {
        SortMode::Custom => "custom",
        SortMode::Sorted(SortKey::Name, Direction::Ascending) => "name-asc",
        SortMode::Sorted(SortKey::Name, Direction::Descending) => "name-desc",
        SortMode::Sorted(SortKey::Size, Direction::Ascending) => "size-asc",
        SortMode::Sorted(SortKey::Size, Direction::Descending) => "size-desc",
        SortMode::Sorted(SortKey::Date, Direction::Ascending) => "date-asc",
        SortMode::Sorted(SortKey::Date, Direction::Descending) => "date-desc",
        SortMode::Sorted(SortKey::Readiness, Direction::Ascending) => "readiness-asc",
        SortMode::Sorted(SortKey::Readiness, Direction::Descending) => "readiness-desc",
    }
}
fn parse_sort(value: &str) -> Result<SortMode, Error> {
    Ok(match value {
        "custom" => SortMode::Custom,
        "name-asc" => SortMode::Sorted(SortKey::Name, Direction::Ascending),
        "name-desc" => SortMode::Sorted(SortKey::Name, Direction::Descending),
        "size-asc" => SortMode::Sorted(SortKey::Size, Direction::Ascending),
        "size-desc" => SortMode::Sorted(SortKey::Size, Direction::Descending),
        "date-asc" => SortMode::Sorted(SortKey::Date, Direction::Ascending),
        "date-desc" => SortMode::Sorted(SortKey::Date, Direction::Descending),
        "readiness-asc" => SortMode::Sorted(SortKey::Readiness, Direction::Ascending),
        "readiness-desc" => SortMode::Sorted(SortKey::Readiness, Direction::Descending),
        _ => return Err(corrupt("unsupported manifest sort")),
    })
}
// Count-only validation avoids cloning/allocating an oversized collection just
// to discover its aggregate limit. Encoding retains at most the same byte cap.
struct BoundedWriter {
    len: usize,
    bytes: Option<Vec<u8>>,
}
impl BoundedWriter {
    fn counting() -> Self {
        Self {
            len: 0,
            bytes: None,
        }
    }
}
impl Write for BoundedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_MANIFEST_BYTES - self.len {
            return Err(io::Error::other("manifest byte budget"));
        }
        self.len += bytes.len();
        if let Some(out) = &mut self.bytes {
            out.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn write_string(writer: &mut BoundedWriter, value: &str) -> io::Result<()> {
    serde_json::to_writer(writer, value).map_err(io::Error::other)
}

pub struct LoadedPlaylistManifest {
    pub document: PlaylistManifest,
    pub recovery: Recovery,
}
impl Store {
    pub fn load_playlist_manifest(&self) -> Result<LoadedPlaylistManifest, Error> {
        let (document, recovery) = self.load_family(&OWNED, PlaylistManifest::decode)?;
        Ok(LoadedPlaylistManifest { document, recovery })
    }
    pub fn save_playlist_manifest(&mut self, document: &PlaylistManifest) -> Result<(), Error> {
        self.ensure_open()?;
        let bytes = document.encode()?;
        self.check_owned_paths(&OWNED)?;
        let mut paths = HashSet::with_capacity(document.rows.len());
        for row in &document.rows {
            if paths.insert(row.path.as_path()) {
                self.check_source_path(&row.path)?;
            }
        }
        // A bounded reader cannot establish the version of an oversized future
        // document. Preserve such manifest files instead of rotating over them.
        self.save_family(
            &OWNED,
            &bytes,
            |bytes| PlaylistManifest::decode(bytes).map(|_| ()),
            true,
        )
    }
}
