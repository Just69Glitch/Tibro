//! Portable app-local shortcut catalogue and validated keymap values.
use std::{collections::BTreeMap, fmt};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActionId {
    TogglePlay,
    Stop,
    LoopVideo,
    SeekBackward,
    SeekForward,
    SeekLargeBackward,
    SeekLargeForward,
    RateDecrease,
    RateIncrease,
    RateReset,
    MasterMute,
    VolumeDecrease,
    VolumeIncrease,
    AudioAll,
    AudioNone,
    AudioPolicyReapply,
    AudioPolicyResetOverride,
    AudioTrackToggle,
    AudioTrackMute,
    AudioTrackSolo,
    SubtitleAll,
    SubtitleNone,
    SubtitleLayerToggle,
    SubtitleLayerSolo,
    SubtitleLayerRetry,
    SubtitleLayerRemove,
    SubtitleOffsetBackward,
    SubtitleOffsetForward,
    SubtitleTimingReset,
    SubtitleStyleReset,
    AudioPanel,
    SubtitlePanel,
    PlaylistNext,
    PlaylistPrevious,
    PlaylistDetails,
    PlaylistRemove,
    ThumbnailClear,
    ClosePlayer,
    FullscreenToggle,
    ExitFullscreen,
    OpenFile,
    ImportSubtitle,
    SettingsOpen,
    DiagnosticsOpen,
    PlaylistDetachDock,
    LoopPlaylist,
    MarkAdd,
    ChapterPrevious,
    ChapterNext,
}
impl ActionId {
    pub fn all() -> &'static [Self] {
        &[
            Self::TogglePlay,
            Self::Stop,
            Self::LoopVideo,
            Self::SeekBackward,
            Self::SeekForward,
            Self::SeekLargeBackward,
            Self::SeekLargeForward,
            Self::RateDecrease,
            Self::RateIncrease,
            Self::RateReset,
            Self::MasterMute,
            Self::VolumeDecrease,
            Self::VolumeIncrease,
            Self::AudioAll,
            Self::AudioNone,
            Self::AudioPolicyReapply,
            Self::AudioPolicyResetOverride,
            Self::AudioTrackToggle,
            Self::AudioTrackMute,
            Self::AudioTrackSolo,
            Self::SubtitleAll,
            Self::SubtitleNone,
            Self::SubtitleLayerToggle,
            Self::SubtitleLayerSolo,
            Self::SubtitleLayerRetry,
            Self::SubtitleLayerRemove,
            Self::SubtitleOffsetBackward,
            Self::SubtitleOffsetForward,
            Self::SubtitleTimingReset,
            Self::SubtitleStyleReset,
            Self::AudioPanel,
            Self::SubtitlePanel,
            Self::PlaylistNext,
            Self::PlaylistPrevious,
            Self::PlaylistDetails,
            Self::PlaylistRemove,
            Self::ThumbnailClear,
            Self::ClosePlayer,
            Self::FullscreenToggle,
            Self::ExitFullscreen,
            Self::OpenFile,
            Self::ImportSubtitle,
            Self::SettingsOpen,
            Self::DiagnosticsOpen,
            Self::PlaylistDetachDock,
            Self::LoopPlaylist,
            Self::MarkAdd,
            Self::ChapterPrevious,
            Self::ChapterNext,
        ]
    }
    pub fn stable_id(self) -> &'static str {
        match self {
            Self::TogglePlay => "transport.toggle-play",
            Self::Stop => "transport.stop",
            // The name in saved settings, from when one button did both.
            Self::LoopVideo => "transport.repeat",
            Self::SeekBackward => "transport.seek-backward",
            Self::SeekForward => "transport.seek-forward",
            Self::SeekLargeBackward => "transport.seek-large-backward",
            Self::SeekLargeForward => "transport.seek-large-forward",
            Self::RateDecrease => "transport.rate-decrease",
            Self::RateIncrease => "transport.rate-increase",
            Self::RateReset => "transport.rate-reset",
            Self::MasterMute => "audio.master-mute",
            Self::VolumeDecrease => "audio.volume-decrease",
            Self::VolumeIncrease => "audio.volume-increase",
            Self::AudioAll => "audio.all",
            Self::AudioNone => "audio.none",
            Self::AudioPolicyReapply => "audio.policy-reapply",
            Self::AudioPolicyResetOverride => "audio.policy-reset-override",
            Self::AudioTrackToggle => "audio.track-toggle",
            Self::AudioTrackMute => "audio.track-mute",
            Self::AudioTrackSolo => "audio.track-solo",
            Self::SubtitleAll => "subtitles.all",
            Self::SubtitleNone => "subtitles.none",
            Self::SubtitleLayerToggle => "subtitles.layer-toggle",
            Self::SubtitleLayerSolo => "subtitles.layer-solo",
            Self::SubtitleLayerRetry => "subtitles.layer-retry",
            Self::SubtitleLayerRemove => "subtitles.layer-remove",
            Self::SubtitleOffsetBackward => "subtitles.offset-backward",
            Self::SubtitleOffsetForward => "subtitles.offset-forward",
            Self::SubtitleTimingReset => "subtitles.timing-reset",
            Self::SubtitleStyleReset => "subtitles.style-reset",
            Self::AudioPanel => "panels.audio",
            Self::SubtitlePanel => "panels.subtitles",
            Self::PlaylistNext => "playlist.next",
            Self::PlaylistPrevious => "playlist.previous",
            Self::PlaylistDetails => "playlist.details",
            Self::PlaylistRemove => "playlist.remove",
            Self::ThumbnailClear => "thumbnails.clear",
            Self::ClosePlayer => "player.close",
            Self::FullscreenToggle => "player.fullscreen-toggle",
            Self::ExitFullscreen => "player.exit-fullscreen",
            Self::OpenFile => "player.open-file",
            Self::ImportSubtitle => "subtitles.import",
            Self::SettingsOpen => "settings.open",
            Self::DiagnosticsOpen => "diagnostics.open",
            Self::PlaylistDetachDock => "playlist.detach-dock",
            Self::LoopPlaylist => "playlist.loop",
            Self::MarkAdd => "marks.add",
            Self::ChapterPrevious => "marks.previous",
            Self::ChapterNext => "marks.next",
        }
    }
    pub fn parse(value: &str) -> Result<Self, ShortcutError> {
        Self::all()
            .iter()
            .copied()
            .find(|id| id.stable_id() == value)
            .ok_or(ShortcutError::UnknownAction)
    }
    pub fn spec(self) -> ActionSpec {
        use ActionId::*;
        let category = match self {
            TogglePlay => ActionCategory::Transport,
            Stop => ActionCategory::Transport,
            LoopVideo => ActionCategory::Transport,
            SeekBackward => ActionCategory::Transport,
            SeekForward => ActionCategory::Transport,
            SeekLargeBackward => ActionCategory::Transport,
            SeekLargeForward => ActionCategory::Transport,
            RateDecrease => ActionCategory::Transport,
            RateIncrease => ActionCategory::Transport,
            RateReset => ActionCategory::Transport,
            MasterMute => ActionCategory::Audio,
            VolumeDecrease => ActionCategory::Audio,
            VolumeIncrease => ActionCategory::Audio,
            AudioAll => ActionCategory::Audio,
            AudioNone => ActionCategory::Audio,
            AudioPolicyReapply => ActionCategory::Audio,
            AudioPolicyResetOverride => ActionCategory::Audio,
            AudioTrackToggle => ActionCategory::Audio,
            AudioTrackMute => ActionCategory::Audio,
            AudioTrackSolo => ActionCategory::Audio,
            SubtitleAll => ActionCategory::Subtitles,
            SubtitleNone => ActionCategory::Subtitles,
            SubtitleLayerToggle => ActionCategory::Subtitles,
            SubtitleLayerSolo => ActionCategory::Subtitles,
            SubtitleLayerRetry => ActionCategory::Subtitles,
            SubtitleLayerRemove => ActionCategory::Subtitles,
            SubtitleOffsetBackward => ActionCategory::Subtitles,
            SubtitleOffsetForward => ActionCategory::Subtitles,
            SubtitleTimingReset => ActionCategory::Subtitles,
            SubtitleStyleReset => ActionCategory::Subtitles,
            AudioPanel => ActionCategory::Audio,
            SubtitlePanel => ActionCategory::Subtitles,
            PlaylistNext => ActionCategory::Playlist,
            PlaylistPrevious => ActionCategory::Playlist,
            PlaylistDetails => ActionCategory::Playlist,
            PlaylistRemove => ActionCategory::Playlist,
            PlaylistDetachDock => ActionCategory::Playlist,
            LoopPlaylist => ActionCategory::Playlist,
            MarkAdd => ActionCategory::Transport,
            ChapterPrevious => ActionCategory::Transport,
            ChapterNext => ActionCategory::Transport,
            ThumbnailClear => ActionCategory::Cache,
            ClosePlayer => ActionCategory::Window,
            FullscreenToggle => ActionCategory::Window,
            ExitFullscreen => ActionCategory::Window,
            OpenFile => ActionCategory::Window,
            ImportSubtitle => ActionCategory::Subtitles,
            SettingsOpen => ActionCategory::Settings,
            DiagnosticsOpen => ActionCategory::Diagnostics,
        };
        let target = match self {
            AudioTrackToggle | AudioTrackMute | AudioTrackSolo => TargetKind::AudioTrack,
            SubtitleLayerToggle
            | SubtitleLayerSolo
            | SubtitleLayerRetry
            | SubtitleLayerRemove
            | SubtitleOffsetBackward
            | SubtitleOffsetForward
            | SubtitleTimingReset
            | SubtitleStyleReset => TargetKind::SubtitleLayer,
            PlaylistDetails | PlaylistRemove => TargetKind::PlaylistItem,
            Stop | LoopVideo | LoopPlaylist | AudioPanel | SubtitlePanel | PlaylistDetachDock
            | ClosePlayer | ThumbnailClear | FullscreenToggle | ExitFullscreen | OpenFile
            | ImportSubtitle | SettingsOpen | DiagnosticsOpen => TargetKind::App,
            _ => TargetKind::Playback,
        };
        let repeat = match self {
            SeekBackward
            | SeekForward
            | SeekLargeBackward
            | SeekLargeForward
            | RateDecrease
            | RateIncrease
            | VolumeDecrease
            | VolumeIncrease
            | SubtitleOffsetBackward
            | SubtitleOffsetForward => RepeatPolicy::Repeat,
            _ => RepeatPolicy::Once,
        };
        ActionSpec {
            id: self,
            category,
            target,
            repeat,
            support: ActionSupport::Current,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionCategory {
    Transport,
    Audio,
    Subtitles,
    Playlist,
    Window,
    Settings,
    Diagnostics,
    Cache,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    App,
    Playback,
    AudioTrack,
    SubtitleLayer,
    PlaylistItem,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatPolicy {
    Once,
    Repeat,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionSupport {
    Current,
    Deferred,
}
#[derive(Clone, Copy, Debug)]
pub struct ActionSpec {
    pub id: ActionId,
    pub category: ActionCategory,
    pub target: TargetKind,
    pub repeat: RepeatPolicy,
    pub support: ActionSupport,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Modifiers(u8);
impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const CONTROL: Self = Self(1);
    pub const ALT: Self = Self(2);
    pub const SHIFT: Self = Self(4);
    pub const META: Self = Self(8);
    pub fn from_bits(bits: u8) -> Result<Self, ShortcutError> {
        if bits & !15 != 0 {
            return Err(ShortcutError::InvalidChord);
        }
        Ok(Self(bits))
    }
    pub fn bits(self) -> u8 {
        self.0
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Chord {
    key: String,
    modifiers: Modifiers,
}
impl Chord {
    pub fn new(key: impl Into<String>, modifiers: Modifiers) -> Result<Self, ShortcutError> {
        let key = key.into();
        if key.is_empty() || key.len() > 24 || !key.is_ascii() {
            return Err(ShortcutError::InvalidKey);
        }
        let bits = modifiers.bits();
        if matches!(key.as_str(), "Escape" | "Tab")
            || (key == "F6" && bits == 0)
            || bits & Modifiers::META.bits() != 0
            || bits & 3 == 3
            || (bits & Modifiers::ALT.bits() != 0 && matches!(key.as_str(), "F4" | "Space"))
        {
            return Err(ShortcutError::ReservedChord);
        }
        if !valid_key(&key) {
            return Err(ShortcutError::InvalidKey);
        }
        Ok(Self { key, modifiers })
    }
    pub fn parse(value: &str) -> Result<Self, ShortcutError> {
        if value.is_empty() || value.len() > 96 || !value.is_ascii() {
            return Err(ShortcutError::InvalidChord);
        }
        let mut parts = value.split('+').collect::<Vec<_>>();
        let key = parts.pop().ok_or(ShortcutError::InvalidChord)?;
        let mut bits = 0;
        for part in parts {
            let bit = match part {
                "Ctrl" => 1,
                "Alt" => 2,
                "Shift" => 4,
                "Meta" => 8,
                _ => return Err(ShortcutError::InvalidChord),
            };
            if bits & bit != 0 {
                return Err(ShortcutError::InvalidChord);
            }
            bits |= bit;
        }
        Self::new(key, Modifiers::from_bits(bits)?)
    }
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }
}
fn valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() == 4 && key.starts_with("Key") && bytes[3].is_ascii_uppercase() {
        return true;
    }
    if bytes.len() == 6 && key.starts_with("Digit") && bytes[5].is_ascii_digit() {
        return true;
    }
    if bytes.len() == 7 && key.starts_with("Numpad") && bytes[6].is_ascii_digit() {
        return true;
    }
    if let Some(number) = key.strip_prefix('F')
        && let Ok(number_value) = number.parse::<u8>()
        && (1..=24).contains(&number_value)
        && number == number_value.to_string()
    {
        return true;
    }
    matches!(
        key,
        "NumpadAdd"
            | "NumpadSubtract"
            | "NumpadMultiply"
            | "NumpadDivide"
            | "NumpadDecimal"
            | "NumpadEnter"
            | "ArrowLeft"
            | "ArrowRight"
            | "ArrowUp"
            | "ArrowDown"
            | "Home"
            | "End"
            | "PageUp"
            | "PageDown"
            | "Space"
            | "Enter"
            | "Backspace"
            | "Delete"
            | "Insert"
            | "Minus"
            | "Equal"
            | "BracketLeft"
            | "BracketRight"
            | "Backslash"
            | "Semicolon"
            | "Quote"
            | "Comma"
            | "Period"
            | "Slash"
            | "Backquote"
    )
}
impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (bit, label) in [(1, "Ctrl+"), (2, "Alt+"), (4, "Shift+"), (8, "Meta+")] {
            if self.modifiers.bits() & bit != 0 {
                f.write_str(label)?;
            }
        }
        f.write_str(&self.key)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutError {
    UnknownAction,
    InvalidKey,
    InvalidChord,
    ReservedChord,
    Conflict { first: ActionId, second: ActionId },
    TooManyOverrides,
    NotBindable,
}
impl fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAction => f.write_str("unknown shortcut action"),
            Self::InvalidKey => f.write_str("invalid physical shortcut key"),
            Self::InvalidChord => f.write_str("invalid shortcut chord"),
            Self::ReservedChord => f.write_str("reserved shortcut chord"),
            Self::Conflict { first, second } => write!(
                f,
                "shortcut conflict: {} and {}",
                first.stable_id(),
                second.stable_id()
            ),
            Self::TooManyOverrides => f.write_str("too many shortcut overrides"),
            Self::NotBindable => f.write_str("action cannot be bound"),
        }
    }
}
impl std::error::Error for ShortcutError {}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingOverride {
    Bound(Chord),
    Unbound,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShortcutPreferences {
    pub overrides: BTreeMap<ActionId, BindingOverride>,
}
impl ShortcutPreferences {
    pub fn effective_binding(&self, action: ActionId) -> Option<Chord> {
        match self.overrides.get(&action) {
            Some(BindingOverride::Bound(chord)) => Some(chord.clone()),
            Some(BindingOverride::Unbound) => None,
            // Keys that came later never take one that the user gave to something else.
            None => default_binding(action).filter(|chord| {
                let later = matches!(
                    action,
                    ActionId::MarkAdd | ActionId::ChapterPrevious | ActionId::ChapterNext
                );
                let taken = BindingOverride::Bound(chord.clone());
                !(later && self.overrides.values().any(|own| *own == taken))
            }),
        }
    }
    pub fn validate(&self) -> Result<(), ShortcutError> {
        if self.overrides.len() > ActionId::all().len() {
            return Err(ShortcutError::TooManyOverrides);
        }
        let mut used = BTreeMap::new();
        for action in ActionId::all().iter().copied() {
            if let Some(chord) = self.effective_binding(action)
                && let Some(first) = used.insert(chord, action)
            {
                return Err(ShortcutError::Conflict {
                    first,
                    second: action,
                });
            }
        }
        Ok(())
    }
    pub fn apply_patch(&mut self, patch: &ShortcutPatch) -> Result<(), ShortcutError> {
        patch.validate()?;
        let mut candidate = self.clone();
        match patch {
            ShortcutPatch::Bind { action, chord } => {
                candidate
                    .overrides
                    .insert(*action, BindingOverride::Bound(chord.clone()));
            }
            ShortcutPatch::Unbind(action) => {
                candidate
                    .overrides
                    .insert(*action, BindingOverride::Unbound);
            }
            ShortcutPatch::Reset(action) => {
                candidate.overrides.remove(action);
            }
            ShortcutPatch::ResetAll => candidate.overrides.clear(),
        }
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }
    pub fn resolve(
        &self,
        chord: &Chord,
        context: ShortcutContext,
        repeat: bool,
    ) -> Option<ActionId> {
        if context != ShortcutContext::Player || self.validate().is_err() {
            return None;
        }
        ActionId::all().iter().copied().find(|action| {
            (!repeat || action.spec().repeat == RepeatPolicy::Repeat)
                && self.effective_binding(*action).as_ref() == Some(chord)
        })
    }
}
fn default_binding(action: ActionId) -> Option<Chord> {
    let (key, modifiers) = match action {
        ActionId::TogglePlay => ("Space", Modifiers::NONE),
        ActionId::SeekBackward => ("ArrowLeft", Modifiers::NONE),
        ActionId::SeekForward => ("ArrowRight", Modifiers::NONE),
        ActionId::SeekLargeBackward => ("ArrowLeft", Modifiers::SHIFT),
        ActionId::SeekLargeForward => ("ArrowRight", Modifiers::SHIFT),
        ActionId::MasterMute => ("KeyM", Modifiers::NONE),
        ActionId::RateDecrease => ("Comma", Modifiers::NONE),
        ActionId::RateIncrease => ("Period", Modifiers::NONE),
        ActionId::FullscreenToggle => ("KeyF", Modifiers::NONE),
        ActionId::MarkAdd => ("KeyB", Modifiers::NONE),
        ActionId::ChapterPrevious => ("PageUp", Modifiers::NONE),
        ActionId::ChapterNext => ("PageDown", Modifiers::NONE),
        _ => return None,
    };
    Some(Chord {
        key: key.into(),
        modifiers,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutPatch {
    Bind { action: ActionId, chord: Chord },
    Unbind(ActionId),
    Reset(ActionId),
    ResetAll,
}
impl ShortcutPatch {
    pub fn validate(&self) -> Result<(), ShortcutError> {
        if let Self::Bind { chord, .. } = self {
            Chord::new(chord.key(), chord.modifiers())?;
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutContext {
    Player,
    Widget,
    TextEntry,
    Capture,
    Modal,
    Inactive,
}
