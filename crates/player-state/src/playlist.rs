//! Bounded runtime playlist values, separate from the 256-record durable history.
//!
//! No operation performs I/O or starts/stops playback. Current is an explicit
//! activation snapshot: collection mutations never replace its occurrence,
//! target, or source. Removing/replacing/retrying its row leaves it detached.
//! Navigation only proposes Ready rows and never wraps or selects automatically.
//!
//! Name sort is Unicode lowercase expansion followed by [`natural_order`],
//! without normalization or locale rules. Stable equal keys preserve row order in
//! either direction. Missing name/size/date sort as empty/zero/zero; readiness
//! sorts Ready, Pending, Failed. Sorted mode records the last ordering action;
//! subsequent metadata/append does not automatically reorder the collection.
use crate::{ItemId, OpenTarget, SourceIdentity};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::PathBuf,
};

/// Digits count as numbers: 2 comes before 10. Large and small letters differ here.
pub fn natural_order(mut left: &str, mut right: &str) -> std::cmp::Ordering {
    let digits = |text: &str| {
        let end = text.find(|c: char| !c.is_ascii_digit());
        end.unwrap_or(text.len())
    };
    loop {
        let (a, b) = (digits(left), digits(right));
        let order = if a > 0 && b > 0 {
            let number = |text: &'_ str, end: usize| text[..end].trim_start_matches('0').to_owned();
            let (x, y) = (number(left, a), number(right, b));
            (left, right) = (&left[a..], &right[b..]);
            x.len().cmp(&y.len()).then_with(|| x.cmp(&y))
        } else {
            let (x, y) = (left.chars().next(), right.chars().next());
            let (Some(c), Some(_)) = (x, y.filter(|_| x == y)) else {
                return x.cmp(&y);
            };
            (left, right) = (&left[c.len_utf8()..], &right[c.len_utf8()..]);
            std::cmp::Ordering::Equal
        };
        if order.is_ne() {
            return order;
        }
    }
}

pub const MAX_PLAYLIST_ITEMS: usize = 4096;
pub const MAX_PLAYLIST_TEXT_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextField {
    ItemId,
    Path,
    Name,
    Failure,
    SourcePath,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistError {
    CapacityExceeded,
    InvalidText(TextField),
    DuplicateItemId,
    MissingItem,
    InvalidIndex,
    InvalidOrder,
    StaleGeneration,
    CounterExhausted,
    SourceIdentityChanged,
    ConflictingMetadata,
}
impl fmt::Display for PlaylistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CapacityExceeded => "runtime playlist capacity exceeded",
            Self::InvalidText(_) => "invalid bounded playlist text",
            Self::DuplicateItemId => "duplicate playlist occurrence ID",
            Self::MissingItem => "playlist occurrence not found",
            Self::InvalidIndex => "playlist destination index is outside the collection",
            Self::InvalidOrder => "playlist order must be an exact permutation",
            Self::StaleGeneration => "obsolete playlist entry generation",
            Self::CounterExhausted => "playlist counter exhausted",
            Self::SourceIdentityChanged => "source identity changed; retry or replace the source",
            Self::ConflictingMetadata => "metadata conflicts with acquired source identity",
        })
    }
}
impl std::error::Error for PlaylistError {}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendItem {
    pub id: ItemId,
    pub path: PathBuf,
    pub name: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub source: Option<SourceIdentity>,
    pub size_bytes: Option<u64>,
    pub modified_ns: Option<u128>,
    pub duration_ns: Option<u64>,
    pub video_tracks: Option<u32>,
    pub audio_tracks: Option<u32>,
    pub subtitle_tracks: Option<u32>,
}
impl Metadata {
    /// Acquired source identity is authoritative when available.
    pub fn known_size_bytes(&self) -> Option<u64> {
        self.source
            .as_ref()
            .map(|source| source.byte_len)
            .or(self.size_bytes)
    }
    pub fn known_modified_ns(&self) -> Option<u128> {
        self.source
            .as_ref()
            .map(|source| source.modified_ns)
            .or(self.modified_ns)
    }
    fn validate(&self) -> Result<(), PlaylistError> {
        if let Some(source) = &self.source {
            validate_text(&source.canonical_path, TextField::SourcePath, true)?;
            if self
                .size_bytes
                .is_some_and(|value| value != source.byte_len)
                || self
                    .modified_ns
                    .is_some_and(|value| value != source.modified_ns)
            {
                return Err(PlaylistError::ConflictingMetadata);
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    Pending,
    Ready,
    Failed(String),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Date,
    Readiness,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Ascending,
    Descending,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    #[default]
    Custom,
    Sorted(SortKey, Direction),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryToken {
    id: ItemId,
    generation: u64,
}
impl EntryToken {
    pub fn id(&self) -> &ItemId {
        &self.id
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    target: OpenTarget,
    name: Option<String>,
    readiness: Readiness,
    metadata: Option<Metadata>,
    generation: u64,
}
impl Entry {
    pub fn id(&self) -> &ItemId {
        self.target.item().expect("playlist occurrence")
    }
    pub fn target(&self) -> &OpenTarget {
        &self.target
    }
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    pub fn readiness(&self) -> &Readiness {
        &self.readiness
    }
    pub fn metadata(&self) -> Option<&Metadata> {
        self.metadata.as_ref()
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Current {
    target: OpenTarget,
    source: Option<SourceIdentity>,
    generation: u64,
}
impl Current {
    pub fn id(&self) -> &ItemId {
        self.target.item().expect("playlist occurrence")
    }
    pub fn target(&self) -> &OpenTarget {
        &self.target
    }
    pub fn source(&self) -> Option<&SourceIdentity> {
        self.source.as_ref()
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Playlist {
    entries: Vec<Entry>,
    current: Option<Current>,
    sort_mode: SortMode,
    revision: u64,
    sequence: u64,
}
impl Playlist {
    /// Export only durable row/order values and a caller-owned selection marker.
    /// Active playback, readiness, generations and metadata are never serialized.
    pub fn manifest(
        &self,
        selected: Option<ItemId>,
    ) -> Result<crate::PlaylistManifest, PlaylistError> {
        if selected
            .as_ref()
            .is_some_and(|id| self.details(id).is_none())
        {
            return Err(PlaylistError::MissingItem);
        }
        // A valid encoding cannot be smaller than its raw strings. Refuse an
        // obviously oversized runtime collection before cloning its row text.
        let mut raw_bytes = selected.as_ref().map_or(0, |id| id.0.len());
        for entry in &self.entries {
            raw_bytes += entry.id().0.len()
                + entry.target.path().as_os_str().len()
                + entry.name.as_ref().map_or(0, String::len);
            if raw_bytes > crate::playlist_manifest::MAX_MANIFEST_BYTES {
                return Err(PlaylistError::CapacityExceeded);
            }
        }
        let manifest = crate::PlaylistManifest {
            rows: self
                .entries
                .iter()
                .map(|entry| AppendItem {
                    id: entry.id().clone(),
                    path: entry.target.path().to_owned(),
                    name: entry.name.clone(),
                })
                .collect(),
            sort: self.sort_mode,
            selected,
        };
        manifest.validate_rows()?;
        manifest
            .validate()
            .map_err(|_| PlaylistError::CapacityExceeded)?;
        Ok(manifest)
    }
    /// Atomically replace rows with fresh Pending generations. The current
    /// activation snapshot remains unchanged and detached; selected never opens.
    pub fn replace_manifest(
        &mut self,
        manifest: &crate::PlaylistManifest,
    ) -> Result<(), PlaylistError> {
        manifest.validate_rows()?;
        manifest
            .validate()
            .map_err(|_| PlaylistError::CapacityExceeded)?;
        let sequence = self
            .sequence
            .checked_add(manifest.rows.len() as u64)
            .ok_or(PlaylistError::CounterExhausted)?;
        let revision = self.next_revision()?;
        let entries = manifest
            .rows
            .iter()
            .enumerate()
            .map(|(offset, row)| {
                Ok(Entry {
                    target: checked_target(row.path.clone(), row.id.clone())?,
                    name: row.name.clone(),
                    readiness: Readiness::Pending,
                    metadata: None,
                    generation: self.sequence + offset as u64 + 1,
                })
            })
            .collect::<Result<Vec<_>, PlaylistError>>()?;
        self.entries = entries;
        self.sequence = sequence;
        self.sort_mode = manifest.sort;
        self.revision = revision;
        Ok(())
    }
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn sort_mode(&self) -> SortMode {
        self.sort_mode
    }
    pub fn current(&self) -> Option<&Current> {
        self.current.as_ref()
    }
    pub fn current_is_attached(&self) -> bool {
        self.current_index().is_some()
    }
    /// An immutable details snapshot; None metadata explicitly means unavailable.
    pub fn details(&self, id: &ItemId) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id() == id)
    }
    pub fn token(&self, id: &ItemId) -> Option<EntryToken> {
        self.details(id).map(|entry| EntryToken {
            id: id.clone(),
            generation: entry.generation,
        })
    }
    /// Validate the complete bounded batch before allocating retained entries.
    pub fn append(&mut self, items: &[AppendItem]) -> Result<(), PlaylistError> {
        if items.is_empty() {
            return Ok(());
        }
        if self
            .entries
            .len()
            .checked_add(items.len())
            .is_none_or(|count| count > MAX_PLAYLIST_ITEMS)
        {
            return Err(PlaylistError::CapacityExceeded);
        }
        let mut seen: HashSet<&str> = self
            .entries
            .iter()
            .map(|entry| entry.id().0.as_str())
            .collect();
        for item in items {
            validate_item(&item.id, &item.path, item.name.as_deref())?;
            if !seen.insert(&item.id.0) {
                return Err(PlaylistError::DuplicateItemId);
            }
        }
        let sequence = self
            .sequence
            .checked_add(items.len() as u64)
            .ok_or(PlaylistError::CounterExhausted)?;
        let revision = self.next_revision()?;
        // Targets were validated above. Prepare them before changing any state.
        let appended = items
            .iter()
            .enumerate()
            .map(|(offset, item)| {
                Ok(Entry {
                    target: checked_target(item.path.clone(), item.id.clone())?,
                    name: item.name.clone(),
                    readiness: Readiness::Pending,
                    metadata: None,
                    generation: self.sequence + offset as u64 + 1,
                })
            })
            .collect::<Result<Vec<_>, PlaylistError>>()?;
        self.entries.extend(appended);
        self.sequence = sequence;
        self.revision = revision;
        Ok(())
    }
    pub fn remove(&mut self, id: &ItemId) -> Result<bool, PlaylistError> {
        validate_text(&id.0, TextField::ItemId, true)?;
        let Some(index) = self.entries.iter().position(|entry| entry.id() == id) else {
            return Ok(false);
        };
        let revision = self.next_revision()?;
        self.entries.remove(index);
        self.revision = revision;
        Ok(true)
    }
    /// Remove rows only. Explicit clear_current controls the current snapshot.
    pub fn clear(&mut self) -> Result<(), PlaylistError> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let revision = self.next_revision()?;
        self.entries.clear();
        self.revision = revision;
        Ok(())
    }
    /// Explicit selection accepts any status; optional asset readiness is irrelevant.
    pub fn activate(&mut self, id: &ItemId) -> Result<(), PlaylistError> {
        let entry = &self.entries[self.index(id)?];
        let current = Current {
            target: entry.target.clone(),
            source: entry
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.source.clone()),
            generation: entry.generation,
        };
        if self.current.as_ref() == Some(&current) {
            return Ok(());
        }
        let revision = self.next_revision()?;
        self.current = Some(current);
        self.revision = revision;
        Ok(())
    }
    /// Clear the portable current value; the caller still owns native playback.
    pub fn clear_current(&mut self) -> Result<(), PlaylistError> {
        if self.current.is_none() {
            return Ok(());
        }
        let revision = self.next_revision()?;
        self.current = None;
        self.revision = revision;
        Ok(())
    }
    pub fn next(&self) -> Option<&Entry> {
        let index = self.current_index()?;
        self.entries[index + 1..]
            .iter()
            .find(|entry| entry.readiness == Readiness::Ready)
    }
    pub fn previous(&self) -> Option<&Entry> {
        let index = self.current_index()?;
        self.entries[..index]
            .iter()
            .rev()
            .find(|entry| entry.readiness == Readiness::Ready)
    }
    /// Where the user's own "next" or "previous" leads. Unlike `next`, it also takes
    /// entries nobody has looked at yet: that stops while a film plays. A film that was
    /// opened by itself counts as the entry with its path; without one, next is the first.
    pub fn step(&self, forward: bool, open: Option<&std::path::Path>) -> Option<EntryToken> {
        let from = match &self.current {
            Some(_) => Some(self.current_index()?),
            None => open.and_then(|open| {
                (self.entries.iter()).position(|entry| entry.target.path() == open)
            }),
        };
        let readable = |entry: &&Entry| !matches!(entry.readiness, Readiness::Failed(_));
        let found = if forward {
            let start = from.map_or(0, |index| index + 1);
            self.entries[start..].iter().find(readable)
        } else {
            self.entries[..from?].iter().rfind(readable)
        };
        self.token(found?.id())
    }
    /// Destination is a final index, strictly less than the row count.
    pub fn move_to(&mut self, id: &ItemId, index: usize) -> Result<(), PlaylistError> {
        let previous = self.index(id)?;
        if index >= self.entries.len() {
            return Err(PlaylistError::InvalidIndex);
        }
        if previous == index && self.sort_mode == SortMode::Custom {
            return Ok(());
        }
        let revision = self.next_revision()?;
        if previous != index {
            let entry = self.entries.remove(previous);
            self.entries.insert(index, entry);
        }
        self.sort_mode = SortMode::Custom;
        self.revision = revision;
        Ok(())
    }
    /// Order must contain every existing ID exactly once, with no extras.
    pub fn reorder(&mut self, order: &[ItemId]) -> Result<(), PlaylistError> {
        if order.len() != self.entries.len() {
            return Err(PlaylistError::InvalidOrder);
        }
        let mut seen = HashSet::with_capacity(order.len());
        let mut indices = Vec::with_capacity(order.len());
        let positions: HashMap<_, _> = self
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id().0.as_str(), index))
            .collect();
        for id in order {
            validate_text(&id.0, TextField::ItemId, true)?;
            if !seen.insert(id.0.as_str()) {
                return Err(PlaylistError::InvalidOrder);
            }
            let index = positions
                .get(id.0.as_str())
                .ok_or(PlaylistError::InvalidOrder)?;
            indices.push(*index);
        }
        self.commit_order(&indices, SortMode::Custom)
    }
    pub fn sort(&mut self, key: SortKey, direction: Direction) -> Result<(), PlaylistError> {
        let mut indices: Vec<_> = (0..self.entries.len()).collect();
        let names = if key == SortKey::Name {
            self.entries
                .iter()
                .map(|entry| entry.name.as_deref().unwrap_or("").to_lowercase())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        indices.sort_by(|left, right| {
            let left_entry = &self.entries[*left];
            let right_entry = &self.entries[*right];
            let order = match key {
                SortKey::Name => natural_order(&names[*left], &names[*right]),
                SortKey::Size => left_entry
                    .metadata
                    .as_ref()
                    .and_then(Metadata::known_size_bytes)
                    .unwrap_or(0)
                    .cmp(
                        &right_entry
                            .metadata
                            .as_ref()
                            .and_then(Metadata::known_size_bytes)
                            .unwrap_or(0),
                    ),
                SortKey::Date => left_entry
                    .metadata
                    .as_ref()
                    .and_then(Metadata::known_modified_ns)
                    .unwrap_or(0)
                    .cmp(
                        &right_entry
                            .metadata
                            .as_ref()
                            .and_then(Metadata::known_modified_ns)
                            .unwrap_or(0),
                    ),
                SortKey::Readiness => readiness_rank(&left_entry.readiness)
                    .cmp(&readiness_rank(&right_entry.readiness)),
            };
            match direction {
                Direction::Ascending => order,
                Direction::Descending => order.reverse(),
            }
        });
        self.commit_order(&indices, SortMode::Sorted(key, direction))
    }
    /// Retain the occurrence ID but invalidate all old metadata work, even for an
    /// identical lexical path. The active value remains a detached snapshot.
    pub fn replace_source(
        &mut self,
        id: &ItemId,
        path: PathBuf,
        name: Option<String>,
    ) -> Result<(), PlaylistError> {
        let index = self.index(id)?;
        validate_item(id, &path, name.as_deref())?;
        let target = checked_target(path, id.clone())?;
        let generation = self.next_sequence()?;
        let revision = self.next_revision()?;
        self.entries[index] = Entry {
            target,
            name,
            readiness: Readiness::Pending,
            metadata: None,
            generation,
        };
        self.sequence = generation;
        self.revision = revision;
        Ok(())
    }
    /// Retry retains the ID and target, consumes a new token and clears metadata.
    pub fn retry(&mut self, id: &ItemId) -> Result<(), PlaylistError> {
        let index = self.index(id)?;
        let generation = self.next_sequence()?;
        let revision = self.next_revision()?;
        let entry = &mut self.entries[index];
        entry.generation = generation;
        entry.readiness = Readiness::Pending;
        entry.metadata = None;
        self.sequence = generation;
        self.revision = revision;
        Ok(())
    }
    /// Also updates known metadata for an unchanged generation. Once acquired,
    /// source authority cannot be replaced or removed without retry/replacement.
    pub fn mark_ready(
        &mut self,
        token: &EntryToken,
        metadata: Metadata,
    ) -> Result<(), PlaylistError> {
        let index = self.token_index(token)?;
        metadata.validate()?;
        let entry = &self.entries[index];
        if entry
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.source.as_ref())
            .is_some_and(|source| metadata.source.as_ref() != Some(source))
        {
            return Err(PlaylistError::SourceIdentityChanged);
        }
        if entry.readiness == Readiness::Ready && entry.metadata.as_ref() == Some(&metadata) {
            return Ok(());
        }
        let revision = self.next_revision()?;
        let entry = &mut self.entries[index];
        entry.readiness = Readiness::Ready;
        entry.metadata = Some(metadata);
        self.revision = revision;
        Ok(())
    }
    /// Failure preserves previously acquired metadata/authority for this generation.
    pub fn mark_failed(&mut self, token: &EntryToken, failure: &str) -> Result<(), PlaylistError> {
        let index = self.token_index(token)?;
        validate_text(failure, TextField::Failure, false)?;
        let readiness = Readiness::Failed(failure.into());
        if self.entries[index].readiness == readiness {
            return Ok(());
        }
        let revision = self.next_revision()?;
        self.entries[index].readiness = readiness;
        self.revision = revision;
        Ok(())
    }
    fn index(&self, id: &ItemId) -> Result<usize, PlaylistError> {
        validate_text(&id.0, TextField::ItemId, true)?;
        self.entries
            .iter()
            .position(|entry| entry.id() == id)
            .ok_or(PlaylistError::MissingItem)
    }
    fn token_index(&self, token: &EntryToken) -> Result<usize, PlaylistError> {
        self.entries
            .iter()
            .position(|entry| entry.id() == &token.id && entry.generation == token.generation)
            .ok_or(PlaylistError::StaleGeneration)
    }
    fn current_index(&self) -> Option<usize> {
        let current = self.current.as_ref()?;
        self.entries
            .iter()
            .position(|entry| entry.id() == current.id() && entry.generation == current.generation)
    }
    fn next_revision(&self) -> Result<u64, PlaylistError> {
        self.revision
            .checked_add(1)
            .ok_or(PlaylistError::CounterExhausted)
    }
    fn next_sequence(&self) -> Result<u64, PlaylistError> {
        self.sequence
            .checked_add(1)
            .ok_or(PlaylistError::CounterExhausted)
    }
    fn commit_order(&mut self, indices: &[usize], mode: SortMode) -> Result<(), PlaylistError> {
        if self.sort_mode == mode
            && indices
                .iter()
                .enumerate()
                .all(|(index, original)| index == *original)
        {
            return Ok(());
        }
        let revision = self.next_revision()?;
        let entries = indices
            .iter()
            .map(|index| self.entries[*index].clone())
            .collect();
        self.entries = entries;
        self.sort_mode = mode;
        self.revision = revision;
        Ok(())
    }
}

fn validate_text(value: &str, field: TextField, nonempty: bool) -> Result<(), PlaylistError> {
    if (nonempty && value.is_empty())
        || value.len() > MAX_PLAYLIST_TEXT_BYTES
        || value.contains('\0')
    {
        Err(PlaylistError::InvalidText(field))
    } else {
        Ok(())
    }
}
pub(super) fn validate_item(
    id: &ItemId,
    path: &std::path::Path,
    name: Option<&str>,
) -> Result<(), PlaylistError> {
    validate_text(&id.0, TextField::ItemId, true)?;
    let path = path
        .to_str()
        .ok_or(PlaylistError::InvalidText(TextField::Path))?;
    validate_text(path, TextField::Path, true)?;
    if let Some(name) = name {
        validate_text(name, TextField::Name, false)?;
    }
    Ok(())
}
fn checked_target(path: PathBuf, id: ItemId) -> Result<OpenTarget, PlaylistError> {
    OpenTarget::new(path, Some(id)).map_err(|_| PlaylistError::InvalidText(TextField::Path))
}
fn readiness_rank(readiness: &Readiness) -> u8 {
    match readiness {
        Readiness::Ready => 0,
        Readiness::Pending => 1,
        Readiness::Failed(_) => 2,
    }
}
