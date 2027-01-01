//! What tracks and subtitles are called in the panels.
use super::*;
use crate::words::{key, say};
use player_core::{audio_policy::PreferredLanguage, subtitle_policy::SubtitleFileName};

/// Languages in their own words, so they need no translation.
const LANGUAGES: [(&str, &str); 49] = [
    ("ar", "العربية"),
    ("az", "Azərbaycanca"),
    ("bg", "Български"),
    ("bn", "বাংলা"),
    ("cs", "Čeština"),
    ("da", "Dansk"),
    ("de", "Deutsch"),
    ("el", "Ελληνικά"),
    ("en", "English"),
    ("es", "Español"),
    ("et", "Eesti"),
    ("fa", "فارسی"),
    ("fi", "Suomi"),
    ("fr", "Français"),
    ("he", "עברית"),
    ("hi", "हिन्दी"),
    ("hr", "Hrvatski"),
    ("hu", "Magyar"),
    ("hy", "Հայերեն"),
    ("id", "Bahasa Indonesia"),
    ("it", "Italiano"),
    ("ja", "日本語"),
    ("ka", "ქართული"),
    ("kk", "Қазақша"),
    ("ko", "한국어"),
    ("lt", "Lietuvių"),
    ("lv", "Latviešu"),
    ("ms", "Bahasa Melayu"),
    ("nl", "Nederlands"),
    ("no", "Norsk"),
    ("pl", "Polski"),
    ("pt", "Português"),
    ("ro", "Română"),
    ("ru", "Русский"),
    ("sk", "Slovenčina"),
    ("sl", "Slovenščina"),
    ("sr", "Српски"),
    ("sv", "Svenska"),
    ("sw", "Kiswahili"),
    ("ta", "தமிழ்"),
    ("te", "తెలుగు"),
    ("th", "ไทย"),
    ("tl", "Tagalog"),
    ("tr", "Türkçe"),
    ("uk", "Українська"),
    ("ur", "اردو"),
    ("uz", "Oʻzbekcha"),
    ("vi", "Tiếng Việt"),
    ("zh", "中文"),
];
pub(in crate::app) fn language(code: &str) -> Option<String> {
    let code = PreferredLanguage::parse(code).ok()?;
    let known = LANGUAGES.iter().find(|(c, _)| *c == code.as_str());
    Some(known.map_or_else(|| code.as_str().to_owned(), |(_, name)| (*name).to_owned()))
}
/// For the preferred language. The first one stands for none.
pub(in crate::app) fn offer_languages(window: &PlayerWindow) {
    let none = say(key::SETTINGS_SOUND_NO_PREFERENCE);
    let names = std::iter::once(none).chain(LANGUAGES.iter().map(|(_, name)| (*name).into()));
    let codes = std::iter::once("").chain(LANGUAGES.iter().map(|(code, _)| *code));
    window.set_language_names(interface::names(&names.collect::<Vec<_>>()));
    window.set_language_codes(slint::ModelRc::new(slint::VecModel::from_iter(
        codes.map(slint::SharedString::from),
    )));
}
/// -1 for one that is not in the list.
pub(in crate::app) fn language_index(code: &str) -> i32 {
    match LANGUAGES.iter().position(|(known, _)| *known == code) {
        Some(place) => place as i32 + 1,
        None if code.is_empty() => 0,
        None => -1,
    }
}
/// Empty if the file says nothing about the track; the window then counts it.
fn name(title: Option<&str>, code: Option<&str>) -> String {
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    let language = code.and_then(language);
    match (title, language) {
        // "English (SDH)" says it already.
        (Some(title), Some(language)) if title.contains(&language) => title.to_owned(),
        (Some(title), Some(language)) => format!("{title} · {language}"),
        (title, language) => title.map(str::to_owned).or(language).unwrap_or_default(),
    }
}
/// `known` is what the file itself calls the track.
pub(in crate::app) fn audio(track: &TrackDescriptor, known: Option<&str>) -> String {
    name(track.title.as_deref().or(known), track.language.as_deref())
}
type Known = (Vec<(u32, String)>, Vec<player_engine::chapters::Chapter>);
/// Names of sound tracks and chapters that only the file knows, read once for the open film.
#[derive(Default)]
pub(in crate::app) struct FileNames {
    path: Option<std::path::PathBuf>,
    coming: Option<std::sync::mpsc::Receiver<Known>>,
    names: Vec<(u32, String)>,
    pub chapters: Vec<player_engine::chapters::Chapter>,
}
impl FileNames {
    /// Whether there are new names.
    pub fn follow(&mut self, path: Option<&std::path::Path>) -> bool {
        if self.path.as_deref() != path {
            *self = Self::default();
            self.path = path.map(Into::into);
            if let Some(path) = self.path.clone() {
                let (tell, coming) = std::sync::mpsc::channel();
                let read = move || {
                    let chapters = player_engine::chapters::mp4_chapters(&path);
                    let _ = tell.send((player_engine::mp4_audio_names(&path), chapters));
                };
                // Without the thread the tracks are counted, as before.
                let _ = std::thread::Builder::new()
                    .name("tibro-names".into())
                    .spawn(read);
                self.coming = Some(coming);
            }
        }
        if let Some((names, chapters)) = self
            .coming
            .as_ref()
            .and_then(|coming| coming.try_recv().ok())
        {
            (self.names, self.chapters) = (names, chapters);
            self.coming = None;
            return true;
        }
        false
    }
    /// GStreamer ends the name of an MP4 stream with the number of the track. It leaves out
    /// tracks that are empty or very short, so their order says nothing.
    pub fn of(&self, track: &TrackDescriptor) -> Option<&str> {
        let number: u32 = track.id.0.rsplit_once('/')?.1.parse().ok()?;
        let (_, name) = self.names.iter().find(|(id, _)| *id == number)?;
        Some(name)
    }
}
/// The name and the kind of subtitles.
pub(in crate::app) fn subtitle(
    layer: &SubtitleLayer,
    film: Option<&std::path::Path>,
) -> (String, String) {
    match &layer.source {
        player_state::SubtitleSource::Embedded(key) => (
            name(key.title.as_deref(), key.language.as_deref()),
            key.codec.clone(),
        ),
        player_state::SubtitleSource::External(file) => {
            let path = std::path::Path::new(&file.canonical_path);
            let part = |part: Option<&std::ffi::OsStr>| {
                part.map_or_else(String::new, |p| p.to_string_lossy().into_owned())
            };
            // "Film.en.srt" next to "Film.mkv" is simply English.
            let film = film.map(|film| part(film.file_stem()));
            let language = film
                .and_then(|film| SubtitleFileName::of(&film, &part(path.file_stem())))
                .and_then(|name| language(name.language?.as_str()));
            match language {
                Some(language) => (language, part(path.file_name())),
                None => (
                    part(path.file_name()),
                    part(path.extension()).to_uppercase(),
                ),
            }
        }
    }
}
