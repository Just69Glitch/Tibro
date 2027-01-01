use super::*;
use std::time::Instant;

const TICK: Duration = Duration::from_millis(15);

pub(super) fn preset(value: f64) -> bool {
    [0.1, 0.25, 0.5, 0.75, 1., 1.25, 1.5, 1.75, 2.].contains(&value)
}

pub(super) struct Envelope {
    request: RequestId,
    start: f64,
    target: f64,
    began: Instant,
    next_sample: Instant,
    duration: Duration,
    step: Option<f64>,
    generation: u64,
}

pub(super) fn readiness_changed(owner: &Owner) -> bool {
    owner
        .rate_envelope
        .as_ref()
        .is_some_and(|r| r.step.is_some() && r.generation != owner.av.rate_step_ready_generation())
}

fn closing(inbox: &Inbox, shared: &Shared) -> bool {
    inbox.closed || inbox.close.is_some() || shared.cancelled.load(Ordering::Acquire)
}

/// With one track at its end, a change is made directly. In the last half second the end
/// of the file cancels it instead.
fn one_track_left(owner: &Owner) -> bool {
    owner.carry.as_ref().is_some_and(|c| c.one_track_left())
        && owner.av.snapshot().is_ok_and(|now| {
            now.duration
                .is_none_or(|end| end.saturating_sub(now.position).as_secs_f64() > 0.5 * now.rate)
        })
}

pub(super) fn start(
    owner: &mut Owner,
    shared: &Shared,
    request: RequestId,
    target: f64,
    options: RateRampOptions,
) -> Result<ApplyDisposition, String> {
    if !preset(target) {
        return Err("unsupported playback rate".into());
    }
    let before = owner.av.snapshot().map_err(|e| e.to_string())?;
    if !matches!(before.state, PlaybackState::Paused | PlaybackState::Playing) {
        return Err("playback is unavailable for a rate transition".into());
    }
    interrupt(owner, shared, CompletionResult::Superseded)?;
    let before = if owner.carry.is_some()
        && before.state == PlaybackState::Playing
        && owner.av.state() == PlaybackState::Paused
        && !shared.cancelled.load(Ordering::Acquire)
    {
        owner.av.play().map_err(|e| e.to_string())?;
        owner.av.snapshot().map_err(|e| e.to_string())?
    } else {
        before
    };
    if shared.cancelled.load(Ordering::Acquire) {
        return Ok(ApplyDisposition::Cancelled);
    }
    let configured = before.state == PlaybackState::Paused || owner.av.is_idle_timeline();
    let unavailable = shared.rate_unavailable.get().is_some();
    // After the end there is nothing left to play the change over.
    let configured = configured
        || (owner.carry.as_ref())
            .is_some_and(|c| !c.paired() || shared.snapshot.lock().unwrap().ended)
        || one_track_left(owner);
    if configured || before.rate == target || unavailable {
        let phase = if unavailable {
            RateTransitionPhase::Failed
        } else if configured {
            RateTransitionPhase::Configured
        } else {
            RateTransitionPhase::Stable
        };
        let changed = before.rate != target;
        return configure(owner, shared, request, target, changed, phase);
    }
    if let Some(carry) = owner.carry.as_mut().filter(|c| c.paired()) {
        carry.start(target, options.duration)?;
    }
    let mut inbox = shared.inbox.lock().unwrap();
    if closing(&inbox, shared) {
        return Ok(ApplyDisposition::Cancelled);
    }
    let mut p = shared.snapshot.lock().unwrap();
    let accepted = p.rate_observation().target;
    p.rate = Some(RateObservation {
        key: Some(before.key),
        applied: before.rate,
        target: accepted,
        requested_target: Some(target),
        active_request: Some(request),
        phase: RateTransitionPhase::Admitting,
    });
    p.timeline = Some(before.clone());
    inbox.active_rate = Some(request);
    let began = Instant::now();
    owner.rate_envelope = Some(Envelope {
        request,
        start: before.rate,
        target,
        began,
        next_sample: began + TICK,
        duration: options.duration,
        step: None,
        generation: 0,
    });
    p.revision += 1;
    Ok(ApplyDisposition::Published)
}

/// A speed change that works removes the text of the one that failed.
fn clear_error(failed: &mut Option<String>, p: &mut Published) {
    if let Some(error) = failed.take()
        && p.last_error == Some(error)
    {
        p.last_error = None;
        // It may have hidden why speed changes are direct here.
        p.last_error = p.discrete_output.clone();
    }
}

// Publish an ordinary preset only after the native operation and its timeline
// agree. Close can still win the publication lock while the graph reconfigures.
fn configure(
    owner: &mut Owner,
    shared: &Shared,
    request: RequestId,
    target: f64,
    change_rate: bool,
    phase: RateTransitionPhase,
) -> Result<ApplyDisposition, String> {
    if shared.cancelled.load(Ordering::Acquire) {
        return Ok(ApplyDisposition::Cancelled);
    }
    owner.av.check_owner().map_err(|e| e.to_string())?;
    if change_rate {
        owner.av.set_rate(target).map_err(|e| e.to_string())?;
    }
    let timeline = owner.av.snapshot().map_err(|e| e.to_string())?;
    if timeline.rate != target {
        return Err(
            "native discrete rate acknowledgement disagrees with the requested preset".into(),
        );
    }
    let mut inbox = shared.inbox.lock().unwrap();
    if closing(&inbox, shared) {
        return Ok(ApplyDisposition::Cancelled);
    }
    let mut p = shared.snapshot.lock().unwrap();
    p.rate = Some(RateObservation {
        key: Some(timeline.key),
        applied: timeline.rate,
        target,
        active_request: None,
        requested_target: None,
        phase,
    });
    p.timeline = Some(timeline);
    clear_error(&mut owner.rate_error, &mut p);
    if let Some(reason) = shared.rate_unavailable.get() {
        p.last_error = Some(reason.clone());
    }
    if inbox.active_rate == Some(request) {
        inbox.active_rate = None;
        owner.rate_envelope = None;
    }
    complete_published(&mut p, request, CompletionResult::Applied);
    p.revision += 1;
    Ok(ApplyDisposition::Published)
}

/// A command that ends or redirects a speed change waits for the step on its way. A step cut
/// short leaves both outputs half handed over, and only rebuilding them gets past that.
pub(super) fn step_first(owner: &Owner, inbox: &Inbox) -> bool {
    owner.carry.as_ref().is_some_and(|c| c.step_due())
        && inbox.commands.front().is_some_and(|c| {
            matches!(
                c.action,
                LiveAction::Rate(_)
                    | LiveAction::Pause
                    | LiveAction::Seek(_)
                    | LiveAction::SelectAudio(_)
                    | LiveAction::ApplyAudioPolicy(_)
            )
        })
}

/// Finish a running transition with one direct change.
fn configure_now(
    owner: &mut Owner,
    shared: &Shared,
    request: RequestId,
    target: f64,
    phase: RateTransitionPhase,
) {
    match configure(owner, shared, request, target, true, phase) {
        Ok(ApplyDisposition::Cancelled) => terminate(owner, shared, CompletionResult::Cancelled),
        Ok(_) => {}
        Err(reason) => fail(owner, shared, reason),
    }
}

/// Playback goes on after this fault, so nothing on the screen tells about it.
fn repaired(shared: &Shared, reason: &str) {
    shared.profiler.add(Counter::NativeErrors, 1);
    eprintln!("tibro: made the output again after: {reason}");
}
/// A step that failed, as on a very busy computer, ends the glide but not the choice.
fn set_directly(owner: &mut Owner, shared: &Shared, reason: String) {
    // Without a device, no speed can be set. Its recovery goes on from here.
    if owner.av.state() == PlaybackState::NeedsOutputRecovery || owner.av.output_failed() {
        if let Err(error) = interrupt(owner, shared, CompletionResult::Rejected(reason)) {
            update(shared, |p| p.last_error = Some(error));
        }
        return;
    }
    let Some(r) = &owner.rate_envelope else {
        return;
    };
    let (request, target) = (r.request, r.target);
    repaired(shared, &reason);
    let partial = (owner.carry.as_mut()).is_some_and(|c| c.interrupt(&mut owner.av));
    // After a part of a step, neither old output can go on. The new ones start paused.
    let ready = if partial {
        recover_current_output_paused(owner, shared)
            .and_then(|()| owner.av.play().map_err(|e| e.to_string()))
    } else {
        Ok(())
    };
    match ready {
        Ok(()) => configure_now(
            owner,
            shared,
            request,
            target,
            RateTransitionPhase::Configured,
        ),
        Err(error) => terminate(
            owner,
            shared,
            CompletionResult::Rejected(format!("{reason}; {error}")),
        ),
    }
}
fn terminate(owner: &mut Owner, shared: &Shared, result: CompletionResult) {
    let Some(r) = owner.rate_envelope.take() else {
        return;
    };
    let mut inbox = shared.inbox.lock().unwrap();
    let mut p = shared.snapshot.lock().unwrap();
    let closing = closing(&inbox, shared);
    let result = if closing {
        CompletionResult::Cancelled
    } else {
        result
    };
    let mut rate = p.rate_observation();
    // A pause, a jump or a track change ends the glide, not the choice. `finish_interrupted`
    // sets it, also when no step was heard yet.
    if !closing && result == CompletionResult::Cancelled {
        rate.target = r.target;
    }
    rate.requested_target = None;
    rate.active_request = None;
    rate.phase = if let CompletionResult::Rejected(reason) = &result {
        // A sink failure has its own diagnostic, recorded by the bus owner.
        // Keep the rejected completion and phase without replacing that detail.
        let preserve_error = owner.carry.is_some()
            && owner.av.state() == PlaybackState::NeedsOutputRecovery
            && p.last_error.is_some();
        if !preserve_error {
            p.last_error = Some(reason.clone());
            owner.rate_error = Some(reason.clone());
        }
        RateTransitionPhase::Failed
    } else if rate.applied == rate.target {
        RateTransitionPhase::Stable
    } else {
        // The graph still carries its last accepted step; no interpolation remains.
        RateTransitionPhase::Configured
    };
    p.rate = Some(rate);
    inbox.active_rate = None;
    complete_published(&mut p, r.request, result);
    p.revision += 1;
}

fn recover_current_output_paused(owner: &mut Owner, shared: &Shared) -> Result<(), String> {
    if shared.cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    // With a lost device there is nothing to rebuild on yet. The next poll reports it.
    if owner.av.output_failed() {
        return Err(SessionError::DeviceRecoveryRequired.to_string());
    }
    let saved = shared
        .snapshot
        .lock()
        .unwrap()
        .timeline
        .as_ref()
        .map(|t| t.position);
    let carry = owner
        .carry
        .as_mut()
        .ok_or("retained output missing during recovery")?;
    let token = carry.begin_rebuild(&mut owner.av)?;
    let tracks = owner.av.enabled_audio();
    let rebuilt = owner
        .av
        .select_audio_cancellable(tracks, shared.cancelled.clone())
        .map_err(|e| e.to_string());
    if shared.cancelled.load(Ordering::Acquire) {
        return Ok(());
    }
    if let Err(error) = rebuilt.and_then(|()| carry.finish_rebuild(&owner.av, &token)) {
        // The old graph is gone. Only its token lets a later one take over.
        owner.recovery_rebind = Some(token);
        owner.av.await_output_recovery();
        super::sound_device_bridge::lost(owner, shared, error.clone());
        return Err(error);
    }
    super::sound_device_bridge::publish_route(owner, shared);
    if let Some(position) = saved {
        owner.av.seek(position).map_err(|e| e.to_string())?;
    }
    Ok(())
}
pub(super) fn interrupt(
    owner: &mut Owner,
    shared: &Shared,
    result: CompletionResult,
) -> Result<(), String> {
    if let Some(carry) = owner.carry.as_mut().filter(|c| c.paired()) {
        let partial = carry.interrupt(&mut owner.av);
        terminate(owner, shared, result);
        if partial
            && owner.av.state() != PlaybackState::NeedsOutputRecovery
            && !shared.cancelled.load(Ordering::Acquire)
        {
            // A partial transfer cannot reuse either old sink. The existing
            // failed-transition selection route rebuilds both outputs paused.
            recover_current_output_paused(owner, shared)?;
        }
        return Ok(());
    }
    if owner.rate_envelope.is_none() {
        return Ok(());
    }
    if let Err(error) = owner.av.cancel_rate_step() {
        let reason = error.to_string();
        terminate(owner, shared, CompletionResult::Rejected(reason.clone()));
        return Err(reason);
    }
    terminate(owner, shared, result);
    Ok(())
}

fn fail(owner: &mut Owner, shared: &Shared, reason: String) {
    if let Err(error) = owner.av.cancel_rate_step() {
        terminate(
            owner,
            shared,
            CompletionResult::Rejected(format!("{reason}; {error}")),
        );
    } else {
        terminate(owner, shared, CompletionResult::Rejected(reason));
    }
}

/// The chosen speed, if a speed change was cut short by a pause, a jump, a track change, the end
/// or a failed step, and left the output in between.
fn unfinished(shared: &Shared) -> Option<f64> {
    let rate = shared.snapshot.lock().unwrap().rate_observation();
    (matches!(
        rate.phase,
        RateTransitionPhase::Configured | RateTransitionPhase::Failed
    ) && rate.applied != rate.target
        && !shared.cancelled.load(Ordering::Acquire))
    .then_some(rate.target)
}

/// No glide goes on from a speed in between, so set the chosen one, which is shown and saved.
pub(super) fn finish_interrupted(owner: &mut Owner, shared: &Shared) -> Result<(), String> {
    match unfinished(shared) {
        Some(_) => restore(owner, shared),
        None => Ok(()),
    }
}

/// Jump. A chosen speed that is still missing is set in the same go; `finish_interrupted` then
/// only reports it.
pub(super) fn seek(
    owner: &mut Owner,
    shared: &Shared,
    position: Duration,
) -> Result<(), SessionError> {
    match unfinished(shared) {
        Some(rate) => owner.av.seek_at(rate, position),
        None => owner.av.seek(position),
    }
}

/// Set the chosen speed on the current output and report it.
pub(super) fn restore(owner: &mut Owner, shared: &Shared) -> Result<(), String> {
    let target = shared.snapshot.lock().unwrap().rate_observation().target;
    let mut timeline = owner.av.snapshot().map_err(|e| e.to_string())?;
    if timeline.rate != target {
        owner.av.set_rate(target).map_err(|e| e.to_string())?;
        timeline = owner.av.snapshot().map_err(|e| e.to_string())?;
    }
    let inbox = shared.inbox.lock().unwrap();
    if closing(&inbox, shared) {
        return Err(SessionError::Obsolete.to_string());
    }
    let mut p = shared.snapshot.lock().unwrap();
    p.rate = Some(RateObservation {
        key: Some(timeline.key),
        applied: timeline.rate,
        target,
        requested_target: None,
        active_request: None,
        phase: RateTransitionPhase::Configured,
    });
    p.timeline = Some(timeline);
    clear_error(&mut owner.rate_error, &mut p);
    p.revision += 1;
    Ok(())
}

pub(super) fn service(owner: &mut Owner, shared: &Shared, ended: bool) -> Option<DeliveryKey> {
    if owner.carry.is_some() {
        if shared.cancelled.load(Ordering::Acquire) || ended {
            let _ = interrupt(owner, shared, CompletionResult::Cancelled);
            return None;
        }
        // A sink loss has already retired the native epoch. Drop any partial
        // joint without attempting a track selection on an unavailable device.
        if owner.av.state() == PlaybackState::NeedsOutputRecovery {
            let _ = interrupt(
                owner,
                shared,
                CompletionResult::Rejected(SessionError::DeviceRecoveryRequired.to_string()),
            );
            return None;
        }
        // A failed decoder takes the output along, and no step below would ever end.
        if owner.rate_envelope.is_some() && owner.av.state() == PlaybackState::TransitionFailed {
            let reason = (shared.snapshot.lock().unwrap().last_error.clone())
                .unwrap_or_else(|| SessionError::TransitionFailed.to_string());
            if let Err(error) = interrupt(owner, shared, CompletionResult::Rejected(reason)) {
                update(shared, |p| p.last_error = Some(error));
            }
            return None;
        }
        if let Some(r) = &owner.rate_envelope
            && (one_track_left(owner) || owner.carry.as_ref().is_some_and(|c| c.stuck()))
        {
            let (request, target) = (r.request, r.target);
            owner.carry.as_mut().unwrap().interrupt(&mut owner.av);
            configure_now(
                owner,
                shared,
                request,
                target,
                RateTransitionPhase::Configured,
            );
            return None;
        }
        let carry = owner.carry.as_mut().unwrap();
        match carry.poll(&mut owner.av) {
            Ok(Some((key, ratio))) => {
                return publish_flow(owner, shared, key, ratio, ratio, true);
            }
            Ok(None) if carry.paired() => return None,
            Ok(None) => {}
            Err(reason) => {
                if owner.rate_envelope.is_some() {
                    set_directly(owner, shared, reason);
                } else {
                    // A fault that always comes back at once would never end.
                    let in_a_row = (owner.carry.as_ref().and_then(|c| c.went_on))
                        .filter(|(at, _)| at.elapsed() < Duration::from_secs(2))
                        .map_or(0, |(_, times)| times);
                    let plays =
                        owner.av.state() == PlaybackState::Playing && owner.sound.wants_play;
                    let recovered = owner
                        .carry
                        .as_mut()
                        .unwrap()
                        .fence_failed_output(&mut owner.av)
                        .and_then(|()| recover_current_output_paused(owner, shared));
                    if recovered.is_ok() && plays && in_a_row < 5 && owner.av.play().is_ok() {
                        repaired(shared, &reason);
                        owner.carry.as_mut().unwrap().went_on =
                            Some((Instant::now(), in_a_row + 1));
                        return None;
                    }
                    let detail = match recovered {
                        Ok(()) => reason,
                        Err(e) => format!("{reason}; recovery: {e}"),
                    };
                    // A later recovery removes the text it finds here.
                    if let Some(error) = &mut owner.recovery_error {
                        error.clone_from(&detail);
                    }
                    let mut p = shared.snapshot.lock().unwrap();
                    p.last_error = Some(detail);
                    if let Some(r) = &mut p.rate {
                        r.phase = RateTransitionPhase::Failed;
                    }
                    p.revision += 1;
                }
                return None;
            }
        }
    }
    let r = owner.rate_envelope.as_mut()?;
    if shared.cancelled.load(Ordering::Acquire) {
        return None;
    }
    if ended {
        let _ = interrupt(owner, shared, CompletionResult::Cancelled);
        return None;
    }
    let state = owner.av.state();
    if state != PlaybackState::Playing {
        fail(
            owner,
            shared,
            format!("rate transition interrupted by {state:?}"),
        );
        return None;
    }
    // Capture generation before touching admission; even a fact published inside
    // prepare/poll creates a pending owner wake. Never wait while holding native gates.
    r.generation = owner.av.rate_step_ready_generation();
    let ratio = match r.step {
        Some(value) => value,
        None => {
            let now = Instant::now();
            if now < r.next_sample {
                return None;
            }
            let elapsed = now.duration_since(r.began);
            let ratio = if elapsed >= r.duration {
                r.target
            } else {
                r.start + (r.target - r.start) * (elapsed.as_secs_f64() / r.duration.as_secs_f64())
            };
            if let Err(error) = owner.av.prepare_rate_step(ratio) {
                // Only prepare may report a pre-mutation capability refusal.
                // Never reinterpret a refused permit or a partial native commit.
                if crate::audio::rate_transition::is_unavailable(&error) {
                    let request = r.request;
                    let target = r.target;
                    let _ = shared.rate_unavailable.set(error.to_string());
                    configure_now(owner, shared, request, target, RateTransitionPhase::Failed);
                } else {
                    fail(owner, shared, error.to_string());
                }
                return None;
            }
            r.step = Some(ratio);
            ratio
        }
    };
    let result = owner
        .av
        .poll_rate_step(shared.cancelled.load(Ordering::Acquire));
    let (key, actual_rate, flowing) = match result {
        Ok(RateStepStatus::Pending) => return None,
        Ok(RateStepStatus::Cancelled) => {
            terminate(owner, shared, CompletionResult::Cancelled);
            return None;
        }
        Ok(RateStepStatus::NotAdmitted) => {
            fail(owner, shared, "native rate step was not admitted".into());
            return None;
        }
        Err(error) => {
            fail(owner, shared, error.to_string());
            return None;
        }
        Ok(RateStepStatus::Applied {
            key,
            actual_rate,
            flowing,
        }) => (key, actual_rate, flowing),
    };
    publish_flow(owner, shared, key, actual_rate, ratio, flowing)
}

fn publish_flow(
    owner: &mut Owner,
    shared: &Shared,
    key: DeliveryKey,
    actual_rate: f64,
    ratio: f64,
    flowing: bool,
) -> Option<DeliveryKey> {
    let r = owner.rate_envelope.as_mut()?;
    let timeline = match owner.av.snapshot() {
        Ok(t) if t.key == key && t.rate == actual_rate && actual_rate == ratio && flowing => t,
        Ok(_) => {
            fail(
                owner,
                shared,
                "native rate acknowledgement disagrees with the playing timeline".into(),
            );
            return None;
        }
        Err(e) => {
            fail(owner, shared, e.to_string());
            return None;
        }
    };
    let mut inbox = shared.inbox.lock().unwrap();
    if closing(&inbox, shared) {
        return None;
    }
    let mut p = shared.snapshot.lock().unwrap();
    let finished = ratio == r.target;
    p.timeline = Some(timeline);
    p.rate = Some(RateObservation {
        key: Some(key),
        applied: actual_rate,
        target: r.target,
        requested_target: (!finished).then_some(r.target),
        active_request: (!finished).then_some(r.request),
        phase: if finished {
            RateTransitionPhase::Stable
        } else {
            RateTransitionPhase::Interpolating
        },
    });
    if finished {
        clear_error(&mut owner.rate_error, &mut p);
        complete_published(&mut p, r.request, CompletionResult::Applied);
        inbox.active_rate = None;
        owner.rate_envelope = None;
    } else {
        r.step = None;
        r.next_sample = Instant::now() + TICK;
    }
    p.revision += 1;
    Some(key)
}
