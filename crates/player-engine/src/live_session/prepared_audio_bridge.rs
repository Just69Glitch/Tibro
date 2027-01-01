//! One bounded proof/result slot and the existing shared caption/audio worker.
use super::*;
use crate::prepared_audio::*;
use std::time::Instant;
const PREPARED_PENDING_LIMIT: usize = 30;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PreparationKind {
    Caption,
    Audio,
}
#[derive(Clone, Copy)]
enum Stop {
    Cancelled,
    Stale,
    TimedOut,
}
impl Stop {
    fn outcome(self) -> PreparedAudioOutcome {
        match self {
            Self::Cancelled => PreparedAudioOutcome::Cancelled,
            Self::Stale => PreparedAudioOutcome::Stale,
            Self::TimedOut => PreparedAudioOutcome::TimedOut,
        }
    }
}
#[derive(Clone)]
struct Flight {
    binding: PreparedAudioBinding,
    source: player_state::SourceIdentity,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    stop: Option<Stop>,
}
enum State {
    Empty,
    Pending(Flight, PreparedAudioPair),
    Verifying(Flight),
    Verified(Flight, VerifiedPreparedAudioPair, Option<Vec<RequestId>>),
    Activating(Flight),
    Cleaning(Flight, PreparedAudioPhase),
    Final(PreparedAudioResult),
}
pub(super) struct Slot {
    state: State,
}
impl Default for Slot {
    fn default() -> Self {
        Self {
            state: State::Empty,
        }
    }
}
impl State {
    fn flight(&self) -> Option<&Flight> {
        match self {
            Self::Pending(f, _)
            | Self::Verifying(f)
            | Self::Verified(f, _, _)
            | Self::Activating(f)
            | Self::Cleaning(f, _) => Some(f),
            _ => None,
        }
    }
    fn flight_mut(&mut self) -> Option<&mut Flight> {
        match self {
            Self::Pending(f, _)
            | Self::Verifying(f)
            | Self::Verified(f, _, _)
            | Self::Activating(f)
            | Self::Cleaning(f, _) => Some(f),
            _ => None,
        }
    }
    fn status(&self) -> Option<PreparedAudioStatus> {
        if let Self::Final(r) = self {
            return Some(PreparedAudioStatus {
                binding: r.binding,
                source: r.source.clone(),
                phase: PreparedAudioPhase::Final,
                cancel_requested: matches!(r.outcome, PreparedAudioOutcome::Cancelled),
            });
        }
        let f = self.flight()?;
        let phase = match self {
            Self::Pending(..) => PreparedAudioPhase::Pending,
            Self::Verifying(..) => PreparedAudioPhase::Verifying,
            Self::Verified(..) => PreparedAudioPhase::VerifiedAwaitClaim,
            Self::Activating(..) => PreparedAudioPhase::Activating,
            Self::Cleaning(_, phase) => *phase,
            _ => unreachable!(),
        };
        Some(PreparedAudioStatus {
            binding: f.binding,
            source: f.source.clone(),
            phase,
            cancel_requested: f.cancel.load(Ordering::Acquire),
        })
    }
}
fn pending_ids(inbox: &Inbox) -> Result<Vec<RequestId>, ()> {
    let mut ids = Vec::with_capacity(PREPARED_PENDING_LIMIT);
    for id in inbox
        .commands
        .iter()
        .map(|c| c.request)
        .chain(inbox.in_flight)
        .chain(inbox.active_rate)
        .chain(inbox.active_gains.iter().copied())
    {
        if !ids.contains(&id) {
            if ids.len() == PREPARED_PENDING_LIMIT {
                return Err(());
            }
            ids.push(id);
        }
    }
    Ok(ids)
}
fn is_pending(inbox: &Inbox, id: &RequestId) -> bool {
    inbox.in_flight.as_ref() == Some(id)
        || inbox.active_rate.as_ref() == Some(id)
        || inbox.active_gains.contains(id)
        || inbox.commands.iter().any(|c| &c.request == id)
}
impl LiveSession {
    #[expect(
        clippy::result_large_err,
        reason = "Refusal returns both exact owned leases without allocation or changing the public pair shape"
    )]
    pub fn verify_prepared_audio(
        &self,
        binding: PreparedAudioBinding,
        pair: PreparedAudioPair,
        cancelled: Arc<AtomicBool>,
    ) -> Result<(), PreparedAudioAdmissionError> {
        let reject = |kind, pair| Err(PreparedAudioAdmissionError { kind, pair });
        if binding.key.session != self.session {
            return reject(PreparedAudioSubmitError::WrongSession, pair);
        }
        let inbox = self.shared.inbox.lock().unwrap();
        if inbox.closed || inbox.close.is_some() || self.shared.cancelled.load(Ordering::Acquire) {
            return reject(PreparedAudioSubmitError::Closed, pair);
        }
        let published = self.shared.snapshot.lock().unwrap();
        if published.phase != LivePhase::Ready {
            return reject(PreparedAudioSubmitError::NotReady, pair);
        }
        if published
            .timeline
            .as_ref()
            .is_none_or(|t| t.key != binding.key)
        {
            return reject(PreparedAudioSubmitError::Stale, pair);
        }
        if published.source_identity.as_ref() != Some(&pair.source) {
            return reject(PreparedAudioSubmitError::WrongSource, pair);
        }
        let mut slot = self.shared.prepared_audio.lock().unwrap();
        if !matches!(slot.state, State::Empty) {
            let duplicate = slot.state.status().is_some_and(|s| s.binding == binding);
            return reject(
                if duplicate {
                    PreparedAudioSubmitError::DuplicateRequest
                } else {
                    PreparedAudioSubmitError::Busy
                },
                pair,
            );
        }
        if is_pending(&inbox, &binding.request) {
            return reject(PreparedAudioSubmitError::DuplicateRequest, pair);
        }
        if pending_ids(&inbox).is_err() {
            return reject(PreparedAudioSubmitError::Busy, pair);
        }
        slot.state = State::Pending(
            Flight {
                binding,
                source: pair.source.clone(),
                cancel: cancelled,
                deadline: Instant::now() + Duration::from_secs(10),
                stop: None,
            },
            pair,
        );
        self.shared.wake.notify_one();
        Ok(())
    }
    pub fn prepared_audio_route(&self) -> Option<PreparedAudioRouteState> {
        self.shared
            .snapshot
            .lock()
            .unwrap()
            .prepared_audio_route
            .clone()
    }
    pub fn prepared_audio_snapshot(&self) -> PreparedAudioSnapshot {
        let slot = self.shared.prepared_audio.lock().unwrap().state.status();
        PreparedAudioSnapshot {
            slot,
            route: self.prepared_audio_route(),
        }
    }
    pub fn claim_prepared_audio(
        &self,
        binding: PreparedAudioBinding,
    ) -> Result<(), PreparedAudioClaimError> {
        let inbox = self.shared.inbox.lock().unwrap();
        if inbox.closed || inbox.close.is_some() || self.shared.cancelled.load(Ordering::Acquire) {
            return Err(PreparedAudioClaimError::Closed);
        }
        let published = self.shared.snapshot.lock().unwrap();
        let mut slot = self.shared.prepared_audio.lock().unwrap();
        let Some(status) = slot.state.status() else {
            return Err(PreparedAudioClaimError::WrongRequest);
        };
        if status.binding != binding {
            return Err(PreparedAudioClaimError::WrongRequest);
        }
        if published
            .timeline
            .as_ref()
            .is_none_or(|t| t.key != binding.key)
        {
            return Err(PreparedAudioClaimError::Stale);
        }
        let State::Verified(f, _, claim) = &mut slot.state else {
            return Err(PreparedAudioClaimError::NotVerified);
        };
        if f.cancel.load(Ordering::Acquire) || Instant::now() >= f.deadline {
            return Err(PreparedAudioClaimError::Stale);
        }
        if claim.is_some() {
            return Ok(());
        }
        *claim = Some(pending_ids(&inbox).map_err(|_| PreparedAudioClaimError::Busy)?);
        self.shared.wake.notify_one();
        Ok(())
    }
    pub fn cancel_prepared_audio(&self, binding: PreparedAudioBinding) -> bool {
        let mut slot = self.shared.prepared_audio.lock().unwrap();
        let Some(f) = slot.state.flight_mut() else {
            return false;
        };
        if f.binding != binding {
            return false;
        }
        f.stop = Some(Stop::Cancelled);
        f.cancel.store(true, Ordering::Release);
        self.shared.wake.notify_one();
        true
    }
    pub fn take_prepared_audio_result(
        &self,
        binding: PreparedAudioBinding,
    ) -> Option<PreparedAudioResult> {
        let mut slot = self.shared.prepared_audio.lock().unwrap();
        if !matches!(&slot.state,State::Final(r) if r.binding==binding) {
            return None;
        }
        let State::Final(result) = std::mem::replace(&mut slot.state, State::Empty) else {
            unreachable!()
        };
        Some(result)
    }
}
pub(super) struct AudioPrep {
    flight: Flight,
    result: Receiver<Result<VerifiedPreparedAudioPair, PreparedAudioVerificationError>>,
    join: thread::JoinHandle<()>,
}
fn healthy(owner: &Owner) -> bool {
    matches!(
        owner.av.state(),
        PlaybackState::Paused | PlaybackState::Playing
    )
}
fn rejected(error: SessionError, owner: &Owner) -> PreparedAudioOutcome {
    let class = match error {
        SessionError::InvalidControl(_) | SessionError::TrackMismatch(_) => {
            PreparedAudioFailureClass::InvalidInput
        }
        SessionError::Unsupported(_) => PreparedAudioFailureClass::Unsupported,
        SessionError::MetadataOverflow(_) => PreparedAudioFailureClass::ResourceLimit,
        _ => PreparedAudioFailureClass::Native,
    };
    let mut message = error.to_string();
    while message.len() > 1024 {
        let _ = message.pop();
    }
    PreparedAudioOutcome::Rejected {
        class,
        message,
        internal_playback_healthy: healthy(owner),
    }
}
fn finish(
    shared: &Shared,
    flight: Flight,
    outcome: PreparedAudioOutcome,
    timeline: Option<TimelineSnapshot>,
) {
    let mut slot = shared.prepared_audio.lock().unwrap();
    if let Some(current) = slot.state.flight().filter(|f| f.binding == flight.binding) {
        // An accepted pre-activation stop wins over a worker's stale result copy.
        // A successful native activation already crossed its commit boundary.
        let outcome = if matches!(outcome, PreparedAudioOutcome::Activated) {
            outcome
        } else {
            current
                .stop
                .or_else(|| {
                    current
                        .cancel
                        .load(Ordering::Acquire)
                        .then_some(Stop::Cancelled)
                })
                .map(Stop::outcome)
                .unwrap_or(outcome)
        };
        slot.state = State::Final(PreparedAudioResult {
            binding: flight.binding,
            source: flight.source,
            timeline,
            outcome,
        });
    }
}
pub(super) fn cancel_at_close(shared: &Shared) {
    let mut slot = shared.prepared_audio.lock().unwrap();
    if let Some(f) = slot.state.flight_mut() {
        f.stop = Some(Stop::Cancelled);
        f.cancel.store(true, Ordering::Release);
    }
}
pub(super) fn publish_route(owner: &Owner, shared: &Shared) {
    let route = owner.av.prepared_route_state();
    shared.snapshot.lock().unwrap().prepared_audio_route = route;
}
fn observe_stop(owner: &Owner, shared: &Shared) {
    let key = owner.av.snapshot().ok().map(|s| s.key);
    let mut slot = shared.prepared_audio.lock().unwrap();
    if let Some(f) = slot.state.flight_mut() {
        if shared.cancelled.load(Ordering::Acquire) {
            f.stop = Some(Stop::Cancelled);
        } else if f.stop.is_none() {
            f.stop = if key != Some(f.binding.key) || owner.source_identity != f.source {
                Some(Stop::Stale)
            } else if f.cancel.load(Ordering::Acquire) {
                Some(Stop::Cancelled)
            } else if Instant::now() >= f.deadline {
                Some(Stop::TimedOut)
            } else {
                None
            };
        }
        if f.stop.is_some() {
            f.cancel.store(true, Ordering::Release);
        }
    }
}
fn clean_ready(owner: &Owner, shared: &Shared) {
    let taken = {
        let mut slot = shared.prepared_audio.lock().unwrap();
        let Some(stop) = slot.state.flight().and_then(|f| f.stop) else {
            return;
        };
        match std::mem::replace(&mut slot.state, State::Empty) {
            State::Pending(f, pair) => {
                slot.state = State::Cleaning(f.clone(), PreparedAudioPhase::Pending);
                Some((f, Some(pair), None, stop))
            }
            State::Verified(f, proof, _) => {
                slot.state = State::Cleaning(f.clone(), PreparedAudioPhase::VerifiedAwaitClaim);
                Some((f, None, Some(proof), stop))
            }
            other => {
                slot.state = other;
                None
            }
        }
    };
    if let Some((f, pair, proof, stop)) = taken {
        drop(pair);
        drop(proof);
        finish(shared, f, stop.outcome(), owner.av.snapshot().ok());
    }
}
pub(super) fn before_commands(owner: &mut Owner, shared: &Arc<Shared>) -> bool {
    observe_stop(owner, shared);
    clean_ready(owner, shared);
    let action = {
        let inbox = shared.inbox.lock().unwrap();
        let mut slot = shared.prepared_audio.lock().unwrap();
        if let State::Verified(f, _, Some(before)) = &mut slot.state {
            if f.stop.is_some() {
                return false;
            }
            // The owner's active rate envelope can span ordinary commands. A verified
            // activation supersedes that native work; never wait here for its deadline.
            // The exact ID remains reserved until interrupt publishes its terminal result.
            before.retain(|id| is_pending(&inbox, id) && Some(*id) != inbox.active_rate);
            if !before.is_empty() {
                return inbox
                    .commands
                    .front()
                    .is_none_or(|c| !before.contains(&c.request));
            }
        } else {
            return false;
        }
        let State::Verified(f, proof, _) = std::mem::replace(&mut slot.state, State::Empty) else {
            unreachable!()
        };
        slot.state = State::Activating(f.clone());
        (f, proof)
    };
    let (f, proof) = action;
    let result = rate_ramp::interrupt(owner, shared, CompletionResult::Cancelled)
        .map_err(SessionError::Native)
        .and_then(|()| {
            if let Some(carry) = owner.carry.as_mut() {
                let mut token = None;
                let result = owner
                    .av
                    .activate_verified_with_replacement(proof, |av, previous| {
                        token = Some(
                            carry
                                .begin_accepted_rebuild(av, previous)
                                .map_err(SessionError::Native)?,
                        );
                        Ok(())
                    });
                // A failed prepared graph may still have returned to a genuine
                // source-backed fallback. Reattach that route before reporting.
                let Some(token) = token else { return result };
                let attached = if matches!(
                    owner.av.state(),
                    PlaybackState::Playing | PlaybackState::Paused
                ) {
                    carry.finish_rebuild(&owner.av, &token)
                } else {
                    Err("no graph after the prepared audio".into())
                };
                if let Err(error) = attached {
                    // The old graph is gone. Only its token lets a later one take over.
                    owner.recovery_rebind = Some(token.for_a_later_graph());
                    owner.av.await_output_recovery();
                    super::sound_device_bridge::lost(owner, shared, error.clone());
                    return result.and(Err(SessionError::Native(error)));
                }
                super::sound_device_bridge::publish_route(owner, shared);
                return result;
            }
            owner.av.activate_verified_prepared_audio(proof)
        });
    let outcome = match result {
        Ok(()) => PreparedAudioOutcome::Activated,
        Err(SessionError::NoAudioSelected) => PreparedAudioOutcome::AvailableInactive,
        Err(SessionError::Obsolete) => {
            if shared.cancelled.load(Ordering::Acquire) || f.cancel.load(Ordering::Acquire) {
                PreparedAudioOutcome::Cancelled
            } else {
                PreparedAudioOutcome::Stale
            }
        }
        Err(SessionError::Timeout) => PreparedAudioOutcome::TimedOut,
        Err(error) => rejected(error, owner),
    };
    if matches!(
        owner.av.state(),
        PlaybackState::Playing | PlaybackState::Paused
    ) && let Err(error) = rate_ramp::finish_interrupted(owner, shared)
    {
        update(shared, |s| s.last_error = Some(error));
    }
    let timeline = owner.av.snapshot().ok();
    let native = owner.av.native_bus_snapshot().ok();
    let playback = owner.av.native_playback_state();
    publish_route(owner, shared);
    update(shared, |s| {
        s.timeline = timeline.clone();
        s.native = native;
        s.native_playback_state = playback.filter(|_| !shared.cancelled.load(Ordering::Acquire));
    });
    owner.force = true;
    finish(shared, f, outcome, timeline);
    true
}
fn poll_finished(owner: &mut Owner, shared: &Arc<Shared>) -> bool {
    let finished = owner.prep.as_ref().is_some_and(|p| match p {
        Prep::Caption(p) => p.join.is_finished(),
        Prep::Audio(p) => p.join.is_finished(),
    });
    if !finished {
        return false;
    }
    match owner.prep.take().unwrap() {
        Prep::Caption(p) => {
            let _ = p.join.join();
            let result = p.result.try_recv().unwrap_or_else(|_| {
                Err(CaptionFailure::Native(
                    "caption preparation disconnected".into(),
                ))
            });
            if subtitle_processing_gate::finish_caption(shared) {
                owner.layers.prepared_layer(&p.id, p.generation, result);
            } else {
                drop(result);
            }
            // The tick publishes the updated layer state after handing off
            // the frame. Until then the last visible frame may still be partial.
            owner.force = true;
            true
        }
        Prep::Audio(p) => {
            let _ = p.join.join();
            let result = p.result.try_recv().unwrap_or_else(|_| {
                Err(SessionError::Native("audio verification disconnected".into()).into())
            });
            let current = {
                let slot = shared.prepared_audio.lock().unwrap();
                slot.state
                    .flight()
                    .filter(|f| f.binding == p.flight.binding)
                    .cloned()
            };
            if let Some(f) = current {
                if let Some(stop) = f.stop {
                    drop(result);
                    finish(shared, f, stop.outcome(), owner.av.snapshot().ok());
                } else {
                    match result {
                        Ok(proof) => {
                            let mut slot = shared.prepared_audio.lock().unwrap();
                            if slot
                                .state
                                .flight()
                                .is_some_and(|current| current.binding == f.binding)
                            {
                                let current = slot.state.flight().unwrap().clone();
                                slot.state = State::Verified(current, proof, None);
                            }
                        }
                        Err(failure) => {
                            let corruption = failure.corruption;
                            let outcome = match failure.error {
                                SessionError::Timeout => PreparedAudioOutcome::TimedOut,
                                SessionError::Obsolete => PreparedAudioOutcome::Stale,
                                error => {
                                    let mut outcome = rejected(error, owner);
                                    if corruption.is_some()
                                        && let PreparedAudioOutcome::Rejected { class, .. } =
                                            &mut outcome
                                    {
                                        *class = PreparedAudioFailureClass::CorruptPair;
                                    }
                                    outcome
                                }
                            };
                            finish(shared, f, outcome, owner.av.snapshot().ok());
                        }
                    }
                }
            }
            false
        }
    }
}
fn start_audio(owner: &mut Owner, shared: &Arc<Shared>) {
    let input = {
        let mut slot = shared.prepared_audio.lock().unwrap();
        if !matches!(slot.state, State::Pending(..)) {
            return;
        }
        let State::Pending(f, pair) = std::mem::replace(&mut slot.state, State::Empty) else {
            unreachable!()
        };
        slot.state = State::Verifying(f.clone());
        (f, pair)
    };
    let (f, pair) = input;
    let context = match owner.av.prepared_audio_verifier(
        f.binding,
        f.source.clone(),
        f.cancel.clone(),
        f.deadline,
    ) {
        Ok(context) => context,
        Err(error) => {
            drop(pair);
            let outcome = match error {
                SessionError::Timeout => PreparedAudioOutcome::TimedOut,
                SessionError::Obsolete if f.cancel.load(Ordering::Acquire) => {
                    PreparedAudioOutcome::Cancelled
                }
                SessionError::Obsolete => PreparedAudioOutcome::Stale,
                error => rejected(error, owner),
            };
            finish(shared, f, outcome, owner.av.snapshot().ok());
            return;
        }
    };
    if owner.av.prepared_route_state().is_some_and(|r| {
        r.source == f.source
            && r.session == f.binding.key.session
            && r.key == f.binding.key
            && r.active
    }) {
        drop(context);
        drop(pair);
        finish(
            shared,
            f,
            PreparedAudioOutcome::AlreadyActive,
            owner.av.snapshot().ok(),
        );
        return;
    }
    let (send, result) = mpsc::sync_channel(1);

    match thread::Builder::new()
        .name("tibro-audio-verify".into())
        .spawn(move || {
            let _ = send.send(context.verify_detailed(pair));
        }) {
        Ok(join) => {
            owner.prep = Some(Prep::Audio(AudioPrep {
                flight: f,
                result,
                join,
            }));
            owner.last_preparation = PreparationKind::Audio;
        }
        Err(error) => finish(
            shared,
            f,
            rejected(SessionError::Native(error.to_string()), owner),
            owner.av.snapshot().ok(),
        ),
    }
}
pub(super) fn service(owner: &mut Owner, open: &LiveOpen, shared: &Arc<Shared>) -> bool {
    subtitle_processing_gate::service(owner, open, shared);
    observe_stop(owner, shared);
    let caption_finished = poll_finished(owner, shared);
    subtitle_processing_gate::service(owner, open, shared);
    clean_ready(owner, shared);
    if owner.prep.is_none() {
        let audio = matches!(
            shared.prepared_audio.lock().unwrap().state,
            State::Pending(..)
        );
        let caption = owner.layers.has_pending_preparation();
        if audio && (!caption || owner.last_preparation == PreparationKind::Caption) {
            start_audio(owner, shared);
        } else if caption {
            start_caption(owner, open, shared, caption_finished);
        }
    }
    publish_route(owner, shared);
    caption_finished
}
pub(super) fn close_preparation(owner: &mut Owner, shared: &Arc<Shared>) {
    cancel_at_close(shared);
    if let Some(prep) = owner.prep.take() {
        match prep {
            Prep::Caption(p) => {
                p.cancel.cancel();
                let _ = p.join.join();
                drop(p.result);
                subtitle_processing_gate::finish_caption(shared);
            }
            Prep::Audio(p) => {
                p.flight.cancel.store(true, Ordering::Release);
                let _ = p.join.join();
                drop(p.result);
                finish(
                    shared,
                    p.flight,
                    PreparedAudioOutcome::Cancelled,
                    owner.av.snapshot().ok(),
                );
            }
        }
    }
    clean_ready(owner, shared);
}
pub(super) fn after_owner_drop(shared: &Shared) {
    shared.snapshot.lock().unwrap().prepared_audio_route = None;
}

fn start_caption(owner: &mut Owner, open: &LiveOpen, shared: &Arc<Shared>, defer_layer_sync: bool) {
    let cancel = CaptionCancellation::default();
    if !subtitle_processing_gate::begin_caption(shared, cancel.clone()) {
        return;
    }
    if let Some((id, generation, preparation)) = owner.layers.pending_preparation() {
        {
            let source = owner.source.clone();
            let font_cache = shared
                .font_cache
                .clone()
                .map(|slot| (owner.source_identity.clone(), slot));
            let scratch = open.scratch.clone();
            let remaining = owner.layers.remaining();
            let token = cancel.clone();
            let (send, result) = mpsc::sync_channel(1);

            match thread::Builder::new()
                .name("tibro-caption-prepare".into())
                .spawn(move || {
                    let scan = (|| {
                        if token.is_cancelled() {
                            return Err(CaptionFailure::Cancelled);
                        }
                        match preparation {
                            LayerPreparation::ExternalMetadata(identity, refresh) => {
                                crate::external_subtitles::ExternalMetadata::prepare(
                                    identity, refresh, &token,
                                )
                                .map(PreparedLayer::ExternalMetadata)
                            }
                            LayerPreparation::External(identity, refresh) => {
                                crate::external_subtitles::PreparedExternal::prepare(
                                    identity,
                                    refresh,
                                    &token,
                                    remaining.0,
                                )
                                .map(PreparedLayer::External)
                            }
                            LayerPreparation::Embedded(track) => {
                                let selected = source
                                    .streams()
                                    .iter()
                                    .find(|s| s.track_id() == &track)
                                    .cloned()
                                    .ok_or(CaptionFailure::IdentityMismatch)?;
                                let scan_id = CaptionScanId(generation);
                                let mut scan = match &font_cache {
                                    Some((_, slot)) => source.prepare_for_runtime(
                                        &selected,
                                        &scratch,
                                        scan_id,
                                        (remaining.0, remaining.1 / 3, remaining.2),
                                        slot,
                                    ),
                                    None => source.prepare_bounded(
                                        &selected,
                                        &scratch,
                                        scan_id,
                                        remaining.0,
                                        remaining.1 / 3,
                                        remaining.2,
                                    ),
                                }?;

                                if let Some((identity, slot)) = &font_cache {
                                    scan.run_with_font_cache(&token, identity, slot)?;
                                } else {
                                    scan.run(&token)?;
                                }

                                Ok(PreparedLayer::Embedded(Box::new(scan)))
                            }
                        }
                    })();
                    let _ = send.send(scan);
                }) {
                Ok(join) => {
                    owner.prep = Some(Prep::Caption(CaptionPrep {
                        id,
                        generation,
                        cancel,
                        result,
                        join,
                    }));
                    owner.last_preparation = PreparationKind::Caption
                }
                Err(e) => {
                    subtitle_processing_gate::finish_caption(shared);
                    owner.layers.prepared_layer(
                        &id,
                        generation,
                        Err(CaptionFailure::Native(e.to_string())),
                    );
                    // A previous layer may be handing off its first frame this tick.
                    if !defer_layer_sync {
                        sync_layers(owner, shared);
                    }
                }
            }
        }
    } else {
        subtitle_processing_gate::finish_caption(shared);
    }
}
