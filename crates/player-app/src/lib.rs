mod picture;
pub use picture::*;
mod thumbnails;
pub use thumbnails::*;
mod controls;
use controls::*;
mod store;
use store::*;
mod diagnostics;
pub use diagnostics::*;

// Slint 1.19.1's generated vtable macro explicitly allows internal unsafe code.
// Confine that compiler-generated boundary here; handwritten adapters forbid unsafe.
#[allow(unsafe_code)]
mod generated_ui {
    slint::include_modules!();
}
pub use generated_ui::{
    AudioTrackRow, CaptionLayer, FilmFact, FilmWindow, KeyNames, Look, OnlineSubtitleRow, Paint,
    PlayerWindow, PlaylistDiagnosticRow, PlaylistPlayback, PlaylistWindow, SettingsWindow,
    ShortcutRow, StorageFilm, StorageRow, SubtitleTrackRow, T, Words,
};

pub use player_subtitles as subtitles;
pub use presentation::{PresentationKey, PresentationUpdate, SampleKeyReader};

mod app;
pub use app::run_native_player;

mod playback_playlist;

mod online_subtitles;
mod updates;
mod words;

pub(crate) mod processing_coordinator;

pub(crate) mod audio_preparation;
