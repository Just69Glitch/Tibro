//! Owned worker messages. Native/rendering objects never enter UI snapshots.
use crate::{
    caption_runtime::{CaptionSettings, CaptionViewport},
    contracts::*,
    session::*,
};
use player_subtitles::SubtitleFrame;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Explicit opt-in owner-stepped gain duration. Existing constructors are immediate.
#[derive(Clone, Copy, Debug)]
pub struct GainRampOptions {
    pub duration: Duration,
}
/// Requested native transition duration. Only the additive constructors opt in.
#[derive(Clone, Copy, Debug)]
pub struct RateRampOptions {
    pub duration: Duration,
}
/// Half a second is what the user chose by ear (2026-12-24); 160 ms felt too quick.
impl Default for RateRampOptions {
    fn default() -> Self {
        Self {
            duration: Duration::from_millis(500),
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct LiveTransitionOptions {
    pub gain_ramp: Option<GainRampOptions>,
    pub rate_ramp: Option<RateRampOptions>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateTransitionPhase {
    Stable,
    Admitting,
    Interpolating,
    Configured,
    Failed,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateObservation {
    pub key: Option<DeliveryKey>,
    pub applied: f64,
    pub target: f64,
    pub requested_target: Option<f64>,
    pub active_request: Option<RequestId>,
    pub phase: RateTransitionPhase,
}
#[derive(Clone, Debug)]
pub struct PlaybackControlSnapshot {
    pub audio: AudioGainSnapshot,
    pub rate: RateObservation,
}

#[derive(Clone, Debug)]
pub struct AudioGainObservation {
    pub applied: AudioControl,
    pub target: AudioControl,
    pub active_request: Option<RequestId>,
}
#[derive(Clone, Debug)]
pub struct AudioGainSnapshot {
    pub playback: LiveSnapshot,
    pub gains: Vec<AudioGainObservation>,
}

pub const COMMAND_CAPACITY: usize = 32;
pub const COMPLETION_CAPACITY: usize = 32;
pub struct OutputCallbacks {
    pub compare_and_advance: TransitionObserver,
    pub publish_captions: Arc<dyn Fn(CaptionDelivery) + Send + Sync>,
    pub capture_audio: Option<Arc<dyn Fn(crate::audio::CapturedAudio) + Send + Sync>>,
}
pub struct CaptionDelivery {
    pub key: DeliveryKey,
    pub viewport_revision: u64,
    pub render_revision: u64,
    pub frame: SubtitleFrame,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundAudioPolicyOverride {
    pub identity: player_state::SourceIdentity,
    pub mode: player_core::audio_policy::AudioSelectionMode,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPolicyOpen {
    pub preferences: player_core::audio_policy::AudioPreferences,
    pub media_override: Option<BoundAudioPolicyOverride>,
    pub preferences_revision: u64,
}
/// Opt-in initial subtitle policy. Accepted saved layers remain authoritative.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubtitleSelectionOpen {
    pub preferences: player_core::subtitle_policy::SubtitlePreferences,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPolicyApply {
    pub identity: player_state::SourceIdentity,
    pub effective_preferences: player_core::audio_policy::AudioPreferences,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupAudioOrigin {
    GlobalPolicy,
    MediaOverride,
    SavedState,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupAudioPolicy {
    pub requested_mode: player_core::audio_policy::AudioSelectionMode,
    pub effective_mode: player_core::audio_policy::AudioSelectionMode,
    pub origin: StartupAudioOrigin,
    pub profile: Option<player_core::audio_policy::AudioProfile>,
    pub reason: Option<player_core::audio_policy::SelectionReason>,
    pub preferences_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitialAudio {
    All,
    Selected(Vec<TrackId>),
    Policy(AudioPolicyOpen),
}
#[derive(Clone, Debug)]
pub struct RestoredPlayback {
    pub identity: player_state::SourceIdentity,
    pub state: player_state::PlaybackState,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleLayer {
    pub id: player_state::LayerId,
    pub source: player_state::SubtitleSource,
    pub native_track: Option<TrackId>,
    pub settings: CaptionSettings,
    pub status: CaptionStatus,
    pub revision: u64,
}
pub struct LiveOpen {
    pub session: SessionId,
    pub path: PathBuf,
    pub outputs: NativeOutputs,
    pub callbacks: OutputCallbacks,
    pub initial_audio: InitialAudio,
    pub master_gain: f64,
    pub master_muted: bool,
    pub viewport: CaptionViewport,
    pub scratch: PathBuf,
}
pub struct LiveCommand {
    pub session: SessionId,
    pub request: RequestId,
    pub action: LiveAction,
}
pub enum LiveAction {
    Play,
    Pause,
    Seek(Duration),
    Rate(f64),
    Audio(AudioControl),
    SelectAudio(InitialAudio),
    ApplyAudioPolicy(AudioPolicyApply),
    RegisterLayer {
        id: player_state::LayerId,
        source: player_state::SubtitleSource,
    },
    LayerSettings {
        id: player_state::LayerId,
        settings: CaptionSettings,
    },
    EnableSelection(Vec<player_state::LayerId>),
    ResetTiming(player_state::LayerId),
    ResetStyle(player_state::LayerId),
    RemoveLayer(player_state::LayerId),
    RetryLayer(player_state::LayerId),
    SelectSubtitle(Option<TrackId>),
    CaptionSettings(CaptionSettings),
    Viewport {
        revision: u64,
        viewport: CaptionViewport,
    },
    RecoverOutput,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    Busy,
    Closed,
    WrongSession,
    DuplicateRequest,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LivePhase {
    Opening,
    Ready,
    Failed,
    Closed,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptionStatus {
    Unavailable,
    Preparing,
    Ready,
    Disabled,
    Failed(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionResult {
    Applied,
    Superseded,
    Cancelled,
    Rejected(String),
}
#[derive(Clone, Debug)]
pub struct Completion {
    pub request: RequestId,
    pub result: CompletionResult,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailMetadata {
    pub source: player_state::SourceIdentity,
    pub duration_ns: u64,
    pub video_ordinal: u32,
}
#[derive(Clone, Debug)]
pub struct LiveSnapshot {
    pub session: SessionId,
    pub revision: u64,
    pub phase: LivePhase,
    pub timeline: Option<TimelineSnapshot>,
    pub native: Option<crate::native_bus::NativeBusSnapshot>,
    pub ended: bool,
    pub media_info: Option<MediaInfo>,
    pub source_identity: Option<player_state::SourceIdentity>,
    pub thumbnail_metadata: Option<ThumbnailMetadata>,
    pub caption_preparation_busy: bool,
    pub native_playback_state: Option<PlaybackState>,
    pub audio: Vec<AudioControl>,
    pub enabled_audio: Vec<TrackId>,
    pub startup_audio_policy: Option<StartupAudioPolicy>,
    pub subtitle_layers: Vec<SubtitleLayer>,
    pub enabled_subtitles: Vec<player_state::LayerId>,
    pub caption_status: CaptionStatus,
    pub selected_subtitle: Option<TrackId>,
    pub caption_settings: CaptionSettings,
    pub viewport: CaptionViewport,
    pub viewport_revision: u64,
    pub render_revision: u64,
    pub completions: Vec<Completion>,
    pub last_error: Option<String>,
    /// The film could not be opened, or broke off.
    pub stopped: Option<Stopped>,
}

/// Why a film cannot be played any further.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    FileGone,
    DriveGone,
    /// It is there, but cannot be read or understood.
    Unreadable,
}
impl Stopped {
    /// Asks the disk, which can take long for a folder in the network.
    pub fn of(path: &Path) -> Self {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        if path.is_file() {
            Self::Unreadable
        } else if player_state::drive_is_there(&path) {
            Self::FileGone
        } else {
            Self::DriveGone
        }
    }
}
