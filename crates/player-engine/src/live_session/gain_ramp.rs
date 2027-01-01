//! Gain scheduling belongs to the existing native owner. Mailbox/publication
//! gates protect acceptance and observations, never native property calls.
use super::*;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Ramps {
    active: Vec<Envelope>,
}
impl Ramps {
    pub(super) fn service_interval(&self) -> Duration {
        // Match the mixer packet interval only while a gain change is in flight.
        Duration::from_millis(if self.active.is_empty() { 15 } else { 10 })
    }
}
struct Envelope {
    request: RequestId,
    start: f64,
    started: Instant,
    deadline: Instant,
    target: AudioControl,
}
fn audible(owner: &Owner, track: &Option<TrackId>) -> bool {
    let enabled = owner.av.enabled_audio();
    !enabled.is_empty() && track.as_ref().is_none_or(|id| enabled.contains(id))
}
pub(super) fn record_write(owner: &Owner, shared: &Shared, control: &AudioControl) {
    let _ = (owner, shared, control);
}
fn write(owner: &mut Owner, shared: &Shared, control: AudioControl) -> Result<(), SessionError> {
    owner.av.set_audio(control.clone())?;
    record_write(owner, shared, &control);
    Ok(())
}
fn replace_applied(published: &mut Published, control: AudioControl) {
    if let Some(old) = published
        .audio
        .iter_mut()
        .find(|old| old.track == control.track)
    {
        *old = control.clone();
    } else {
        published.audio.push(control.clone());
    }
    if let Some(row) = published
        .gains
        .iter_mut()
        .find(|row| row.applied.track == control.track)
    {
        row.applied = control;
    } else {
        published.gains.push(AudioGainObservation {
            applied: control.clone(),
            target: control,
            active_request: None,
        });
    }
}
fn row_mut<'a>(
    published: &'a mut Published,
    track: &Option<TrackId>,
) -> &'a mut AudioGainObservation {
    published
        .gains
        .iter_mut()
        .find(|row| &row.applied.track == track)
        .expect("validated audio observation")
}
fn remove_id(inbox: &mut Inbox, request: RequestId) {
    inbox.active_gains.retain(|id| *id != request);
}
pub(super) fn apply(
    owner: &mut Owner,
    shared: &Shared,
    request: RequestId,
    control: AudioControl,
) -> Result<ApplyDisposition, String> {
    if !control.gain.is_finite() {
        return Err(SessionError::InvalidControl("gain must be finite".into()).to_string());
    }
    let target = AudioControl {
        gain: control.gain.clamp(0.0, 1.5),
        ..control
    };
    let current = owner
        .av
        .audio_controls()
        .iter()
        .find(|row| row.track == target.track)
        .cloned()
        .ok_or_else(|| {
            SessionError::TrackMismatch(target.track.clone().expect("master always retained"))
                .to_string()
        })?;
    let old_index = owner
        .gain_ramps
        .active
        .iter()
        .position(|old| old.target.track == target.track);
    let inherited_deadline = old_index.and_then(|index| {
        let old = &owner.gain_ramps.active[index];
        (old.target.gain == target.gain).then_some(old.deadline)
    });
    let immediate = current.gain == target.gain || !audible(owner, &target.track);
    let first = AudioControl {
        gain: if immediate { target.gain } else { current.gain },
        muted: target.muted,
        track: target.track.clone(),
    };
    // Validates native ownership/state/key and applies mute before accepting intent.
    // Close remains free to freeze while a native boundary is in progress.
    write(owner, shared, first.clone()).map_err(|error| {
        if matches!(error, SessionError::Obsolete) {
            shared.cancelled.store(true, Ordering::Release);
        }
        error.to_string()
    })?;

    let now = Instant::now();
    let mut inbox = shared.inbox.lock().unwrap();
    if shared.cancelled.load(Ordering::Acquire) || inbox.closed || inbox.close.is_some() {
        return Ok(ApplyDisposition::Cancelled);
    }
    let mut published = shared.snapshot.lock().unwrap();
    if let Some(index) = old_index {
        let old = owner.gain_ramps.active.remove(index);
        remove_id(&mut inbox, old.request);
        complete_published(&mut published, old.request, CompletionResult::Superseded);
    }
    replace_applied(&mut published, first);
    let row = row_mut(&mut published, &target.track);
    row.target = target.clone();
    row.active_request = (!immediate).then_some(request);
    if immediate {
        complete_published(&mut published, request, CompletionResult::Applied);
    } else {
        let deadline = inherited_deadline
            .unwrap_or_else(|| now + shared.gain_ramp.expect("opt-in gain mode").duration);
        owner.gain_ramps.active.push(Envelope {
            request,
            start: current.gain,
            started: now,
            deadline,
            target,
        });
        inbox.active_gains.push(request);
    }
    published.revision += 1;
    Ok(ApplyDisposition::Published)
}
fn terminal_index(
    owner: &mut Owner,
    shared: &Shared,
    index: usize,
    result: CompletionResult,
    error: Option<String>,
) {
    let mut inbox = shared.inbox.lock().unwrap();
    let result =
        if inbox.close.is_some() || inbox.closed || shared.cancelled.load(Ordering::Acquire) {
            CompletionResult::Cancelled
        } else {
            result
        };
    let envelope = owner.gain_ramps.active.remove(index);
    let mut published = shared.snapshot.lock().unwrap();
    remove_id(&mut inbox, envelope.request);
    row_mut(&mut published, &envelope.target.track).active_request = None;
    complete_published(&mut published, envelope.request, result);
    if let Some(error) = error {
        published.last_error = Some(error);
    }
    published.revision += 1;
}
pub(super) fn cancel(owner: &mut Owner, shared: &Shared) {
    while !owner.gain_ramps.active.is_empty() {
        terminal_index(owner, shared, 0, CompletionResult::Cancelled, None);
    }
}
fn failed(owner: &mut Owner, shared: &Shared, error: String) {
    while !owner.gain_ramps.active.is_empty() {
        terminal_index(
            owner,
            shared,
            0,
            CompletionResult::Rejected(error.clone()),
            Some(error.clone()),
        );
    }
}
pub(super) fn reject_failed_state(owner: &mut Owner, shared: &Shared) {
    let error = match owner.av.state() {
        PlaybackState::NeedsOutputRecovery => {
            Some(SessionError::DeviceRecoveryRequired.to_string())
        }
        PlaybackState::TransitionFailed => Some(SessionError::TransitionFailed.to_string()),
        PlaybackState::Closed => Some(SessionError::Closed.to_string()),
        _ => None,
    };
    if let Some(error) = error {
        let error = shared
            .snapshot
            .lock()
            .unwrap()
            .last_error
            .clone()
            .unwrap_or(error);
        failed(owner, shared, error);
    }
}
/// One update per active control per service pass. Missed passes are skipped.
pub(super) fn service(owner: &mut Owner, shared: &Shared) {
    if shared.gain_ramp.is_none() {
        return;
    }

    reject_failed_state(owner, shared);
    let now = Instant::now();
    let mut index = 0;
    while index < owner.gain_ramps.active.len() {
        if shared.cancelled.load(Ordering::Acquire) {
            return;
        }
        let envelope = &owner.gain_ramps.active[index];
        let final_step = now >= envelope.deadline;
        let ratio = if final_step {
            1.0
        } else {
            now.saturating_duration_since(envelope.started)
                .as_secs_f64()
                / envelope
                    .deadline
                    .saturating_duration_since(envelope.started)
                    .as_secs_f64()
        };
        let control = AudioControl {
            gain: if final_step {
                envelope.target.gain
            } else {
                envelope.start + (envelope.target.gain - envelope.start) * ratio
            },
            ..envelope.target.clone()
        };
        if let Err(error) = write(owner, shared, control.clone()) {
            if matches!(error, SessionError::Obsolete) {
                shared.cancelled.store(true, Ordering::Release);
                return;
            }
            let error = error.to_string();
            terminal_index(
                owner,
                shared,
                index,
                CompletionResult::Rejected(error.clone()),
                Some(error),
            );
            continue;
        }
        {
            let mut inbox = shared.inbox.lock().unwrap();
            if shared.cancelled.load(Ordering::Acquire) || inbox.close.is_some() {
                return;
            }
            let mut published = shared.snapshot.lock().unwrap();
            replace_applied(&mut published, control);
            if final_step {
                let envelope = owner.gain_ramps.active.remove(index);
                row_mut(&mut published, &envelope.target.track).active_request = None;
                remove_id(&mut inbox, envelope.request);
                complete_published(&mut published, envelope.request, CompletionResult::Applied);
            } else {
                index += 1;
            }
            published.revision += 1;
        }
    }
}
/// Explicit graph-selection boundary: true endpoints complete before rebuilding.
pub(super) fn settle(owner: &mut Owner, shared: &Shared) -> Result<(), String> {
    while let Some(envelope) = owner.gain_ramps.active.first() {
        let control = envelope.target.clone();
        if let Err(error) = write(owner, shared, control.clone()) {
            if matches!(error, SessionError::Obsolete) {
                shared.cancelled.store(true, Ordering::Release);
            }
            let error = error.to_string();
            if shared.cancelled.load(Ordering::Acquire) {
                return Err(error);
            }
            terminal_index(
                owner,
                shared,
                0,
                CompletionResult::Rejected(error.clone()),
                Some(error.clone()),
            );
            return Err(error);
        }
        let mut inbox = shared.inbox.lock().unwrap();
        if shared.cancelled.load(Ordering::Acquire) || inbox.close.is_some() {
            return Err(SessionError::Obsolete.to_string());
        }
        let mut published = shared.snapshot.lock().unwrap();
        let envelope = owner.gain_ramps.active.remove(0);
        replace_applied(&mut published, control);
        row_mut(&mut published, &envelope.target.track).active_request = None;
        remove_id(&mut inbox, envelope.request);
        complete_published(&mut published, envelope.request, CompletionResult::Applied);
        published.revision += 1;
    }
    Ok(())
}
/// Ordinary recovery first rebuilds paused; retained user endpoints are installed
/// through the existing setter and published only after each successful write.
pub(super) fn restore_targets(owner: &mut Owner, shared: &Shared) -> Result<(), String> {
    let targets: Vec<_> = shared
        .snapshot
        .lock()
        .unwrap()
        .gains
        .iter()
        .map(|row| row.target.clone())
        .collect();
    for target in targets {
        write(owner, shared, target.clone()).map_err(|error| {
            if matches!(error, SessionError::Obsolete) {
                shared.cancelled.store(true, Ordering::Release);
            }
            error.to_string()
        })?;
        let inbox = shared.inbox.lock().unwrap();
        if shared.cancelled.load(Ordering::Acquire) || inbox.close.is_some() {
            return Err(SessionError::Obsolete.to_string());
        }
        let mut published = shared.snapshot.lock().unwrap();
        replace_applied(&mut published, target);
        published.revision += 1;
    }
    Ok(())
}
