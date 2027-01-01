//! Private immutable handoff between the native filter and the owner.
use player_core::shortcuts::{ActionId, ShortcutPreferences};
use player_engine::session::{SessionId, TrackId};
use player_state::{LayerId, playlist::EntryToken};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Capture {
    pub session: Option<SessionId>,
    pub audio: Option<TrackId>,
    pub layer: Option<LayerId>,
    pub occurrence: Option<EntryToken>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Eligibility {
    pub preferences: Option<ShortcutPreferences>,
    pub revision: u64,
    pub generation: u64,
    pub available: BTreeSet<ActionId>,
    pub capture: Capture,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Gesture {
    pub action: ActionId,
    pub revision: u64,
    pub generation: u64,
    pub capture: Capture,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    Unavailable,
    MissingTarget,
    Busy,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiEffect {
    ToggleAudioPanel,
    ToggleSubtitlePanel,
    TogglePlaylistApart,
    ToggleVideoLoop,
    TogglePlaylistLoop,
    ToggleFullscreen,
    ExitFullscreen,
    OpenFile,
    ImportSubtitle,
    OpenSettings,
    ToggleDiagnostics,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchResult {
    Submitted,
    Ui(UiEffect),
    Unavailable,
    MissingTarget,
    Busy,
    Stale,
}
