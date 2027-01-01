//! Bounded portable playback values and a synchronous, single-writer durable store.
//! Call this crate from a background owner, never a playback or UI callback.
mod cache_history;
mod file_identity;
pub use cache_history::{LoadedCacheHistory, RootAttestation};
pub use file_identity::FileIdentity;
mod cache_auto_cleanup_settings;
mod cache_capacity_settings;
mod cache_expiry_settings;
mod cache_location_settings;
mod cache_prune_settings;
mod films;
mod increment_preferences;
mod open_target;
mod owner_lock;
pub mod playlist;
pub mod playlist_manifest;
mod policy;
mod shortcut_preferences;
mod subtitle_selection;
mod transport;
mod window_preferences;
pub use cache_auto_cleanup_settings::LoadedCacheAutoCleanupSettings;
pub use cache_capacity_settings::LoadedCacheCapacitySettings;
pub use cache_expiry_settings::LoadedCacheExpirySettings;
pub use cache_location_settings::LoadedCacheLocationSettings;
pub use cache_prune_settings::LoadedCachePruneSettings;
pub use films::{
    Films, MARK_ICONS, MAX_MARK_NAME, MAX_MARKS, Mark, Marks, USUAL_MARK_COLORS, film_print,
};
pub use increment_preferences::{
    IncrementPreferencesDocument, LoadedIncrementPreferences, PreparedPlaybackSave,
};
pub use open_target::OpenTarget;
use player_core::audio_policy::{AudioPreferences, AudioSelectionMode};
use player_core::transport_settings::TransportPreferences;
pub use playlist_manifest::{LoadedPlaylistManifest, PlaylistManifest};
pub use policy::MediaAudioOverrideRecord;
use serde_json::{Value, json};
pub use shortcut_preferences::{LoadedShortcutPreferences, ShortcutPreferencesDocument};
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
pub use subtitle_selection::{LoadedSubtitleSelection, SubtitleSelectionDocument};
pub use window_preferences::{LoadedWindowPreferences, WindowPreferencesDocument};
const MAX_DOCUMENT: usize = 2 * 1024 * 1024;
const ROOM_FOR_SETTINGS: usize = 16 * 1024;
const MAX_RECORDS: usize = 256;
const MAX_STRING: usize = 4096;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceIdentity {
    pub canonical_path: String,
    pub byte_len: u64,
    pub modified_ns: u128,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Subtitle,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackKey {
    pub source_index: u32,
    pub kind: TrackKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerId(pub String);
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ItemId(pub String);
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubtitleSource {
    Embedded(TrackKey),
    External(SourceIdentity),
}
#[derive(Clone, Debug, PartialEq)]
pub struct FontPolicy {
    pub fallback_family: Option<String>,
    pub system_fonts: bool,
}
impl Default for FontPolicy {
    fn default() -> Self {
        Self {
            fallback_family: None,
            system_fonts: true,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StyleOverridePolicy {
    #[default]
    StyleDefaults,
    Authored,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubtitleStyle {
    pub override_policy: StyleOverridePolicy,
    pub font_family: Option<String>,
    pub font_size: Option<f64>,
    pub color: Option<[u8; 4]>,
    pub outline: Option<f64>,
    pub outline_color: Option<[u8; 4]>,
    pub background: Option<[u8; 4]>,
    pub background_size: Option<f64>,
    pub alignment: Option<u8>,
    pub margin_left: Option<u32>,
    pub margin_right: Option<u32>,
    pub margin_vertical: Option<u32>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleState {
    pub id: LayerId,
    pub source: SubtitleSource,
    pub enabled: bool,
    pub offset_ms: i64,
    pub style: SubtitleStyle,
    pub font_policy: FontPolicy,
}
#[derive(Clone, Debug, PartialEq)]
pub struct AudioState {
    pub key: TrackKey,
    pub gain: f64,
    pub muted: bool,
    pub enabled: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackState {
    pub master_gain: f64,
    pub master_muted: bool,
    pub rate: f64,
    pub position_ms: u64,
    pub audio: Vec<AudioState>,
    pub subtitles: Vec<SubtitleState>,
}
impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            master_gain: 1.0,
            master_muted: false,
            rate: 1.0,
            position_ms: 0,
            audio: vec![],
            subtitles: vec![],
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct MediaRecord {
    pub identity: SourceIdentity,
    pub defaults: PlaybackState,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ItemRecord {
    pub id: ItemId,
    pub media: SourceIdentity,
    pub state: PlaybackState,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub media: Vec<MediaRecord>,
    pub items: Vec<ItemRecord>,
    pub audio_preferences: Option<AudioPreferences>,
    pub audio_overrides: Vec<MediaAudioOverrideRecord>,
    pub transport_preferences: Option<TransportPreferences>,
}
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Busy,
    UnsupportedVersion(u64),
    Corrupt(String),
    Bounds(&'static str),
    MissingSource(String),
    StaleSource(String),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "state IO: {e}"),
            Self::Busy => {
                f.write_str("state store already owned; existing locks are never overwritten")
            }
            Self::UnsupportedVersion(v) => write!(f, "unsupported state schema {v}"),
            Self::Corrupt(e) => write!(f, "corrupt state: {e}"),
            Self::Bounds(e) => write!(f, "state bound exceeded: {e}"),
            Self::MissingSource(p) => write!(f, "missing source: {p}"),
            Self::StaleSource(p) => write!(f, "changed source: {p}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
fn corrupt(message: &str) -> Error {
    Error::Corrupt(message.into())
}
/// `\film.mkv` of `G:\film.mkv`; nothing for a network folder.
fn below_letter(path: &str) -> Option<&str> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let letter = path.as_bytes().first()?.is_ascii_alphabetic();
    path.get(1..)?
        .strip_prefix(':')
        .filter(|rest| letter && rest.starts_with('\\'))
}
impl SourceIdentity {
    pub fn capture(path: &Path) -> Result<Self, Error> {
        let source_error = |e: std::io::Error| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::MissingSource(path.to_string_lossy().into_owned())
            } else {
                Error::Io(e)
            }
        };
        let canonical = fs::canonicalize(path).map_err(source_error)?;
        let metadata = fs::metadata(&canonical).map_err(source_error)?;
        if !metadata.is_file() {
            return Err(corrupt("source is not a regular file"));
        }
        let canonical_path = canonical
            .to_str()
            .ok_or_else(|| corrupt("source path is not Unicode"))?
            .to_owned();
        let modified_ns = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map_err(|_| corrupt("source modification time predates Unix epoch"))?
            .as_nanos();
        let result = Self {
            canonical_path,
            byte_len: metadata.len(),
            modified_ns,
        };
        Budget::default().source(&result)?;
        Ok(result)
    }
    /// The same file on the same drive, which has another letter now. Windows gives a USB stick
    /// the next one that is free.
    pub fn moved_with_its_drive(&self, other: &Self) -> bool {
        self.canonical_path != other.canonical_path
            && (self.byte_len, self.modified_ns) == (other.byte_len, other.modified_ns)
            && below_letter(&self.canonical_path)
                .is_some_and(|path| below_letter(&other.canonical_path) == Some(path))
    }
    fn same_film(&self, other: &Self) -> bool {
        self == other || self.moved_with_its_drive(other)
    }
    /// A file beside a film, such as subtitles, if it went along with the film.
    fn follow(&mut self, old: &Self, new: &Self) {
        let folder = |film: &Self| Path::new(&film.canonical_path).parent().map(Path::to_owned);
        let mine = Path::new(&self.canonical_path);
        let Some((name, from, to)) = (mine.file_name().zip(folder(old)).zip(folder(new)))
            .map(|((name, from), to)| (name, from, to))
        else {
            return;
        };
        if mine.parent() == Some(&from)
            && let Ok(moved) = Self::capture(&to.join(name))
            && moved.byte_len == self.byte_len
        {
            *self = moved;
        }
    }
    pub fn check_fresh(&self) -> Result<(), Error> {
        Budget::default().source(self)?;
        if Self::capture(Path::new(&self.canonical_path))? != *self {
            return Err(Error::StaleSource(self.canonical_path.clone()));
        }
        Ok(())
    }
}
#[derive(Default)]
struct Budget {
    strings: usize,
}
impl Budget {
    fn text(&mut self, s: &str, nonempty: bool) -> Result<(), Error> {
        if s.len() > MAX_STRING {
            return Err(Error::Bounds("string exceeds 4096 UTF-8 bytes"));
        }
        if s.contains('\0') || (nonempty && s.is_empty()) {
            return Err(corrupt("empty identifier or NUL string"));
        }
        self.strings = self
            .strings
            .checked_add(s.len())
            .ok_or(Error::Bounds("aggregate strings"))?;
        if self.strings > MAX_DOCUMENT {
            return Err(Error::Bounds("aggregate strings exceed document budget"));
        }
        Ok(())
    }
    fn optional(&mut self, s: &Option<String>) -> Result<(), Error> {
        if let Some(s) = s {
            self.text(s, false)?;
        }
        Ok(())
    }
    fn source(&mut self, s: &SourceIdentity) -> Result<(), Error> {
        self.text(&s.canonical_path, true)?;
        if !Path::new(&s.canonical_path).is_absolute() {
            return Err(corrupt("source path is not absolute"));
        }
        Ok(())
    }
    fn track(&mut self, t: &TrackKey, kind: TrackKind) -> Result<(), Error> {
        if t.kind != kind {
            return Err(corrupt("track kind does not match its control"));
        }
        self.text(&t.codec, true)?;
        self.optional(&t.language)?;
        self.optional(&t.title)
    }
    fn style(&mut self, s: &SubtitleStyle, p: &FontPolicy) -> Result<(), Error> {
        self.optional(&s.font_family)?;
        self.optional(&p.fallback_family)?;
        for family in [&s.font_family, &p.fallback_family].into_iter().flatten() {
            if family.is_empty()
                || family.len() > 256
                || family.contains(['\0', '\n', '\r', ',', '='])
            {
                return Err(corrupt("invalid font family"));
            }
        }
        for (v, min, max) in [
            (s.font_size, 1.0, 512.0),
            (s.outline, 0.0, 32.0),
            (s.background_size, 0.0, 32.0),
        ] {
            if let Some(v) = v {
                number_range(v, min, max)?;
            }
        }
        if s.alignment.is_some_and(|v| !(1..=9).contains(&v))
            || s.margin_left.is_some_and(|v| v > 8192)
            || s.margin_right.is_some_and(|v| v > 8192)
            || s.margin_vertical.is_some_and(|v| v > 8192)
        {
            return Err(corrupt("invalid subtitle alignment or margin"));
        }
        Ok(())
    }
    fn playback(&mut self, s: &PlaybackState) -> Result<(), Error> {
        if s.audio.len() > 32
            || s.subtitles.len() > 16
            || s.subtitles.iter().filter(|l| l.enabled).count() > 4
        {
            return Err(Error::Bounds(
                "32 audio / 16 subtitle / 4 enabled subtitle controls",
            ));
        }
        number_range(s.master_gain, 0.0, 1.5)?;
        if ![0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0].contains(&s.rate)
            || s.position_ms > i64::MAX as u64
        {
            return Err(corrupt("unsupported rate or position"));
        }
        for (i, a) in s.audio.iter().enumerate() {
            self.track(&a.key, TrackKind::Audio)?;
            number_range(a.gain, 0.0, 1.5)?;
            if s.audio[..i].iter().any(|old| old.key == a.key) {
                return Err(corrupt("duplicate audio key"));
            }
        }
        for (i, l) in s.subtitles.iter().enumerate() {
            self.text(&l.id.0, true)?;
            self.style(&l.style, &l.font_policy)?;
            match &l.source {
                SubtitleSource::Embedded(t) => self.track(t, TrackKind::Subtitle)?,
                SubtitleSource::External(s) => self.source(s)?,
            }
            if s.subtitles[..i]
                .iter()
                .any(|old| old.id == l.id || old.source == l.source)
            {
                return Err(corrupt("duplicate subtitle layer ID or source"));
            }
        }
        Ok(())
    }
}
fn number_range(v: f64, min: f64, max: f64) -> Result<(), Error> {
    if !v.is_finite() || !(min..=max).contains(&v) {
        return Err(corrupt("nonfinite or out-of-range numeric value"));
    }
    Ok(())
}
impl Document {
    pub fn validate(&self) -> Result<(), Error> {
        if self.media.len() > MAX_RECORDS
            || self.items.len() > MAX_RECORDS
            || self.audio_overrides.len() > MAX_RECORDS
        {
            return Err(Error::Bounds("256 media / 256 total item records"));
        }
        let mut b = Budget::default();
        for (i, m) in self.media.iter().enumerate() {
            b.source(&m.identity)?;
            b.playback(&m.defaults)?;
            if self.media[..i].iter().any(|old| old.identity == m.identity) {
                return Err(corrupt("duplicate media identity"));
            }
        }
        for (i, item) in self.items.iter().enumerate() {
            b.text(&item.id.0, true)?;
            b.source(&item.media)?;
            b.playback(&item.state)?;
            if self.items[..i].iter().any(|old| old.id == item.id) {
                return Err(corrupt("duplicate playlist occurrence ID"));
            }
        }
        policy::validate(self, &mut b)?;
        if let Some(preferences) = self.transport_preferences {
            transport::validate(preferences)?;
        }
        Ok(())
    }
    /// The latest films stand at the end. When the player saves the open film and there is no
    /// room left, those that were not played for longest are forgotten.
    pub fn merge_from(&mut self, update: Document) -> Result<(), Error> {
        let one_film = update.media.len() <= 1 && update.items.len() <= 1;
        let mut candidate = self.clone();
        for record in update.media {
            (candidate.media).retain(|old| !old.identity.same_film(&record.identity));
            candidate.media.push(record);
        }
        for record in update.items {
            candidate.items.retain(|old| old.id != record.id);
            candidate.items.push(record);
        }
        if let Some(value) = update.audio_preferences {
            candidate.audio_preferences = Some(value);
        }
        if let Some(value) = update.transport_preferences {
            candidate.transport_preferences = Some(value);
        }
        for record in update.audio_overrides {
            if let Some(old) = candidate
                .audio_overrides
                .iter_mut()
                .find(|old| old.identity == record.identity)
            {
                *old = record;
            } else {
                candidate.audio_overrides.push(record);
            }
        }
        // Several at a time, or a full file would be written twice at every save.
        loop {
            let films = candidate.media.len().max(candidate.items.len());
            let can_forget = one_film && films > 1;
            match candidate.encode() {
                // The settings of the window and the shortcuts are added to the same file.
                Ok(bytes) if !can_forget || bytes.len() <= MAX_DOCUMENT - ROOM_FOR_SETTINGS => {
                    break;
                }
                Err(error) if !can_forget || !matches!(error, Error::Bounds(_)) => {
                    return Err(error);
                }
                _ => {}
            }
            for _ in 0..(films / 16).max(1) {
                if candidate.items.len() > candidate.media.len() {
                    candidate.items.remove(0);
                } else {
                    candidate.media.remove(0);
                }
            }
        }
        *self = candidate;
        Ok(())
    }
    /// Leaves nothing about this film, or about any film. What was chosen for all films stays.
    pub fn forget(&mut self, film: Option<&SourceIdentity>) {
        let stays = |saved: &SourceIdentity| {
            film.is_some_and(|film| {
                saved.canonical_path != film.canonical_path && !saved.same_film(film)
            })
        };
        self.media.retain(|record| stays(&record.identity));
        self.items.retain(|record| stays(&record.media));
        self.audio_overrides
            .retain(|record| stays(&record.identity));
    }
    /// The same film was found in another place. What is saved about it goes there, or is copied
    /// if the file is still in the old place too.
    pub fn rebind(
        &mut self,
        old: &SourceIdentity,
        new: &SourceIdentity,
        gone: bool,
    ) -> Result<(), Error> {
        let mut candidate = self.clone();
        // From the playlist it has a place in the list instead of one of its own.
        let state = (candidate.media.iter())
            .find(|record| record.identity.same_film(old))
            .map(|record| &record.defaults)
            .or_else(|| {
                let item = (candidate.items.iter()).rfind(|item| item.media.same_film(old));
                item.map(|item| &item.state)
            })
            .cloned();
        let mode = candidate.audio_override(old);
        if gone {
            candidate
                .media
                .retain(|record| !record.identity.same_film(old));
            (candidate.audio_overrides).retain(|record| !record.identity.same_film(old));
            for item in &mut candidate.items {
                if item.media.same_film(old) {
                    item.media = new.clone();
                }
            }
        }
        let known = (candidate.media.iter()).any(|record| record.identity.same_film(new));
        if let Some(mut state) = state.filter(|_| !known) {
            for layer in &mut state.subtitles {
                if let SubtitleSource::External(file) = &mut layer.source {
                    file.follow(old, new);
                }
            }
            candidate.merge_from(Document {
                media: vec![MediaRecord {
                    identity: new.clone(),
                    defaults: state,
                }],
                ..Document::default()
            })?;
        }
        if let Some(mode) = mode.filter(|_| candidate.audio_override(new).is_none()) {
            candidate.set_audio_override(new.clone(), Some(mode))?;
        }
        *self = candidate;
        Ok(())
    }
    pub fn effective_audio_preferences(&self) -> AudioPreferences {
        self.audio_preferences.clone().unwrap_or_default()
    }
    pub fn effective_transport_preferences(&self) -> TransportPreferences {
        self.transport_preferences.unwrap_or_default()
    }
    /// Persist a validated explicit global value without changing playback records.
    pub fn set_transport_preferences(&mut self, value: TransportPreferences) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.transport_preferences = Some(value);
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
    /// Remove explicit transport preferences and inherit the legacy global defaults.
    /// A `None` merge patch does not reset; the worker must reset its loaded document.
    pub fn reset_transport_preferences(&mut self) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.transport_preferences = None;
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
    pub fn audio_override(&self, identity: &SourceIdentity) -> Option<AudioSelectionMode> {
        self.audio_overrides
            .iter()
            .find(|record| record.identity == *identity)
            .or_else(|| {
                (self.audio_overrides.iter())
                    .find(|record| record.identity.moved_with_its_drive(identity))
            })
            .map(|record| record.mode)
    }
    pub fn set_audio_preferences(&mut self, value: AudioPreferences) -> Result<(), Error> {
        let mut candidate = self.clone();
        candidate.audio_preferences = Some(value);
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
    pub fn set_audio_override(
        &mut self,
        identity: SourceIdentity,
        value: Option<AudioSelectionMode>,
    ) -> Result<(), Error> {
        Budget::default().source(&identity)?;
        let mut candidate = self.clone();
        match value {
            Some(mode) => {
                if let Some(old) = candidate
                    .audio_overrides
                    .iter_mut()
                    .find(|old| old.identity.same_film(&identity))
                {
                    *old = MediaAudioOverrideRecord { identity, mode };
                } else {
                    candidate
                        .audio_overrides
                        .push(MediaAudioOverrideRecord { identity, mode });
                }
            }
            None => candidate
                .audio_overrides
                .retain(|old| !old.identity.same_film(&identity)),
        }
        candidate.encode()?;
        *self = candidate;
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        encode_value(&self.value())
    }
    fn value(&self) -> Value {
        let mut v = json!({"version":2,"media":self.media.iter().map(|m|json!({"identity":source_value(&m.identity),"defaults":playback_value(&m.defaults)})).collect::<Vec<_>>(),"items":self.items.iter().map(|i|json!({"id":i.id.0,"media":source_value(&i.media),"state":playback_value(&i.state)})).collect::<Vec<_>>(),"audio_preferences":policy::preferences_value(&self.audio_preferences),"audio_overrides":policy::overrides_value(&self.audio_overrides)});
        if let Some(preferences) = &self.transport_preferences {
            v["version"] = json!(3);
            v["transport_preferences"] = transport::preferences_value(preferences);
        }
        v
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        preflight(bytes)?;
        let v: Value = serde_json::from_slice(bytes).map_err(|e| corrupt(&e.to_string()))?;
        let version = uint(field(&v, "version")?)?;
        if version != 1 && version != 2 && version != 3 {
            return Err(Error::UnsupportedVersion(version));
        }
        Self::decode_value(&v, version)
    }
    fn decode_value(v: &Value, version: u64) -> Result<Self, Error> {
        let media = array(field(v, "media")?, MAX_RECORDS)?
            .iter()
            .map(|v| {
                Ok(MediaRecord {
                    identity: parse_source(field(v, "identity")?)?,
                    defaults: parse_playback(field(v, "defaults")?)?,
                })
            })
            .collect::<Result<_, Error>>()?;
        let items = array(field(v, "items")?, MAX_RECORDS)?
            .iter()
            .map(|v| {
                Ok(ItemRecord {
                    id: ItemId(string(field(v, "id")?)?),
                    media: parse_source(field(v, "media")?)?,
                    state: parse_playback(field(v, "state")?)?,
                })
            })
            .collect::<Result<_, Error>>()?;
        let (audio_preferences, audio_overrides) = if version >= 2 {
            (
                policy::parse_preferences(field(v, "audio_preferences")?)?,
                policy::parse_overrides(field(v, "audio_overrides")?)?,
            )
        } else {
            (None, Vec::new())
        };
        let result = Self {
            media,
            items,
            audio_preferences,
            audio_overrides,
            transport_preferences: if version == 3
                || (version >= 4 && v.get("transport_preferences").is_some())
            {
                Some(transport::parse_preferences(field(
                    v,
                    "transport_preferences",
                )?)?)
            } else {
                None
            },
        };
        result.validate()?;
        Ok(result)
    }
    pub fn resolve(
        &self,
        media: &SourceIdentity,
        item: Option<&ItemId>,
    ) -> Result<Option<&PlaybackState>, Error> {
        self.validate()?;
        media.check_fresh()?;
        if let Some(id) = item
            && let Some(i) = self.items.iter().find(|i| i.id == *id)
        {
            if !i.media.same_film(media) {
                return Err(Error::StaleSource(i.media.canonical_path.clone()));
            }
            return Ok(Some(&i.state));
        }
        Ok(self
            .media
            .iter()
            .find(|m| m.identity.same_film(media))
            .map(|m| &m.defaults))
    }
    pub fn check_sources(&self) -> Result<(), Error> {
        self.validate()?;
        for (identity, state) in self
            .media
            .iter()
            .map(|m| (&m.identity, &m.defaults))
            .chain(self.items.iter().map(|i| (&i.media, &i.state)))
        {
            identity.check_fresh()?;
            for l in &state.subtitles {
                if let SubtitleSource::External(s) = &l.source {
                    s.check_fresh()?;
                }
            }
        }
        Ok(())
    }
}
/// Exclusive synchronous writer. Keep this on the application's storage worker.
pub struct Store {
    directory: PathBuf,
    lock: Option<File>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Empty,
    Primary,
    Backup,
}
pub struct Loaded {
    pub document: Document,
    pub recovery: Recovery,
}
const OWNED: [&str; 4] = [
    "state.json",
    "state.previous.json",
    "state.pending.json",
    "state.lock",
];
const STATE_FAMILY: [&str; 3] = [OWNED[0], OWNED[1], OWNED[2]];

fn read_document<T>(
    path: &Path,
    decode: fn(&[u8]) -> Result<T, Error>,
) -> Result<Option<T>, Error> {
    read_bounded_document(path, MAX_DOCUMENT, "document exceeds 2 MiB", decode)
}

fn read_bounded_document<T>(
    path: &Path,
    max_bytes: usize,
    bound_error: &'static str,
    decode: fn(&[u8]) -> Result<T, Error>,
) -> Result<Option<T>, Error> {
    if !regular_or_missing(path)? {
        return Ok(None);
    }
    let mut file = File::open(path)?;
    if file.metadata()?.len() > max_bytes as u64 {
        return Err(Error::Bounds(bound_error));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)?;
    decode(&bytes).map(Some)
}
impl Store {
    pub fn open(directory: &Path) -> Result<Self, Error> {
        fs::create_dir_all(directory)?;
        let directory = fs::canonicalize(directory)?;
        owner_lock::open_store(directory)
    }
    pub fn load(&self) -> Result<Loaded, Error> {
        let (document, recovery) = self.load_document(Document::decode)?;
        Ok(Loaded { document, recovery })
    }
    fn load_document<T: Default>(
        &self,
        decode: fn(&[u8]) -> Result<T, Error>,
    ) -> Result<(T, Recovery), Error> {
        self.load_family(&STATE_FAMILY, decode)
    }
    fn load_family<T: Default>(
        &self,
        family: &[&str; 3],
        decode: fn(&[u8]) -> Result<T, Error>,
    ) -> Result<(T, Recovery), Error> {
        self.ensure_open()?;
        let primary = read_document(&self.directory.join(family[0]), decode);
        match primary {
            Ok(Some(document)) => {
                return Ok((document, Recovery::Primary));
            }
            Err(e @ Error::UnsupportedVersion(_)) | Err(e @ Error::Io(_)) => return Err(e),
            _ => {}
        }
        match read_document(&self.directory.join(family[1]), decode) {
            Ok(Some(document)) => Ok((document, Recovery::Backup)),
            Ok(None) => match primary {
                Ok(None) => Ok((T::default(), Recovery::Empty)),
                Err(e) => Err(e),
                _ => unreachable!(),
            },
            Err(e) => Err(e),
        }
    }
    pub fn save(&mut self, document: &Document) -> Result<(), Error> {
        self.ensure_open()?;
        let bytes = document.encode()?;
        self.save_encoded(document, &bytes, |bytes| {
            Document::decode(bytes).map(|_| ())
        })
    }
    fn save_encoded(
        &mut self,
        document: &Document,
        bytes: &[u8],
        validate_existing: fn(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        self.check_owned_paths(&STATE_FAMILY)?;
        self.check_document_sources(document, &ADDITIONAL_SOURCE_WRITER_OWNED_NAMES)?;
        self.save_family(&STATE_FAMILY, bytes, validate_existing, false)
    }
    fn check_document_sources(
        &self,
        document: &Document,
        additional_owned_names: &[&str],
    ) -> Result<(), Error> {
        let states = document
            .media
            .iter()
            .map(|m| &m.defaults)
            .chain(document.items.iter().map(|i| &i.state));
        let sources = document
            .media
            .iter()
            .map(|m| &m.identity)
            .chain(document.items.iter().map(|i| &i.media))
            .chain(document.audio_overrides.iter().map(|o| &o.identity))
            .chain(
                states
                    .flat_map(|s| &s.subtitles)
                    .filter_map(|l| match &l.source {
                        SubtitleSource::External(source) => Some(source),
                        SubtitleSource::Embedded(_) => None,
                    }),
            );
        for source in sources {
            self.check_source_path_with_names(
                Path::new(&source.canonical_path),
                additional_owned_names,
            )?;
        }
        Ok(())
    }
    // Claiming new settings names requires understanding both committed source
    // slots of each older family. Uncommitted pending documents are ignored.
    fn check_recorded_sources(&self, additional_owned_names: &[&str]) -> Result<(), Error> {
        for name in &STATE_FAMILY[..2] {
            if let Some(document) = read_document(
                &self.directory.join(name),
                IncrementPreferencesDocument::decode,
            )? {
                self.check_document_sources(
                    &document.document.document.document.document,
                    additional_owned_names,
                )?;
            }
        }
        for name in &crate::playlist_manifest::OWNED[..2] {
            if let Some(document) =
                read_document(&self.directory.join(name), PlaylistManifest::decode)?
            {
                for row in document.rows {
                    self.check_source_path_with_names(&row.path, additional_owned_names)?;
                }
            }
        }
        Ok(())
    }
    fn check_owned_paths(&self, family: &[&str; 3]) -> Result<(), Error> {
        // The families commit independently: a malformed sidecar must not stop
        // valid playback preferences from being saved. Source protection below
        // still includes every owned name regardless of the family being saved.
        for name in family.iter().chain(std::iter::once(&OWNED[3])) {
            regular_or_missing(&self.directory.join(name))?;
        }
        Ok(())
    }
    fn check_source_path(&self, source: &Path) -> Result<(), Error> {
        self.check_source_path_with_names(source, &ADDITIONAL_SOURCE_WRITER_OWNED_NAMES)
    }
    fn check_source_path_with_names(
        &self,
        source: &Path,
        additional_owned_names: &[&str],
    ) -> Result<(), Error> {
        let lexical = lexical_source_path(source)?;
        let resolved = prospective_source_path(source)?;
        if self.source_claims_owned_name(&lexical, &resolved, additional_owned_names) {
            return Err(corrupt(
                "store-owned path cannot be a media/subtitle source",
            ));
        }
        Ok(())
    }
    // Separate the path decision from filesystem resolution so its lexical and
    // resolved inputs can be tested without requiring symlink privileges.
    fn source_claims_owned_name(
        &self,
        source: &Path,
        resolved: &Path,
        additional_owned_names: &[&str],
    ) -> bool {
        OWNED
            .iter()
            .chain(playlist_manifest::OWNED.iter())
            .chain(cache_prune_settings::OWNED.iter())
            .chain(additional_owned_names)
            .map(|name| self.directory.join(name))
            .any(|owned| same_path(source, &owned) || same_path(resolved, &owned))
    }
    fn save_family(
        &mut self,
        family: &[&str; 3],
        bytes: &[u8],
        validate_existing: fn(&[u8]) -> Result<(), Error>,
        protect_existing_bounds: bool,
    ) -> Result<(), Error> {
        self.save_family_with_reader(
            family,
            bytes,
            |path| read_document(path, validate_existing),
            protect_existing_bounds,
        )
    }
    fn save_family_with_reader(
        &mut self,
        family: &[&str; 3],
        bytes: &[u8],
        read_existing: impl Fn(&Path) -> Result<Option<()>, Error>,
        protect_existing_bounds: bool,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        let primary = self.directory.join(family[0]);
        let backup = self.directory.join(family[1]);
        let pending = self.directory.join(family[2]);
        // Protect both persisted files before mutating even pending: rotation
        // would replace the backup even when the primary is currently valid.
        let primary_valid = match read_existing(&primary) {
            Ok(Some(())) => true,
            Err(error @ Error::Bounds(_)) if protect_existing_bounds => return Err(error),
            Ok(None) | Err(Error::Corrupt(_)) | Err(Error::Bounds(_)) => false,
            Err(e) => return Err(e),
        };
        match read_existing(&backup) {
            Err(error @ Error::UnsupportedVersion(_)) | Err(error @ Error::Io(_)) => {
                return Err(error);
            }
            Err(error @ Error::Bounds(_)) if protect_existing_bounds => return Err(error),
            _ => (),
        }
        if regular_or_missing(&pending)? {
            fs::remove_file(&pending)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        if primary_valid {
            fs::rename(&primary, &backup)?;
        }
        fs::rename(&pending, &primary)?;
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Store {
    /// Fallible explicit lock release. Call before acknowledging a successful Close.
    pub fn close(&mut self) -> Result<(), Error> {
        if self.lock.is_none() {
            return Ok(());
        }
        fs::remove_file(self.directory.join(OWNED[3]))?;
        self.lock.take();
        Ok(())
    }
    fn ensure_open(&self) -> Result<(), Error> {
        if self.lock.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "state store is closed",
            )
            .into());
        }
        Ok(())
    }
}

pub mod audio_processing_settings;
pub mod thumbnail_policy;
pub use thumbnail_policy::LoadedThumbnailPreferences;

pub mod subtitle_processing;

mod format;
pub use format::parse_bounded_json;
use format::*;

mod source_path;
use source_path::*;
pub use source_path::{drive_is_there, on_another_letter};
