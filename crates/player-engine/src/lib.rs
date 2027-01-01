pub mod audio;
pub mod contracts;
pub mod live_contracts;
pub mod live_session;
pub mod native_bus;
pub mod native_epoch;
mod opening_diagnostics;
pub mod session;
pub mod subtitle_session;
pub use subtitle_session::caption_runtime;

pub mod profiling;
pub mod request_timing;
pub mod route_context;

pub mod subtitle_layers;

pub mod external_subtitles;
pub mod local_subtitles;

pub mod chapters;
pub mod playlist_inspection;
mod timed_text;

pub mod prepared_audio;

mod playback_carry;
pub mod sound_device;

/// The names that an MP4 file gives its sound tracks, with the numbers of the tracks. Reads the
/// file, so not for the thread of the window.
pub fn mp4_audio_names(path: &std::path::Path) -> Vec<(u32, String)> {
    subtitle_session::tx3g_samples::complementary::audio_names(path).unwrap_or_default()
}
