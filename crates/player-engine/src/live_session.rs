//! One dedicated owner for native A/V and thread-confined ASS. UI calls only
//! touch bounded POD mailboxes; dropping the handle requests asynchronous Close.
pub use crate::live_contracts::*;
mod end_picture;
use crate::profiling::{Counter, Profiler, Span};
use crate::request_timing::{Operation, Outcome, OwnerStage, Restoration};
pub use end_picture::EndpointPresentation;
pub mod timing_caption;
mod timing_pcm;
use crate::subtitle_session::font_cache::EmbeddedFontCacheSlot;
use crate::{
    contracts::*,
    local_subtitles,
    session::*,
    subtitle_layers::{LayerPreparation, PreparedLayer, SubtitleLayers, resolve_track},
    subtitle_session::*,
};
use player_subtitles::SubtitleFrame;
mod gain_ramp;
mod rate_ramp;

struct SpawnTransitions {
    transitions: LiveTransitionOptions,
}

enum ApplyDisposition {
    AwaitNeutral,
    Immediate,
    Published,
    Cancelled,
}
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::Duration,
};

struct Inbox {
    commands: VecDeque<LiveCommand>,
    in_flight: Option<RequestId>,
    close: Option<RequestId>,
    closed: bool,
    frozen_controls: Option<PlaybackControlSnapshot>,
    active_rate: Option<RequestId>,
    active_gains: Vec<RequestId>,
}
#[derive(Clone, Debug)]
struct Published {
    endpoint: Option<EndpointPresentation>,
    playback: LiveSnapshot,
    gains: Vec<AudioGainObservation>,
    rate: Option<RateObservation>,
    discrete_output: Option<String>,
    prepared_audio_route: Option<crate::prepared_audio::PreparedAudioRouteState>,
}
impl Published {
    fn rate_observation(&self) -> RateObservation {
        let mut rate = self.rate.unwrap_or(RateObservation {
            key: None,
            applied: 1.0,
            target: 1.0,
            requested_target: None,
            active_request: None,
            phase: RateTransitionPhase::Stable,
        });
        rate.key = self.timeline.as_ref().map(|timeline| timeline.key);
        if let Some(t) = &self.timeline {
            rate.applied = t.rate;
            if self.rate.is_none() {
                rate.target = t.rate;
            }
        }
        rate
    }
    fn controls(&self, unavailable: bool) -> PlaybackControlSnapshot {
        let mut rate = self.rate_observation();
        let unavailable = unavailable || self.discrete_output.is_some();
        if unavailable {
            rate.phase = RateTransitionPhase::Failed;
        }
        PlaybackControlSnapshot {
            audio: self.paired(),
            rate,
        }
    }

    fn set_discrete_output(&mut self, reason: Option<String>) {
        if self.last_error.is_none() || self.last_error == self.discrete_output {
            self.last_error = reason.clone();
        }
        self.discrete_output = reason;
    }

    fn paired(&self) -> AudioGainSnapshot {
        let gains = if self.gains.is_empty() {
            self.playback
                .audio
                .iter()
                .map(|control| AudioGainObservation {
                    applied: control.clone(),
                    target: control.clone(),
                    active_request: None,
                })
                .collect()
        } else {
            self.gains.clone()
        };
        AudioGainSnapshot {
            playback: self.playback.clone(),
            gains,
        }
    }
    fn immediate_gains(&mut self) {
        self.gains = self
            .playback
            .audio
            .iter()
            .map(|control| AudioGainObservation {
                applied: control.clone(),
                target: control.clone(),
                active_request: None,
            })
            .collect();
    }
}
impl From<LiveSnapshot> for Published {
    fn from(playback: LiveSnapshot) -> Self {
        let mut published = Self {
            playback,
            endpoint: None,
            gains: vec![],
            rate: None,
            discrete_output: None,
            prepared_audio_route: None,
        };
        published.immediate_gains();
        published
    }
}
impl std::ops::Deref for Published {
    type Target = LiveSnapshot;
    fn deref(&self) -> &Self::Target {
        &self.playback
    }
}
impl std::ops::DerefMut for Published {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.playback
    }
}

// The native owner permit survives a notification arriving immediately before park.
#[derive(Default)]
struct OwnerWake {
    ordinary: Condvar,
    parked: std::sync::OnceLock<thread::Thread>,
}
impl OwnerWake {
    fn notify_one(&self) {
        if let Some(owner) = self.parked.get() {
            owner.unpark();
        }
        self.ordinary.notify_one();
    }
}
impl std::ops::Deref for OwnerWake {
    type Target = Condvar;
    fn deref(&self) -> &Condvar {
        &self.ordinary
    }
}
impl Shared {
    fn smooth_rate(&self) -> Option<RateRampOptions> {
        self.rate_ramp
            .filter(|_| self.rate_unavailable.get().is_none())
    }
}

struct Shared {
    rate_ramp: Option<RateRampOptions>,
    rate_unavailable: std::sync::OnceLock<String>,
    gain_ramp: Option<GainRampOptions>,
    font_cache: Option<EmbeddedFontCacheSlot>,
    prepared_audio: Mutex<prepared_audio_bridge::Slot>,

    subtitle_processing: Mutex<subtitle_processing_gate::Gate>,

    profiler: Profiler,
    opening: crate::opening_diagnostics::OpeningDiagnostic,
    inbox: Mutex<Inbox>,
    wake: OwnerWake,
    snapshot: Mutex<Published>,
    cancelled: Arc<AtomicBool>,
}
pub struct LiveSession {
    shared: Arc<Shared>,
    session: SessionId,
}
impl LiveSession {
    pub fn playback_control_snapshot(&self) -> PlaybackControlSnapshot {
        self.shared
            .snapshot
            .lock()
            .unwrap()
            .controls(self.shared.rate_unavailable.get().is_some())
    }
    pub fn audio_gain_snapshot(&self) -> AudioGainSnapshot {
        self.shared.snapshot.lock().unwrap().paired()
    }
    /// Latest bounded opening observation, available while native calls are blocked.
    pub fn opening_diagnostic(&self) -> Option<String> {
        Some(self.shared.opening.describe())
    }
    pub fn snapshot(&self) -> LiveSnapshot {
        self.shared.snapshot.lock().unwrap().playback.clone()
    }
    /// Accepted IDs must be unique for this handle. Duplicate retained IDs fail.
    /// Seek and viewport intents coalesce without discarding unrelated controls.
    pub fn send(&self, command: LiveCommand) -> Result<(), SubmitError> {
        if command.session != self.session {
            return Err(SubmitError::WrongSession);
        }
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closed || self.shared.cancelled.load(Ordering::Acquire) {
            return Err(SubmitError::Closed);
        }
        if end_picture::duplicate(&self.shared, self.session, command.request)
            || inbox.active_rate == Some(command.request)
            || inbox.in_flight == Some(command.request)
            || inbox.active_gains.contains(&command.request)
            || inbox.commands.iter().any(|c| c.request == command.request)
            || self
                .shared
                .snapshot
                .lock()
                .unwrap()
                .completions
                .iter()
                .any(|c| c.request == command.request)
        {
            return Err(SubmitError::DuplicateRequest);
        }
        let replaced = inbox.commands.iter().position(|old| {
            (self.shared.smooth_rate().is_some()
                && matches!((&old.action,&command.action),(LiveAction::Rate(old),LiveAction::Rate(new)) if rate_ramp::preset(*old) && rate_ramp::preset(*new)))
                || matches!(
                (&old.action, &command.action),
                (LiveAction::Seek(_), LiveAction::Seek(_))
                    | (LiveAction::Viewport { .. }, LiveAction::Viewport { .. })
                    | (LiveAction::SelectAudio(_), LiveAction::SelectAudio(_))
                    | (LiveAction::SelectAudio(_), LiveAction::ApplyAudioPolicy(_))
                    | (LiveAction::ApplyAudioPolicy(_), LiveAction::SelectAudio(_))
                    | (LiveAction::ApplyAudioPolicy(_), LiveAction::ApplyAudioPolicy(_))
                    | (LiveAction::EnableSelection(_), LiveAction::EnableSelection(_))
            ) || matches!((&old.action, &command.action), (LiveAction::LayerSettings{id:a,..},LiveAction::LayerSettings{id:b,..}) if a==b)
        });
        if let Some(index) = replaced {
            if matches!((&inbox.commands[index].action,&command.action),
                (LiveAction::Viewport{revision:old,..},LiveAction::Viewport{revision:new,..}) if new<=old)
            {
                complete(&self.shared, command.request, CompletionResult::Superseded);
                return Ok(());
            }
            let old = inbox.commands.remove(index).unwrap();
            complete(&self.shared, old.request, CompletionResult::Superseded);
        } else if inbox.commands.len() >= COMMAND_CAPACITY {
            if let Some(timing) = self.shared.profiler.request_timing()
                && matches!(command.action, LiveAction::Seek(_))
            {
                timing.busy(Operation::seek(self.session, command.request));
            }
            return Err(SubmitError::Busy);
        }
        let admitted = self
            .shared
            .profiler
            .request_timing()
            .filter(|_| matches!(command.action, LiveAction::Seek(_)))
            .map(|t| (t, Operation::seek(self.session, command.request)));
        if matches!(command.action, LiveAction::Seek(_)) {
            end_picture::invalidate(&self.shared, self.session);
        }
        inbox.commands.push_back(command);
        if let Some((timing, operation)) = admitted {
            timing.mark(operation, OwnerStage::EngineAccepted);
        }
        self.shared.wake.notify_one();
        Ok(())
    }
    /// Out-of-band priority cancellation; never joins or invokes native code.
    /// The first close request wins and receives exactly one completion.
    pub fn close(&self, request: RequestId) {
        let _ = self.close_with_audio_gain_snapshot(request);
    }
    /// Freeze accepted pre-close gain data while closing admission. No native work.
    pub fn close_with_audio_gain_snapshot(&self, request: RequestId) -> AudioGainSnapshot {
        self.close_with_playback_control_snapshot(request).audio
    }
    pub fn close_with_playback_control_snapshot(
        &self,
        request: RequestId,
    ) -> PlaybackControlSnapshot {
        let mut inbox = self.shared.inbox.lock().unwrap();
        if let Some(frozen) = &inbox.frozen_controls {
            return frozen.clone();
        }
        let mut published = self.shared.snapshot.lock().unwrap();
        if let Some(endpoint) = &published.endpoint {
            endpoint.invalidate(self.session, None);
        }
        let frozen = published.controls(self.shared.rate_unavailable.get().is_some());
        inbox.frozen_controls = Some(frozen.clone());
        if !inbox.closed && inbox.close.is_none() {
            inbox.close = Some(request);
            self.shared.cancelled.store(true, Ordering::Release);
            prepared_audio_bridge::cancel_at_close(&self.shared);
            published.native_playback_state = None;
            published.revision += 1;
            self.shared.wake.notify_one();
        }
        frozen
    }
}
impl Drop for LiveSession {
    fn drop(&mut self) {
        self.close(RequestId(u64::MAX));
    }
}
fn complete_published(snapshot: &mut LiveSnapshot, request: RequestId, result: CompletionResult) {
    if snapshot.completions.iter().any(|c| c.request == request) {
        return;
    }
    if snapshot.completions.len() == COMPLETION_CAPACITY {
        snapshot.completions.remove(0);
    }
    snapshot.completions.push(Completion { request, result });
}
fn complete(shared: &Shared, request: RequestId, result: CompletionResult) {
    let mut snapshot = shared.snapshot.lock().unwrap();
    let observation = shared.profiler.request_timing().map(|t| {
        (
            t,
            match &result {
                CompletionResult::Applied => Outcome::Applied,
                CompletionResult::Cancelled => Outcome::Cancelled,
                CompletionResult::Superseded => Outcome::EngineSuperseded,
                CompletionResult::Rejected(_) => Outcome::Failed,
            },
        )
    });
    complete_published(&mut snapshot, request, result);
    snapshot.revision += 1;
    if let Some((timing, outcome)) = observation {
        timing.finish(Operation::seek(snapshot.session, request), outcome);
    }
}
fn update(shared: &Shared, f: impl FnOnce(&mut LiveSnapshot)) {
    let mut s = shared.snapshot.lock().unwrap();
    f(&mut s);
    s.revision += 1;
}
fn update_audio(shared: &Shared, f: impl FnOnce(&mut Published)) {
    let mut s = shared.snapshot.lock().unwrap();
    f(&mut s);
    if shared.gain_ramp.is_some() {
        let controls = s.audio.clone();
        for control in controls {
            if let Some(row) = s
                .gains
                .iter_mut()
                .find(|row| row.applied.track == control.track)
            {
                row.applied = control;
            } else {
                s.gains.push(AudioGainObservation {
                    applied: control.clone(),
                    target: control,
                    active_request: None,
                });
            }
        }
    } else {
        // Old constructors derive observations only on an explicit paired read.
        // Ordinary15ms timeline/caption publications never clone audio rows.
        s.gains.clear();
    }
    s.revision += 1;
}

enum Prep {
    Caption(CaptionPrep),
    Audio(prepared_audio_bridge::AudioPrep),
}
struct CaptionPrep {
    id: player_state::LayerId,
    generation: u64,
    cancel: CaptionCancellation,
    result: Receiver<Result<PreparedLayer, CaptionFailure>>,
    join: thread::JoinHandle<()>,
}
const UNPAIRED: &str = "smooth rate unavailable: unpaired playback uses discrete presets";
struct Owner {
    carry: Option<crate::playback_carry::carry::PlaybackCarry>,
    sound: sound_device_bridge::Follower,
    // Device recovery can lose the old graph before the new device opens.
    // Keep its weak identity until the same owner completes a retry.
    recovery_rebind: Option<crate::session::retained_rate_carry::Rebind>,
    // Selection retries use their own weak graph identity. Only the recovery
    // of an output that was never built takes this token over.
    selection_rebind: Option<crate::session::retained_rate_carry::Rebind>,
    selection_error: Option<String>,
    recovery_error: Option<String>,
    rate_error: Option<String>,
    end_picture: end_picture::Work,
    av: FeasibilitySession,
    source: CaptionSource,
    source_identity: player_state::SourceIdentity,
    layers: SubtitleLayers,
    deferred_legacy_settings: Option<crate::caption_runtime::CaptionSettings>,
    prep: Option<Prep>,
    last_preparation: prepared_audio_bridge::PreparationKind,
    force: bool,
    last_key: DeliveryKey,
    gain_ramps: gain_ramp::Ramps,
    rate_envelope: Option<rate_ramp::Envelope>,
}
fn sync_layers(owner: &Owner, shared: &Shared) {
    let layers = owner.layers.snapshots();
    let enabled = owner.layers.enabled();
    let busy = matches!(owner.prep.as_ref(), Some(Prep::Caption(_)))
        || owner.layers.has_pending_preparation();
    update(shared, |s| {
        apply_layer_snapshot(s, layers, enabled);
        s.caption_preparation_busy = busy;
        if !owner.layers.processing_enabled() {
            s.caption_status = CaptionStatus::Disabled;
        }
    });
}
fn apply_layer_snapshot(
    s: &mut LiveSnapshot,
    layers: Vec<SubtitleLayer>,
    enabled: Vec<player_state::LayerId>,
) {
    // Legacy controls address the first enabled native layer only.
    let legacy = enabled.iter().find_map(|id| {
        layers
            .iter()
            .find(|l| &l.id == id && l.native_track.is_some())
    });
    if let Some(layer) = legacy {
        s.selected_subtitle = layer.native_track.clone();
    } else if !layers.iter().any(|l| l.native_track == s.selected_subtitle) {
        s.selected_subtitle = None;
    }
    if let Some(layer) = legacy {
        s.caption_settings = layer.settings.clone();
        s.caption_status = layer.status.clone();
    } else {
        if let Some(layer) = layers
            .iter()
            .find(|l| l.native_track == s.selected_subtitle && l.native_track.is_some())
        {
            s.caption_settings = layer.settings.clone();
        }
        s.caption_status = if layers.is_empty() || s.selected_subtitle.is_none() {
            CaptionStatus::Unavailable
        } else {
            CaptionStatus::Disabled
        };
    }
    s.subtitle_layers = layers;
    s.enabled_subtitles = enabled;
}

mod prepared_audio_bridge;

mod sound_device_bridge;

mod subtitle_processing_gate;
pub use subtitle_processing_gate::{
    SubtitleProcessingOpen, SubtitleProcessingSnapshot, SubtitleProcessingSubmitError,
};

mod opening;
use opening::*;

mod worker;
use worker::*;

mod commands;
use commands::*;

mod spawn;
