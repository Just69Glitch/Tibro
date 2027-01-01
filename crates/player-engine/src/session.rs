pub(crate) use crate::audio::rate_transition::RateStepStatus;
use crate::audio::{AudioGraph, CapturedAudio};
use crate::contracts::*;
use crate::profiling::Profiler;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_pbutils as pb;
use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrackId(pub String);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Video,
    Subtitle,
    Other,
}
#[derive(Clone, Debug)]
pub struct TrackDescriptor {
    pub id: TrackId,
    pub source_index: u32,
    pub kind: TrackKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
}
#[derive(Clone, Debug)]
pub struct MediaInfo {
    pub duration: Option<Duration>,
    pub tracks: Vec<TrackDescriptor>,
}
#[derive(Clone, Debug)]
pub struct OpenRequest {
    pub path: PathBuf,
    pub enabled_audio: Vec<TrackId>,
}
#[derive(Clone, Debug)]
pub struct AudioControl {
    pub track: Option<TrackId>,
    pub gain: f64,
    pub muted: bool,
}
#[derive(Debug)]
pub enum SessionError {
    TrackMismatch(TrackId),
    Native(String),
    InvalidControl(String),
    Closed,
    NoAudioSelected,
    Unsupported(String),
    MetadataOverflow(String),
    Timeout,
    DeviceRecoveryRequired,
    TransitionFailed,
    Obsolete,
}
impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for SessionError {}
pub(crate) fn native(e: impl std::fmt::Display) -> SessionError {
    SessionError::Native(e.to_string())
}
#[derive(Debug)]
pub struct PlaybackEvent {
    pub session: SessionId,
    pub kind: PlaybackEventKind,
}
#[derive(Debug)]
pub enum PlaybackEventKind {
    Ended,
    DeviceLost(String),
    Recovered,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackState {
    Paused,
    Playing,
    NeedsOutputRecovery,
    TransitionFailed,
    Closed,
}
pub(crate) struct Discovery {
    pub info: MediaInfo,
    pub ids: Vec<(TrackId, String)>,
    pub collection: Vec<(String, String)>,
    pub source_stamp: u64,
    // Common audio origin proved across every discovered audio ID.
    pub native_origin: Option<u64>,
    pub native_video_origin: Option<u64>,
}

// Scoped by an owned fixture path; never changes the native graph or metadata.

/// Nobody notices a picture that is this much later than its sound.
pub(crate) const MAX_LATE: Duration = Duration::from_millis(50);

fn validate_audio_selection(
    discovery: &Discovery,
    enabled_audio: &[TrackId],
) -> Result<(), SessionError> {
    if enabled_audio.len() > 32 {
        return Err(SessionError::InvalidControl(
            "at most 32 audio tracks may be enabled".into(),
        ));
    }
    let mut unique = HashSet::new();
    for id in enabled_audio {
        if !unique.insert(id)
            || !discovery
                .info
                .tracks
                .iter()
                .any(|t| &t.id == id && t.kind == TrackKind::Audio)
        {
            return Err(SessionError::TrackMismatch(id.clone()));
        }
    }
    Ok(())
}
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
pub fn reserve_session_id() -> SessionId {
    SessionId(NEXT_SESSION.fetch_add(1, Ordering::Relaxed))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioOutputMode {
    NativeDevice,
    FastCapture,
    ClockedCapture,
}
#[derive(Clone, Debug)]
pub struct NativeOutputs {
    pub audio_mode: AudioOutputMode,
    pub video: Option<gst::Element>,
    pub subtitle: Option<gst::Element>,
}

pub type TransitionObserver =
    std::sync::Arc<dyn Fn(DeliveryKey, DeliveryKey) -> bool + Send + Sync>;

thread_local! { static FLOWING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
/// Runs the key change of one small step of a speed change. The observer is called inside it,
/// on this thread.
pub fn flowing<R>(change: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            FLOWING.set(self.0);
        }
    }
    let _reset = Reset(FLOWING.replace(true));
    change()
}
/// For an observer: whether the new key is only such a step, which plays on from the same place.
/// Any other new key is a jump, a new output or a direct change.
pub fn is_flowing() -> bool {
    FLOWING.get()
}

pub struct FeasibilitySession {
    observed_pcm_position: std::cell::Cell<Option<(DeliveryKey, Duration)>>,
    /// When the sound output was last made ready or used.
    output_used: Instant,
    retained_pcm_graph: bool,
    profiler: Profiler,
    diagnostic: Option<crate::opening_diagnostics::OpeningDiagnostic>,
    opening_scope: &'static str,
    observer: Option<TransitionObserver>,
    id: SessionId,
    request: OpenRequest,
    graph: Option<AudioGraph>,
    rate_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    configured_rate_step: Option<(DeliveryKey, f64)>,
    controls: Vec<AudioControl>,
    discovery: Arc<Discovery>,
    // A prepared discovery is usable only while its immutable source is leased.
    _source_guard: Option<crate::subtitle_session::CaptionSource>,
    prepared_audio: Option<Arc<crate::prepared_audio::PreparedRoute>>,
    /// Deliberately no native graph; distinct from failed/recovering graph=None.
    idle_timeline: bool,
    retained_cursor: Option<retained_rate_carry::clock::TerminalCursor>,
    timeline_anchor: Instant,
    timeline_ended: bool,
    outputs: NativeOutputs,
    av: AvSelection,
    key: DeliveryKey,
    duration: Option<Duration>,
    clock_mode: ClockMode,
    state: PlaybackState,
    rate: f64,
    position: Duration,
}
#[derive(Default)]
struct OpeningSource<'a> {
    prepared: Option<(
        &'a crate::subtitle_session::CaptionSource,
        &'a TransitionBudget,
    )>,
    retained_pcm: bool,
}

impl FeasibilitySession {
    /// Creates a preroll-paused graph with exactly one native audio output.
    pub fn open(request: OpenRequest) -> Result<Self, SessionError> {
        Self::build(request, false)
    }
    /// Controlled backpressured native appsink; no full-track extraction.
    pub fn open_capture(request: OpenRequest) -> Result<Self, SessionError> {
        Self::build(request, true)
    }
    fn build(request: OpenRequest, capture_output: bool) -> Result<Self, SessionError> {
        Self::open_av(
            reserve_session_id(),
            request,
            AvSelection::default(),
            NativeOutputs {
                audio_mode: if capture_output {
                    AudioOutputMode::FastCapture
                } else {
                    AudioOutputMode::NativeDevice
                },
                video: None,
                subtitle: None,
            },
        )
    }
    pub fn open_av(
        id: SessionId,
        request: OpenRequest,
        av: AvSelection,
        outputs: NativeOutputs,
    ) -> Result<Self, SessionError> {
        Self::open_av_inner(
            id,
            request,
            av,
            outputs,
            None,
            Profiler::default(),
            OpeningSource::default(),
        )
    }
    /// Nonblocking mailbox observer runs before initial preroll and all epochs.
    pub fn open_av_observed(
        id: SessionId,
        request: OpenRequest,
        av: AvSelection,
        outputs: NativeOutputs,
        observer: TransitionObserver,
    ) -> Result<Self, SessionError> {
        Self::open_av_observed_profiled(id, request, av, outputs, observer, Profiler::default())
    }
    /// Observed open with opt-in bounded diagnostics, retained through recovery.
    pub fn open_av_observed_profiled(
        id: SessionId,
        request: OpenRequest,
        av: AvSelection,
        outputs: NativeOutputs,
        observer: TransitionObserver,
        profiler: Profiler,
    ) -> Result<Self, SessionError> {
        Self::open_av_inner(
            id,
            request,
            av,
            outputs,
            Some(observer),
            profiler,
            OpeningSource::default(),
        )
    }
    /// The source owns both the protected file and its unforgeable discovery.
    pub(crate) fn open_av_prepared(
        id: SessionId,
        request: OpenRequest,
        av: AvSelection,
        outputs: NativeOutputs,
        observer: TransitionObserver,
        profiler: Profiler,
        prepared: (&crate::subtitle_session::CaptionSource, &TransitionBudget),
    ) -> Result<Self, SessionError> {
        Self::open_av_inner(
            id,
            request,
            av,
            outputs,
            Some(observer),
            profiler,
            OpeningSource {
                prepared: Some(prepared),
                retained_pcm: false,
            },
        )
    }
    pub(crate) fn open_av_prepared_retained(
        id: SessionId,
        request: OpenRequest,
        av: AvSelection,
        outputs: NativeOutputs,
        observer: TransitionObserver,
        profiler: Profiler,
        prepared: (&crate::subtitle_session::CaptionSource, &TransitionBudget),
    ) -> Result<Self, SessionError> {
        Self::open_av_inner(
            id,
            request,
            av,
            outputs,
            Some(observer),
            profiler,
            OpeningSource {
                prepared: Some(prepared),
                retained_pcm: true,
            },
        )
    }
    fn open_av_inner(
        id: SessionId,
        mut request: OpenRequest,
        av: AvSelection,
        outputs: NativeOutputs,
        observer: Option<TransitionObserver>,
        profiler: Profiler,
        opening: OpeningSource<'_>,
    ) -> Result<Self, SessionError> {
        let prepared = opening.prepared;
        let key = DeliveryKey {
            session: id,
            transition: TransitionId(0),
        };
        let owner = observer.clone().map(|observe| {
            Arc::new(move || observe(key, key)) as Arc<dyn Fn() -> bool + Send + Sync>
        });
        let standalone_budget = TransitionBudget::new(None, owner);
        let budget = prepared.map_or(&standalone_budget, |(_, budget)| budget);
        budget.stage("prepared-source");
        budget.check()?;
        let (discovery, source_guard) = if let Some((source, _)) = prepared {
            (
                source.prepared_discovery(&request.path, budget)?,
                Some(source.clone()),
            )
        } else {
            (Arc::new(discover_controlled(&request.path, budget)?), None)
        };
        validate_audio_selection(&discovery, &request.enabled_audio)?;
        request.enabled_audio = discovery
            .info
            .tracks
            .iter()
            .filter(|t| request.enabled_audio.contains(&t.id))
            .map(|t| t.id.clone())
            .collect();
        for (id, kind) in [
            (&av.video, TrackKind::Video),
            (&av.subtitle, TrackKind::Subtitle),
        ] {
            if let Some(id) = id
                && !discovery
                    .info
                    .tracks
                    .iter()
                    .any(|t| t.id == *id && t.kind == kind)
            {
                return Err(SessionError::TrackMismatch(id.clone()));
            }
        }
        if av.subtitle.is_some() || outputs.subtitle.is_some() {
            return Err(SessionError::Unsupported(
                "subtitle runtime is not implemented in B1".into(),
            ));
        }
        if av.video.is_some() != outputs.video.is_some() {
            return Err(SessionError::InvalidControl(
                "selection/output mismatch or no selected streams".into(),
            ));
        }
        if let Some(sink) = &outputs.video
            && (sink.parent().is_some()
                || sink.current_state() != gst::State::Null
                || sink.static_pad("sink").is_none())
        {
            return Err(SessionError::InvalidControl(
                "video sink must be unparented, NULL, and have a static sink pad".into(),
            ));
        }
        if let Some(sink) = &outputs.video {
            // A computer too slow to show every picture skips the late ones. Without this,
            // picture and sound run later and later. The output for smooth speed changes has
            // no such property: it waits for each picture it hands on, and skips before that.
            if sink.find_property("max-lateness").is_some() {
                sink.set_property("max-lateness", MAX_LATE.as_nanos() as i64);
                sink.set_property("qos", true);
            }
            let terminal =
                retained_rate_carry::claim_target(sink).map_err(SessionError::InvalidControl)?;
            let sink = terminal.as_ref().unwrap_or(sink);
            crate::native_epoch::claim_output(sink)?;
        }
        if observer.as_ref().is_some_and(|observe| !observe(key, key)) {
            return Err(SessionError::Obsolete);
        }
        let idle_timeline = request.enabled_audio.is_empty() && av.video.is_none();
        let controls: Vec<_> = discovery
            .info
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Audio)
            .map(|t| AudioControl {
                track: Some(t.id.clone()),
                gain: 1.0,
                muted: false,
            })
            .chain(std::iter::once(AudioControl {
                track: None,
                gain: 1.0,
                muted: false,
            }))
            .collect();
        budget.stage("graph-build");
        let graph = if idle_timeline {
            None
        } else {
            if opening.retained_pcm {
                Some(AudioGraph::build_av_prepared_with_pcm_port(
                    &request,
                    &discovery,
                    source_guard.as_ref(),
                    &av,
                    &outputs,
                    key,
                    &profiler,
                    &controls,
                    budget,
                    None,
                    true,
                )?)
            } else {
                Some(AudioGraph::build_av_controlled(
                    &request,
                    &discovery,
                    source_guard.as_ref(),
                    &av,
                    &outputs,
                    key,
                    &profiler,
                    &controls,
                    budget,
                )?)
            }
        };
        budget.check()?;
        let clock_mode = graph
            .as_ref()
            .map_or(ClockMode::SystemFallback, AudioGraph::clock_mode);
        let duration = discovery.info.duration;
        Ok(Self {
            profiler,
            diagnostic: budget.diagnostic.clone(),
            opening_scope: "restore-transition",
            observed_pcm_position: std::cell::Cell::new(None),
            output_used: Instant::now(),
            retained_pcm_graph: opening.retained_pcm,
            observer,
            id,
            request,
            graph,
            rate_wake: None,
            configured_rate_step: None,
            controls,
            discovery,
            _source_guard: source_guard,
            prepared_audio: None,
            idle_timeline,
            retained_cursor: None,
            timeline_anchor: Instant::now(),
            timeline_ended: false,
            outputs,
            av,
            key,
            duration,
            clock_mode,
            state: PlaybackState::Paused,
            rate: 1.0,
            position: Duration::ZERO,
        })
    }
    pub fn snapshot(&self) -> Result<TimelineSnapshot, SessionError> {
        if self.state == PlaybackState::Closed {
            return Err(SessionError::Closed);
        }
        // Recovery may have disposed the failed graph before a replacement can
        // be built. Its owned timeline remains authoritative until retry/Close.
        Ok(TimelineSnapshot {
            key: self.key,
            state: self.state,
            position: if matches!(self.state, PlaybackState::Playing | PlaybackState::Paused) {
                if self.idle_timeline {
                    self.timeline_position()
                } else {
                    self.graph
                        .as_ref()
                        .and_then(|graph| {
                            let place = self.retained_position(graph);
                            // Native EOS can stop at the final produced buffer's
                            // end, before container duration (for example unchanged
                            // qtrle frames). Completion is authoritative; preserve
                            // intentional near-end pauses until EOS is observed.
                            let bus = graph.bus.snapshot();
                            if bus.eos && (place.is_none() || bus.error.is_none()) {
                                self.duration.or_else(|| graph.position())
                            } else {
                                place.or_else(|| graph.position())
                            }
                        })
                        .unwrap_or(self.position)
                }
            } else {
                self.position
            },
            duration: self.duration,
            rate: self.rate,
            clock_mode: self.clock_mode,
        })
    }
    /// The place of a graph with smooth changes. None without its cursor or port.
    fn retained_position(&self, graph: &AudioGraph) -> Option<Duration> {
        let previous = self
            .observed_pcm_position
            .get()
            .filter(|(key, _)| *key == self.key)
            .map(|(_, position)| position);
        let port = graph.retained_pcm.as_ref();
        let place = (self.retained_cursor.as_ref())
            .and_then(|cursor| cursor.position(self.key, &graph.pipeline, self.duration))
            .or_else(|| {
                // The sound may take over again. Never go back then.
                let position = port?.handle().ordinary_position(self.key)?;
                Some(previous.map_or(position, |last| last.max(position)))
            });
        // The clock of a lost device runs away. The error comes first, so look for it last.
        if place.is_some() && graph.bus.snapshot().error.is_none() {
            self.observed_pcm_position
                .set(place.map(|position| (self.key, position)));
            return place;
        }
        (port.is_some() || place.is_some()).then(|| previous.unwrap_or(self.position))
    }
    pub(crate) fn sound_misfit(&self) -> Option<&str> {
        self.graph.as_ref()?.sound_misfit.as_deref()
    }
    /// The clock of the output while it should run.
    pub(crate) fn running_clock(&self) -> Option<(DeliveryKey, u64)> {
        if self.native_playback_state() != Some(PlaybackState::Playing) {
            return None;
        }
        let clock = self.graph.as_ref()?.pipeline.clock()?;
        Some((self.key, clock.time().nseconds()))
    }
    pub(crate) fn native_playback_state(&self) -> Option<PlaybackState> {
        self.check_owner().ok()?;
        self.require_active().ok()?;
        let state = native_pipeline_playback_state(&self.graph.as_ref()?.pipeline);
        // A replacement may invalidate this owner during the native query.
        self.check_owner().ok()?;
        state
    }
    pub(crate) fn check_owner(&self) -> Result<(), SessionError> {
        if self
            .observer
            .as_ref()
            .is_some_and(|observe| !observe(self.key, self.key))
        {
            return Err(SessionError::Obsolete);
        }
        Ok(())
    }
    fn next_transition(&mut self) -> Result<(), SessionError> {
        let next = DeliveryKey {
            transition: TransitionId(
                self.key
                    .transition
                    .0
                    .checked_add(1)
                    .ok_or_else(|| native("transition exhausted"))?,
            ),
            ..self.key
        };
        if self
            .observer
            .as_ref()
            .is_some_and(|observe| !observe(self.key, next))
        {
            return Err(SessionError::Obsolete);
        }
        if let Some(timing) = self.profiler.request_timing() {
            timing.advance_route(self.key, next);
        }
        if let Some(place) = (self.graph.as_ref()).and_then(|g| self.retained_position(g)) {
            self.position = place;
        }
        self.retained_cursor = None;
        self.output_used = Instant::now();
        self.key = next;
        Ok(())
    }
    pub fn native_bus_snapshot(
        &self,
    ) -> Result<crate::native_bus::NativeBusSnapshot, SessionError> {
        if self.idle_timeline && self.state != PlaybackState::Closed {
            // Owned logical EOS is not a native bus message or clock observation.
            return Ok(crate::native_bus::NativeBusSnapshot::default());
        }
        Ok(self
            .graph
            .as_ref()
            .ok_or(SessionError::Closed)?
            .bus
            .snapshot())
    }
    pub fn drain_native_metadata(&self) -> Result<crate::native_bus::NativeMetadata, SessionError> {
        if self.idle_timeline && self.state != PlaybackState::Closed {
            return Ok(crate::native_bus::NativeMetadata::default());
        }
        Ok(self
            .graph
            .as_ref()
            .ok_or(SessionError::Closed)?
            .bus
            .drain_metadata())
    }
    pub fn id(&self) -> SessionId {
        self.id
    }
    pub fn state(&self) -> PlaybackState {
        self.state
    }
    /// All discovered track controls in discovery order, followed by master.
    /// Disabled controls remain editable and are installed before native preroll.
    pub fn audio_controls(&self) -> &[AudioControl] {
        &self.controls
    }
    /// Successfully applied IDs, always in discovery order.
    pub fn enabled_audio(&self) -> Vec<TrackId> {
        self.request.enabled_audio.clone()
    }
    /// Deliberate audio-only None mode; no decoder, output or native clock exists.
    pub fn is_idle_timeline(&self) -> bool {
        self.idle_timeline && self.state != PlaybackState::Closed
    }
    fn timeline_position(&self) -> Duration {
        let position = if self.state == PlaybackState::Playing {
            self.position
                .saturating_add(self.timeline_anchor.elapsed().mul_f64(self.rate))
        } else {
            self.position
        };
        self.duration
            .map_or(position, |duration| position.min(duration))
    }
    pub(crate) fn set_opening_scope(&mut self, scope: &'static str) {
        self.opening_scope = scope;
    }
    pub(crate) fn finish_opening_diagnostic(&mut self) {
        self.diagnostic = None;
        if let Some(graph) = &mut self.graph {
            graph.finish_opening_diagnostic();
        }
    }
    fn budget(&self, cancelled: Option<Arc<AtomicBool>>) -> TransitionBudget {
        let key = self.key;
        let owner = self.observer.clone().map(|observe| {
            Arc::new(move || observe(key, key)) as Arc<dyn Fn() -> bool + Send + Sync>
        });
        let budget = TransitionBudget::new(cancelled, owner);
        if let Some(diagnostic) = &self.diagnostic {
            budget.with_diagnostic(diagnostic.clone(), self.opening_scope)
        } else {
            budget
        }
    }
    fn require_active(&self) -> Result<(), SessionError> {
        match self.state {
            PlaybackState::Closed => Err(SessionError::Closed),
            PlaybackState::NeedsOutputRecovery => Err(SessionError::DeviceRecoveryRequired),
            PlaybackState::TransitionFailed => Err(SessionError::TransitionFailed),
            _ => Ok(()),
        }
    }
    pub(crate) fn note_ready_route(&self) {
        use crate::route_context::{AudioSink, Graph, RouteContext};
        let Some(timing) = self.profiler.request_timing() else {
            return;
        };
        if !matches!(self.state, PlaybackState::Playing | PlaybackState::Paused)
            || !timing.route_pending(self.key)
        {
            return;
        }
        let mut route = RouteContext {
            key: self.key,
            at_ns: 0,
            graph: if self.idle_timeline {
                Graph::Idle
            } else {
                Graph::Unavailable
            },
            selected_audio: 0,
            selected_video: false,
            omitted: 0,
            audio_sink: if self.idle_timeline {
                AudioSink::NoAudio
            } else {
                AudioSink::Unavailable
            },
            sink_factory: None,
            audio_ingress: None,
            video_ingress: None,
            clock_policy: None,
            clock_class: None,
            branches: Vec::new(),
        };
        if let Some(graph) = &self.graph {
            graph.observe_route(&self.discovery, &self.av, &mut route);
        }
        route.at_ns = timing.now();
        timing.publish_route(route);
    }
    pub(crate) fn reject_retained_selection(&mut self, previous: Vec<TrackId>) {
        // The replacement never became a deliverable terminal. Retire it
        // through normal graph teardown, keep the new generation fenced,
        // and retain the last published selection for retry or Close.
        self.state = PlaybackState::TransitionFailed;
        self.request.enabled_audio = previous;
        drop(self.graph.take());
    }
    pub fn select_audio(&mut self, selection: Vec<TrackId>) -> Result<(), SessionError> {
        self.select_audio_cancellable(selection, Arc::new(AtomicBool::new(false)))
    }
    /// Side-effect-free selection checks shared by explicit selection and the
    /// opt-in live owner's gain-settlement boundary. The selecting call repeats
    /// this preflight so later source/cancellation changes remain real failures.
    pub(crate) fn validate_audio_selection_cancellable(
        &self,
        selection: &[TrackId],
        cancelled: Arc<AtomicBool>,
    ) -> Result<PathBuf, SessionError> {
        self.check_owner()?;
        if self.state == PlaybackState::Closed {
            return Err(SessionError::Closed);
        }
        if self.state == PlaybackState::NeedsOutputRecovery {
            return Err(SessionError::DeviceRecoveryRequired);
        }
        validate_audio_selection(&self.discovery, selection)?;
        let path = self.request.path.canonicalize().map_err(native)?;
        if source_stamp(&path)? != self.discovery.source_stamp {
            return Err(native("Source changed since discovery"));
        }
        self.budget(Some(cancelled)).check()?;
        Ok(path)
    }
    /// Cancellation is checked around native boundaries and ≤25ms state waits.
    /// Native plugin calls may themselves block. A cancelled quiesced transition
    /// stays failed/stopped until a subsequent successful selection or Close.
    pub fn select_audio_cancellable(
        &mut self,
        selection: Vec<TrackId>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<(), SessionError> {
        let path = self.validate_audio_selection_cancellable(&selection, cancelled.clone())?;
        let selection: Vec<_> = self
            .discovery
            .info
            .tracks
            .iter()
            .filter(|t| selection.contains(&t.id))
            .map(|t| t.id.clone())
            .collect();
        if selection == self.request.enabled_audio && self.state != PlaybackState::TransitionFailed
        {
            return Ok(());
        }
        let position = self.snapshot()?.position;
        let resume = self.state == PlaybackState::Playing;
        self.next_transition()?;
        let budget = self.budget(Some(cancelled));
        self.position = position;
        self.idle_timeline = false;
        // Do not allocate or activate a replacement until old native streaming
        // is NULL and disposed. At most one playback graph/clock is active.
        let result = (|| {
            if let Some(graph) = self.graph.take() {
                crate::audio::rate_transition::cancel(Some(&graph))?;
                graph.set_state(gst::State::Null)?;
                graph.wait_for_state_controlled(gst::State::Null, &budget)?;
                drop(graph);
            }
            budget.check()?;

            if selection.is_empty() && self.av.video.is_none() {
                if source_stamp(&path)? != self.discovery.source_stamp {
                    return Err(native("Source changed during selection"));
                }
                return Ok(None);
            }
            let request = OpenRequest {
                path: self.request.path.clone(),
                enabled_audio: selection.clone(),
            };
            let graph = AudioGraph::build_av_prepared_with_pcm_port(
                &request,
                &self.discovery,
                self._source_guard.as_ref(),
                &self.av,
                &self.outputs,
                self.key,
                &self.profiler,
                &self.controls,
                &budget,
                self.prepared_audio.clone(),
                self.retained_pcm_graph,
            )?;
            self.inherit_rate_transitions(&graph, &budget)?;
            // Flush startup data, qualify the target segment and restore shared
            // position/rate. Playback resumes only after the final owner check.
            graph.seek_controlled(self.rate, position, self.key, false, &budget)?;
            budget.check()?;
            if source_stamp(&path)? != self.discovery.source_stamp {
                return Err(native("Source changed during selection"));
            }
            if resume {
                graph.set_state(gst::State::Playing)?;
            }
            budget.check()?;
            Ok(Some(graph))
        })();
        match result {
            Ok(graph) => {
                self.clock_mode = graph
                    .as_ref()
                    .map_or(ClockMode::SystemFallback, AudioGraph::clock_mode);
                self.idle_timeline = graph.is_none();
                self.graph = graph;
                self.request.enabled_audio = selection;
                self.timeline_anchor = Instant::now();
                self.timeline_ended = false;
                self.state = if resume {
                    PlaybackState::Playing
                } else {
                    PlaybackState::Paused
                };
                Ok(())
            }
            Err(error) => {
                self.state = PlaybackState::TransitionFailed;
                Err(error)
            }
        }
    }
    fn graph(&self) -> Result<&AudioGraph, SessionError> {
        if self.state == PlaybackState::NeedsOutputRecovery {
            return Err(SessionError::DeviceRecoveryRequired);
        }
        if self.state == PlaybackState::TransitionFailed {
            return Err(SessionError::TransitionFailed);
        }
        self.graph.as_ref().ok_or(SessionError::Closed)
    }
    pub fn set_audio(&mut self, control: AudioControl) -> Result<(), SessionError> {
        self.check_owner()?;
        self.require_active()?;
        if !control.gain.is_finite() {
            return Err(SessionError::InvalidControl("gain must be finite".into()));
        }
        let control = AudioControl {
            gain: control.gain.clamp(0.0, 1.5),
            ..control
        };
        let index = self
            .controls
            .iter()
            .position(|c| c.track == control.track)
            .ok_or_else(|| {
                SessionError::TrackMismatch(control.track.clone().expect("master always retained"))
            })?;
        if let Some(graph) = &self.graph
            && control
                .track
                .as_ref()
                .is_none_or(|id| self.request.enabled_audio.contains(id))
            && !self.request.enabled_audio.is_empty()
        {
            graph.set_audio(&control)?;
        }
        self.controls[index] = control;
        Ok(())
    }
    pub(crate) fn timing_key(&self) -> DeliveryKey {
        self.key
    }
    pub(crate) fn timing_modalities(&self, captions: bool) -> crate::request_timing::Modalities {
        use crate::request_timing::{Applicability::*, Modalities};
        Modalities {
            video: if self.av.video.is_some() {
                Expected
            } else {
                NotApplicable
            },
            pcm: if self.request.enabled_audio.is_empty() {
                NotApplicable
            } else if self.outputs.audio_mode == AudioOutputMode::NativeDevice {
                Unavailable
            } else {
                Expected
            },
            captions: if captions { Expected } else { NotApplicable },
        }
    }

    pub fn seek(&mut self, position: Duration) -> Result<(), SessionError> {
        self.seek_at(self.rate, position)
    }
    /// A jump that also sets the speed.
    pub(crate) fn seek_at(&mut self, rate: f64, position: Duration) -> Result<(), SessionError> {
        self.require_active().inspect_err(|_error| {})?;
        self.cancel_rate_step().inspect_err(|_error| {})?;
        self.require_active().inspect_err(|_error| {})?;
        // If the jump fails, the film is still where it was.
        self.position = self.snapshot()?.position;
        self.next_transition().inspect_err(|_error| {})?;
        if self.idle_timeline {
            self.position = self
                .duration
                .map_or(position, |duration| position.min(duration));
            self.timeline_anchor = Instant::now();
            self.timeline_ended = false;
            self.rate = rate;
            return Ok(());
        }
        if let Err(error) = self.graph()?.seek_controlled(
            rate,
            position,
            self.key,
            self.state == PlaybackState::Playing,
            &self.budget(None),
        ) {
            self.state = PlaybackState::TransitionFailed;
            return Err(error);
        }
        self.rate = rate;
        self.position = position;
        Ok(())
    }
    fn inherit_rate_transitions(
        &self,
        graph: &AudioGraph,
        budget: &TransitionBudget,
    ) -> Result<(), SessionError> {
        if self.retained_pcm_graph && graph.retained_pcm.is_none() {
            return Ok(());
        }
        let requires_pitch = graph.retained_pcm.is_some();
        if let Some(wake) = self.rate_wake.as_ref()
            && let Err(error) =
                crate::audio::rate_transition::enable(Some(graph), wake.clone(), budget)
            && (!crate::audio::rate_transition::is_unavailable(&error) || requires_pitch)
        {
            return Err(error);
        }
        Ok(())
    }
    pub(crate) fn enable_rate_transitions(
        &mut self,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), SessionError> {
        self.check_owner()?;
        self.require_active()?;
        if self.state != PlaybackState::Paused {
            return Err(SessionError::InvalidControl(
                "rate transitions enable requires paused startup".into(),
            ));
        }
        if self.retained_pcm_graph
            && (self.graph.as_ref()).is_some_and(|graph| graph.retained_pcm.is_none())
        {
            // This graph has no mixer, or a sound device that does not fit. Keep only
            // the callback needed by inherit_rate_transitions for the next graph.
            self.rate_wake = Some(wake);
            return Ok(());
        }
        let position = self.snapshot()?.position;
        let result = crate::audio::rate_transition::enable(
            self.graph.as_ref(),
            wake.clone(),
            &self.budget(None),
        );
        match result {
            Err(e) => {
                if !crate::audio::rate_transition::is_unavailable(&e) {
                    self.state = PlaybackState::TransitionFailed;
                }
                Err(e)
            }
            Ok(()) => {
                self.rate_wake = Some(wake);
                let result = (|| {
                    self.next_transition()?;
                    self.graph()?.seek_controlled(
                        self.rate,
                        position,
                        self.key,
                        false,
                        &self.budget(None),
                    )
                })();
                if result.is_err() {
                    self.state = PlaybackState::TransitionFailed;
                }
                result
            }
        }
    }
    pub(crate) fn prepare_rate_step(&mut self, ratio: f64) -> Result<(), SessionError> {
        self.check_owner()?;
        self.require_active()?;
        crate::audio::rate_transition::validate(ratio)?;
        if self.configured_rate_step.is_some() {
            return Err(SessionError::InvalidControl(
                "rate step is already pending".into(),
            ));
        }
        if self.state != PlaybackState::Playing || self.idle_timeline {
            self.configured_rate_step = Some((self.key, ratio));
            Ok(())
        } else {
            crate::audio::rate_transition::prepare(self.graph.as_ref(), self.key, ratio)
        }
    }
    pub(crate) fn poll_rate_step(
        &mut self,
        cancelled: bool,
    ) -> Result<RateStepStatus, SessionError> {
        if cancelled {
            self.cancel_rate_step()?;
            return Ok(RateStepStatus::Cancelled);
        }
        if let Err(error) = self.check_owner() {
            self.cancel_rate_step()?;
            return Err(error);
        }
        if let Err(error) = self.require_active() {
            self.cancel_rate_step()?;
            return Err(error);
        }
        if let Some((key, ratio)) = self.configured_rate_step.take() {
            if key != self.key {
                return Ok(RateStepStatus::Cancelled);
            }
            self.configure_rate(ratio)?;
            return Ok(RateStepStatus::Applied {
                key: self.key,
                actual_rate: ratio,
                flowing: false,
            });
        }
        match crate::audio::rate_transition::poll(self.graph.as_ref(), self.key, false)? {
            crate::audio::rate_transition::Poll::Pending => Ok(RateStepStatus::Pending),
            crate::audio::rate_transition::Poll::Done(status) => Ok(status),
            crate::audio::rate_transition::Poll::Ready(permit) => {
                if self.graph()?.pipeline != *permit.pipeline() {
                    return Ok(RateStepStatus::Cancelled);
                }
                let mut advanced = false;
                let result = (*permit).commit(|seq| {
                    self.check_owner()?;
                    self.next_transition()?;
                    advanced = true;
                    crate::audio::rate_transition::begin_epoch(self.graph()?, self.key, seq)?;
                    Ok(self.key)
                });
                match result {
                    Ok(RateStepStatus::Applied {
                        key,
                        actual_rate,
                        flowing,
                    }) => {
                        self.rate = actual_rate;
                        if let Some(position) = self.graph()?.position() {
                            self.position = position;
                        }
                        Ok(RateStepStatus::Applied {
                            key,
                            actual_rate,
                            flowing,
                        })
                    }
                    Err(error) => {
                        if advanced {
                            self.state = PlaybackState::TransitionFailed;
                        }
                        Err(error)
                    }
                    other => other,
                }
            }
        }
    }
    pub(crate) fn cancel_rate_step(&mut self) -> Result<(), SessionError> {
        self.configured_rate_step = None;
        crate::audio::rate_transition::cancel(self.graph.as_ref())
    }
    pub(crate) fn rate_step_ready_generation(&self) -> u64 {
        crate::audio::rate_transition::generation(self.graph.as_ref())
    }
    pub fn set_rate(&mut self, rate: f64) -> Result<(), SessionError> {
        Self::validate_saved_rate(rate)?;
        self.configure_rate(rate)
    }
    fn validate_saved_rate(rate: f64) -> Result<(), SessionError> {
        if ![0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0].contains(&rate) {
            return Err(SessionError::InvalidControl(
                "unsupported playback rate".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn restore_paused_at(
        &mut self,
        rate: f64,
        position: Duration,
    ) -> Result<(), SessionError> {
        Self::validate_saved_rate(rate)?;
        self.check_owner()?;
        self.require_active()?;
        if self.state != PlaybackState::Paused || self.idle_timeline {
            return Err(SessionError::InvalidControl(
                "expected paused native restore".into(),
            ));
        }
        self.configure_rate_at(rate, Some(position))
    }
    fn configure_rate(&mut self, rate: f64) -> Result<(), SessionError> {
        self.configure_rate_at(rate, None)
    }
    fn configure_rate_at(
        &mut self,
        rate: f64,
        restore: Option<Duration>,
    ) -> Result<(), SessionError> {
        self.cancel_rate_step()?;
        self.require_active()?;
        let position = match restore {
            Some(position) => position,
            None => self.snapshot()?.position,
        };
        self.position = position;
        self.next_transition()?;
        if self.idle_timeline {
            self.position = position;
            self.rate = rate;
            self.timeline_anchor = Instant::now();
            return Ok(());
        }
        if let Err(error) = self.graph()?.seek_controlled(
            rate,
            position,
            self.key,
            self.state == PlaybackState::Playing,
            &self.budget(None),
        ) {
            self.state = PlaybackState::TransitionFailed;
            return Err(error);
        }
        self.rate = rate;
        self.position = position;
        Ok(())
    }
    pub fn play(&mut self) -> Result<(), SessionError> {
        self.check_owner()?;
        self.require_active()?;
        if self.state != PlaybackState::Playing {
            self.cancel_rate_step()?;
            self.require_active()?;
        }
        if self.idle_timeline {
            if self
                .duration
                .is_some_and(|duration| self.timeline_position() >= duration)
            {
                self.seek(Duration::ZERO)?;
            }
            if self.state != PlaybackState::Playing {
                self.timeline_anchor = Instant::now();
            }
            self.state = PlaybackState::Playing;
            return Ok(());
        }
        if self.state == PlaybackState::NeedsOutputRecovery {
            return Err(SessionError::DeviceRecoveryRequired);
        }
        if self.graph()?.bus.snapshot().eos {
            self.seek(Duration::ZERO)?;
        } else if self.state == PlaybackState::Paused
            && (self.output_is_old() || self.graph()?.pause_is_stuck())
        {
            let position = self.snapshot()?.position;
            self.seek(position)?;
        }
        self.graph()?.set_state(gst::State::Playing)?;
        if self.state == PlaybackState::Paused
            && let Some(cursor) = &self.retained_cursor
        {
            cursor.resume();
        }
        self.state = PlaybackState::Playing;
        Ok(())
    }
    pub fn pause(&mut self) -> Result<(), SessionError> {
        self.pause_mix(false)
    }
    pub(crate) fn pause_mix(&mut self, _restore_before_play: bool) -> Result<(), SessionError> {
        self.check_owner()?;
        self.require_active()?;
        self.cancel_rate_step()?;
        self.require_active()?;
        if self.idle_timeline {
            self.position = self.timeline_position();
            self.state = PlaybackState::Paused;
            return Ok(());
        }
        let held = self.retained_cursor.as_ref().and_then(|cursor| {
            let graph = self.graph.as_ref()?;
            cursor
                .position(self.key, &graph.pipeline, self.duration)
                .and_then(|_| self.retained_position(graph))
        });
        if self.state == PlaybackState::Playing {
            self.output_used = Instant::now();
        }
        if _restore_before_play && held.is_none() {
            return Err(native(
                "cannot retire processed mix without a paused cursor",
            ));
        }
        let paused_mix = if _restore_before_play && let Some(port) = &self.graph()?.retained_pcm {
            match port.pause_processed(&self.graph()?.pipeline, self.key) {
                Ok(value) => value,
                Err(err) => {
                    self.state = PlaybackState::TransitionFailed;
                    return Err(err);
                }
            }
        } else {
            false
        };
        if !paused_mix {
            let graph = self.graph()?;
            let ordinary = if self.state == PlaybackState::Playing
                && !_restore_before_play
                && let Some(port) = &graph.retained_pcm
            {
                port.pause_ordinary(self.key)?;
                graph
                    .pipeline
                    .set_state(gst::State::Paused)
                    .map_err(native)?;
                true
            } else {
                false
            };
            if !ordinary {
                graph.set_state(gst::State::Paused)?;
            }
        }
        if let Some(cursor) = &self.retained_cursor {
            if let Some(position) = held {
                cursor.pause(position);
                self.position = position;
            } else {
                self.retained_cursor = None;
            }
        }
        self.state = PlaybackState::Paused;
        Ok(())
    }
    pub fn capture(&mut self, timeout: Duration) -> Result<Option<CapturedAudio>, SessionError> {
        self.graph()?.capture(timeout)
    }
    /// Native adapter hook; the session owner must serialize all mutations.
    pub(crate) fn retained_pause_position(&self) -> Result<Duration, SessionError> {
        self.check_owner()?;
        if self.state != PlaybackState::Paused || self.retained_cursor.is_none() {
            return Err(native("no accepted paused output cursor"));
        }
        Ok(self.position)
    }
    pub(crate) fn fail_retained_output(
        &mut self,
        observed: &gst::Pipeline,
    ) -> Result<(), SessionError> {
        self.check_owner()?;
        if !self.retained_pcm_graph || &self.graph()?.pipeline != observed {
            return Err(SessionError::Obsolete);
        }
        self.position = self.snapshot()?.position;
        self.state = PlaybackState::TransitionFailed;
        Ok(())
    }
    pub(crate) fn pcm_handle(&self) -> Option<crate::audio::retained_pcm::PcmHandle> {
        self.graph
            .as_ref()?
            .retained_pcm
            .as_ref()
            .map(|port| port.handle())
    }
    pub fn native_output(&self) -> Result<gst::Element, SessionError> {
        Ok(self.graph()?.output.clone())
    }
    pub fn poll_event(&mut self, timeout: Duration) -> Result<Option<PlaybackEvent>, SessionError> {
        self.check_owner()?;
        // A queued seek can observe a sink error before the owner drains the bus.
        // Keep the last committed position. Never service or restart a failed graph.
        if self.state == PlaybackState::TransitionFailed
            && let Some(detail) = self
                .graph
                .as_ref()
                .and_then(|graph| graph.bus.take_output_error())
        {
            self.retire_output()?;
            return Ok(Some(PlaybackEvent {
                session: self.id,
                kind: PlaybackEventKind::DeviceLost(detail),
            }));
        }
        self.require_active()?;
        if self.idle_timeline {
            let started = Instant::now();
            loop {
                self.check_owner()?;
                if !self.timeline_ended
                    && self.state == PlaybackState::Playing
                    && self
                        .duration
                        .is_some_and(|duration| self.timeline_position() >= duration)
                {
                    self.timeline_ended = true;
                    return Ok(Some(PlaybackEvent {
                        session: self.id,
                        kind: PlaybackEventKind::Ended,
                    }));
                }
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Ok(None);
                }
                // Caller-selected wait, independent of native transition budget.
                // ZERO remains nonblocking; no callback or UI thread is involved.
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
        }
        let graph = self.graph()?;
        // Latched errors take priority over clock recovery. A lost output may
        // post ClockLost and Error together; restarting it would obscure recovery.
        let event = graph.bus.wait_event(timeout);
        let kind = match event {
            None => {
                graph.service_bus()?;
                return Ok(None);
            }
            Some(crate::native_bus::BusEvent::Ended) => PlaybackEventKind::Ended,
            Some(crate::native_bus::BusEvent::Error { detail, output }) => {
                if !output {
                    self.position = self.snapshot()?.position;
                    self.next_transition()?;
                    let stopped = self.graph()?.set_state(gst::State::Null);
                    self.state = PlaybackState::TransitionFailed;
                    stopped?;
                    return Err(native(detail));
                }
                self.retire_output()?;
                PlaybackEventKind::DeviceLost(detail)
            }
        };
        Ok(Some(PlaybackEvent {
            session: self.id,
            kind,
        }))
    }
    /// Stops the output for good, at the place it has reached. `recover_output` makes a new one.
    pub(crate) fn retire_output(&mut self) -> Result<(), SessionError> {
        self.position = self.snapshot()?.position;
        self.next_transition()?;
        self.state = PlaybackState::NeedsOutputRecovery;
        if let Some(graph) = &self.graph {
            graph.set_state(gst::State::Null)?;
        }
        Ok(())
    }
    /// An output error that `poll_event` has not reported yet.
    pub(crate) fn output_failed(&self) -> bool {
        (self.graph.as_ref()).is_some_and(|graph| graph.bus.output_failed())
    }
    /// A paused sound output cannot tell that its device is gone, and starting it then never
    /// returns. A seek makes a fresh one, or reports the loss.
    // ponytail: guessed from the time, because Windows gives no sign. A stream that ends in a
    // shorter pause, on a device that then has its old format again, can still hang. A seek at
    // every Play would close that, but takes up to a second on a large file.
    fn output_is_old(&self) -> bool {
        self.output_rested(Duration::from_secs(30))
    }
    /// Whether the smooth output has been paused for so long.
    pub(crate) fn output_rested(&self, time: Duration) -> bool {
        self.state == PlaybackState::Paused
            && self.output_used.elapsed() > time
            && (self.graph.as_ref()).is_some_and(|graph| graph.retained_pcm.is_some())
    }

    // A graph cannot play until the retained terminals are bound, and one that was never
    // built cannot either. A subsequent retry or Close owns its disposal.
    pub(crate) fn await_output_recovery(&mut self) {
        self.state = PlaybackState::NeedsOutputRecovery;
        if let Some(graph) = &self.graph {
            // The retry stops it again and reports a failure.
            let _ = graph.set_state(gst::State::Null);
        }
    }
    /// The film itself is gone, so a new output would not help.
    pub(crate) fn break_off(&mut self) {
        self.state = PlaybackState::TransitionFailed;
    }
    /// Explicit retry rebuilds output. It never silently switches to fake audio.
    pub fn recover_output(&mut self) -> Result<PlaybackEvent, SessionError> {
        if self.state != PlaybackState::NeedsOutputRecovery {
            return Err(SessionError::InvalidControl(
                "output is not awaiting recovery".into(),
            ));
        }
        self.next_transition()?;
        let budget = self.budget(None);
        budget.check()?;
        if let Some(graph) = self.graph.take() {
            crate::audio::rate_transition::cancel(Some(&graph))?;
            graph.set_state(gst::State::Null)?;
            graph.wait_for_state_controlled(gst::State::Null, &budget)?;
            drop(graph);
        }

        let discovery = discover_controlled(&self.request.path, &budget)?;
        let graph = AudioGraph::build_av_prepared_with_pcm_port(
            &self.request,
            &discovery,
            self._source_guard.as_ref(),
            &self.av,
            &self.outputs,
            self.key,
            &self.profiler,
            &self.controls,
            &budget,
            self.prepared_audio.clone(),
            self.retained_pcm_graph,
        )?;
        self.inherit_rate_transitions(&graph, &budget)?;
        // Explicit output recovery always returns a paused session.
        graph.seek_controlled(self.rate, self.position, self.key, false, &budget)?;
        budget.check()?;
        let path = self.request.path.canonicalize().map_err(native)?;
        if source_stamp(&path)? != discovery.source_stamp {
            return Err(native("Source changed during recovery"));
        }
        budget.check()?;
        self.clock_mode = graph.clock_mode();
        self.graph = Some(graph);
        self.state = PlaybackState::Paused;
        Ok(PlaybackEvent {
            session: self.id,
            kind: PlaybackEventKind::Recovered,
        })
    }
    pub fn close(&mut self) -> Result<(), SessionError> {
        self.cancel_rate_step()?;
        if let Some(graph) = self.graph.take() {
            graph.set_state(gst::State::Null)?;
        }
        self._source_guard = None;
        self.prepared_audio = None;
        self.rate_wake = None;
        self.retained_cursor = None;
        self.state = PlaybackState::Closed;
        Ok(())
    }
}
impl Drop for FeasibilitySession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn native_pipeline_playback_state(pipeline: &gst::Pipeline) -> Option<PlaybackState> {
    let (result, current, pending) = pipeline.state(gst::ClockTime::ZERO);
    if result.is_err() || pending != gst::State::VoidPending {
        return None;
    }
    match current {
        gst::State::Paused => Some(PlaybackState::Paused),
        gst::State::Playing => Some(PlaybackState::Playing),
        _ => None,
    }
}

mod prepared_activation;

// Failure-only owner formatting; never queries native state or changes the error.

pub(crate) mod retained_rate_carry;

mod discovery;
pub use discovery::*;

mod budget;
pub(crate) use budget::*;
