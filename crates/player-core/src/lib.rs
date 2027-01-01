//! Portable policy domain; implementation follows failing tests.
//! Portable policy values shared by persistence and native playback.
#![forbid(unsafe_code)]

pub mod audio_policy;
pub mod cache_auto_cleanup_settings;
pub mod cache_capacity_settings;
pub mod cache_expiry_settings;
pub mod cache_location_settings;
pub mod cache_prune_settings;
pub mod increment_settings;
pub mod jobs;
pub mod shortcuts;
pub mod subtitle_policy;
pub mod transport_settings;
pub mod window_settings;

pub mod thumbnail_policy;

pub mod audio_processing;

pub mod subtitle_processing;
