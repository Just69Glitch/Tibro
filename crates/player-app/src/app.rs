#![forbid(unsafe_code)]
//! UI coordinator: one native owner, one latest pending replacement, no UI joins.
use crate::playback_playlist::{PlaylistCommand, PlaylistEffect, PlaylistRuntime};
use crate::playback_thumbnail_ui::PlaybackThumbnailUi;
use crate::playback_thumbnails::{PlaybackThumbnailContext, PlaybackThumbnails};
use crate::profile_reporter::{ProfileReporter, parse_enable, parse_native_trace};
use crate::words::key;
use crate::{
    AudioTrackRow, PlayerWindow, SubtitleTrackRow,
    presentation::{
        ClipVideoStats, LatestFrame, NativeSinkStats, PresentationKey, Presenter, keyed_video_sink,
        native_sink_stats,
    },
    renderer::{RendererMode, RendererObserver},
    telemetry::CumulativeCounter,
};
use crate::{
    shared_controls::{CaptionPart, Intent, Intents, RATES, Target, percent, physical_viewport},
    shared_hud,
    ui_commands::UiCommands,
};
use gstreamer::prelude::*;
use player_core::subtitle_policy::SubtitlePreferences;
use player_core::transport_settings::{TransportAction, TransportPreferences};
use player_engine::profiling::{Counter, Profiler, Span};
use player_engine::request_timing::{
    Fence as TimingFence, Operation as TimedOperation, Outcome as TimedOutcome, OwnerStage,
};
use player_engine::{
    caption_runtime::{CaptionSettings, CaptionViewport},
    contracts::DeliveryKey,
    live_session::*,
    session::{
        AudioControl, AudioOutputMode, NativeOutputs, PlaybackState, SessionId, TrackDescriptor,
        TrackKind, reserve_session_id,
    },
};
use slint::ComponentHandle;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

fn source_intent(path: String) -> Intent {
    match player_state::OpenTarget::new(path.into(), None) {
        Ok(target) => Intent::OpenSource(target),
        Err(_) => Intent::InputError(key::MESSAGES_PLAYBACK_SOURCE_PATH_MUST_UNICODE),
    }
}
fn key(key: DeliveryKey) -> PresentationKey {
    PresentationKey {
        session: key.session.0,
        transition: key.transition.0,
    }
}
struct PendingOpen {
    session: SessionId,
}
struct LoadedOpen {
    session: SessionId,
    restored: Option<RestoredPlayback>,
    policy: AudioPolicyOpen,
    subtitles: SubtitleSelectionOpen,
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    subtitle_revision: u64,
}
impl LoadedOpen {
    fn defaults(session: SessionId) -> Self {
        Self {
            session,
            restored: None,
            subtitles: SubtitleSelectionOpen::default(),
            subtitle_revision: 0,
            policy: AudioPolicyOpen {
                preferences: Default::default(),
                media_override: None,
                preferences_revision: 0,
            },
        }
    }
}
#[derive(Clone, Copy)]
enum FirstPicture {
    Opening,
    Waiting(PresentationKey, Duration, Instant),
    Done,
}
struct Active {
    first_picture: FirstPicture,
    session: SessionId,
    live: LiveSession,
    sink: gstreamer_app::AppSink,
    closing: bool,
}
#[derive(Clone, PartialEq, Eq)]
enum Control {
    Audio(Option<player_engine::session::TrackId>),
    AudioSelection,
    Rate,
    Layer(player_state::LayerId),
    LayerRemoval(player_state::LayerId),
    LayerSelection,
    LegacyCaption,
}
enum CaptionEdit {
    Settings,
    ResetStyle,
    ResetTiming,
}
struct ImportRequest {
    session: SessionId,
    path: PathBuf,
    reuse: Option<player_state::LayerId>,
}
enum LoadPurpose {
    Open,
    Import(Option<player_state::LayerId>),
    AudioPolicy,
}
struct LoadFlight {
    ticket: u64,
    session: SessionId,
    purpose: LoadPurpose,
}
struct PolicyOperation {
    session: SessionId,
    target: player_state::OpenTarget,
    identity: player_state::SourceIdentity,
    ticket: u64,
    reset: bool,
    native_request: Option<player_engine::contracts::RequestId>,
}
struct TrackControl {
    descriptor: TrackDescriptor,
    enabled: bool,
    gain: f64,
    muted: bool,
}
#[derive(Clone, Copy, Debug)]
struct TransportPending {
    ticket: u64,
    value: Option<TransportPreferences>,
}
struct State {
    storage: Option<crate::state_worker::PersistenceWorker>,
    pending_save: Option<crate::state_worker::SaveState>,
    load_flight: Option<LoadFlight>,
    open_loaded: Option<LoadedOpen>,
    pending_import: Option<ImportRequest>,
    discarded_import_ticket: Option<u64>,
    audio_policy: Option<PolicyOperation>,
    policy_notice: Option<String>,
    rejected_reset: Option<player_engine::contracts::RequestId>,
    storage_next: u64,
    storage_close: Option<u64>,
    storage_error: Option<String>,
    load_error: Option<String>,
    save_failed: bool,
    last_captured: Option<player_state::PlaybackState>,
    /// The user had the open film forgotten: it is not written again until it is opened again.
    forgotten: bool,
    shutdown_started: Option<Instant>,
    last_save: Instant,
    pending_controls: Vec<(Control, player_engine::contracts::RequestId)>,
    in_flight: Vec<player_engine::contracts::RequestId>,
    layers: Vec<SubtitleLayer>,
    desired_layers: Vec<player_state::LayerId>,
    profiler: Profiler,
    target: Option<player_state::OpenTarget>,
    source_dirty: bool,
    scratch: PathBuf,
    active: Option<Active>,
    pending: Option<PendingOpen>,
    shutdown: bool,
    closed_ack: Option<SessionId>,
    commands: UiCommands,
    delivery: LatestFrame,
    endpoint_presentation: Option<EndpointPresentation>,
    viewport: CaptionViewport,
    viewport_revision: u64,
    render_revision: u64,
    captions: CaptionSettings,
    master_gain: f64,
    master_muted: bool,
    rate_index: usize,
    rate_reconcile: bool,
    desired_paused: bool,
    play_request: Option<player_engine::contracts::RequestId>,
    audio: Vec<TrackControl>,
    subtitle_tracks: Vec<TrackDescriptor>,
    subtitle_index: usize,
    models_dirty: bool,
    initialized: bool,
    snapshot: Option<LiveSnapshot>,
    optimistic_seek: Option<(player_engine::contracts::RequestId, Duration)>,
    error: Option<String>,
    queue_drops: CumulativeCounter,
    base_drops: CumulativeCounter,
    renderer_label: &'static str,
    thumbnails: Option<PlaybackThumbnails>,
    thumbnail_error: Option<String>,
    thumbnail_admission_hold: bool,
    thumbnail_mailbox_pending: bool,
    playlist: Option<PlaylistRuntime>,
    playlist_open: Option<(player_state::playlist::EntryToken, player_state::OpenTarget)>,
    playlist_autoplay_next: bool,
    playlist_loop: bool,
    video_loop: VideoLoop,
    marks: marks::FilmMarks,
    /// What follows this end of the film is decided.
    end_seen: bool,
    /// The film that the list opened by itself and that is not ready yet.
    followed: Option<SessionId>,
    audio_names: track_names::FileNames,
    /// A film chosen in the window starts to play; one named at the start waits.
    play_chosen: bool,
    playlist_play_after_open: Option<SessionId>,
    playlist_error: Option<String>,
    /// Where the film that is being opened was left.
    continued: Option<Duration>,
    transport_preferences: Option<TransportPreferences>,
    transport_revision: Option<u64>,
    transport_pending: Option<TransportPending>,
    transport_notice: Option<String>,
    window_settings: window_preferences::WindowSettings,
    thumbnail_preferences: thumbnail_preferences::Settings,
    subtitle_processing: subtitle_processing::Settings,
    current_media_usage: current_media_usage::Usage,
    processing_settings: processing_settings::Settings,
    derived_clear_ui: derived_clear_frontend::Settings,
    absent: absent::Absent,
    shortcut_settings: shortcuts::ShortcutSettings,
    increment_settings: increments::IncrementSettings,
    audio_settings: audio_settings::Settings,
    cache_prune_settings: cache_prune_settings::Settings,
    cache_auto_cleanup: cache_auto_cleanup::Controller,
    cache_expiry: cache_expiry::Controller,
    capacity: cache_capacity_settings::Settings,
    cache_location: cache_location_settings::Settings,
    cache_history: cache_history::Settings,
    cache_migration: cache_migration::Settings,
    migration_ui: cache_migration_frontend::Settings,

    gain_ramp: Option<GainRampOptions>,
    graphics_card_pictures: bool,
    rate_ramp: Option<RateRampOptions>,
    font_cache: player_engine::subtitle_session::font_cache::EmbeddedFontCacheSlot,

    manifest_persistence: playlist_persistence::Settings,
    playlist_view: playlist_frontend::Settings,
    thumbnail_ui: PlaybackThumbnailUi,
    thumbnail_clear_all: bool,
    thumbnail_clear_hover: bool,
}
impl State {
    fn cache_control_diagnostics_observation(
        &self,
    ) -> Option<player_thumbnails::client::CacheControlDiagnostics> {
        self.thumbnails
            .as_ref()
            .map(PlaybackThumbnails::cache_control_diagnostics)
    }

    fn background_diagnostics_observation(
        &self,
    ) -> Option<player_thumbnails::client::BackgroundDiagnostics> {
        self.thumbnails
            .as_ref()
            .map(PlaybackThumbnails::background_diagnostics)
    }

    fn new_profiled(
        target: Option<player_state::OpenTarget>,
        scratch: PathBuf,
        delivery: LatestFrame,
        profiler: Profiler,
    ) -> Self {
        let session = SessionId(delivery.accepted_key().session);
        if let Some(timing) = profiler.request_timing()
            && target.is_some()
        {
            timing.accept(TimedOperation::open(session), None);
        }
        delivery.set_video_ready(false);
        Self {
            storage: None,
            pending_save: None,
            load_flight: None,
            open_loaded: None,
            pending_import: None,
            discarded_import_ticket: None,
            audio_policy: None,
            policy_notice: None,
            rejected_reset: None,
            storage_next: 1,
            storage_close: None,
            storage_error: None,
            load_error: None,
            save_failed: false,
            last_captured: None,
            forgotten: false,
            shutdown_started: None,
            last_save: Instant::now(),
            pending_controls: vec![],
            in_flight: vec![],
            layers: vec![],
            desired_layers: vec![],
            profiler,
            pending: target.as_ref().map(|_| PendingOpen { session }),
            target,
            source_dirty: true,
            scratch,
            active: None,
            shutdown: false,
            closed_ack: None,
            commands: UiCommands::new(session),
            delivery,
            endpoint_presentation: None,
            viewport: CaptionViewport {
                width: 640,
                height: 360,
            },
            viewport_revision: 0,
            render_revision: 0,
            captions: CaptionSettings::default(),
            master_gain: 0.25,
            master_muted: false,
            rate_index: 4,
            rate_reconcile: false,
            desired_paused: true,
            play_request: None,
            audio: vec![],
            subtitle_tracks: vec![],
            subtitle_index: 0,
            models_dirty: true,
            initialized: false,
            snapshot: None,
            optimistic_seek: None,
            error: None,
            queue_drops: CumulativeCounter::default(),
            base_drops: CumulativeCounter::default(),
            renderer_label: "software presentation",
            thumbnails: None,
            thumbnail_error: None,
            thumbnail_admission_hold: false,
            thumbnail_mailbox_pending: false,
            playlist: None,
            playlist_open: None,
            playlist_autoplay_next: false,
            playlist_loop: false,
            video_loop: VideoLoop::default(),
            marks: Default::default(),
            end_seen: false,
            followed: None,
            audio_names: track_names::FileNames::default(),
            play_chosen: false,
            playlist_play_after_open: None,
            playlist_error: None,
            continued: None,
            transport_preferences: None,
            transport_revision: None,
            transport_pending: None,
            transport_notice: None,
            window_settings: window_preferences::WindowSettings::default(),
            thumbnail_preferences: Default::default(),
            subtitle_processing: Default::default(),
            current_media_usage: Default::default(),
            processing_settings: Default::default(),
            derived_clear_ui: Default::default(),
            absent: Default::default(),
            shortcut_settings: Default::default(),
            increment_settings: Default::default(),
            audio_settings: Default::default(),
            cache_prune_settings: Default::default(),
            cache_auto_cleanup: Default::default(),
            cache_expiry: Default::default(),
            capacity: Default::default(),
            cache_location: Default::default(),
            cache_history: Default::default(),
            cache_migration: Default::default(),
            migration_ui: Default::default(),

            gain_ramp: None,
            graphics_card_pictures: false,
            rate_ramp: None,
            font_cache: Default::default(),

            manifest_persistence: Default::default(),
            playlist_view: Default::default(),
            thumbnail_ui: PlaybackThumbnailUi::default(),
            thumbnail_clear_all: true,
            thumbnail_clear_hover: true,
        }
    }

    fn configure_player(&mut self) {
        self.configure_gain();
        self.rate_ramp = Some(RateRampOptions::default());
    }

    fn configure_gain(&mut self) {
        self.gain_ramp = Some(GainRampOptions {
            duration: Duration::from_millis(160),
        });
    }
}

mod shortcuts;
use shortcuts::*;

mod cache;
use cache::*;
mod thumbnails;
use thumbnails::*;
mod processing;
use processing::*;
mod playlist;
use playlist::*;
mod sound;
use sound::*;
mod window;
use window::*;
mod subtitles;
use subtitles::*;
mod session;
use session::*;

pub use launch::run_native_player;
use launch::*;
use video_loop::VideoLoop;
use view::*;
use window_loop::*;

pub(crate) use playlist_window::attributes as window_attributes;

impl State {
    fn install_font_cache(&self, bridge: &PlaybackThumbnails) {
        let assets = bridge.font_asset_client();
        self.font_cache
            .install(Arc::new(font_cache::SharedFontCache(assets.clone())));
        // The measured capsule prototype is opt-in only in controlled tests.
        // The maintained player retains its faster native preparation route.
    }
}
