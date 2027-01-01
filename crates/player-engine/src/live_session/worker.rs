//! The thread that owns the film: one turn after another.
use super::*;

pub(super) fn run(
    open: LiveOpen,
    shared: Arc<Shared>,
    restored: Option<RestoredPlayback>,
    subtitles: Option<SubtitleSelectionOpen>,
) {
    match open_owner_with_subtitle_selection(&open, &shared, restored, subtitles) {
        Ok(mut owner) => {
            clear(&open, &shared, owner.last_key);
            // Keep a single in-flight Pause at the head of the mailbox. No
            // other command can change its source while the terminal renders.
            let mut pausing: Option<(RequestId, DeliveryKey, std::time::Instant)> = None;
            let mut timer = None;
            loop {
                if shared.cancelled.load(Ordering::Acquire) {
                    break;
                }
                subtitle_processing_gate::service(&mut owner, &open, &shared);

                let held = false;

                let waiting = pausing.is_some();
                let prepared_blocks = !held
                    && !waiting
                    && prepared_audio_bridge::before_commands(&mut owner, &shared);
                let command = if held || waiting || prepared_blocks {
                    None
                } else {
                    let mut inbox = shared.inbox.lock().unwrap();
                    if rate_ramp::step_first(&owner, &inbox) {
                        None
                    } else {
                        let command = inbox.commands.pop_front();
                        inbox.in_flight = command.as_ref().map(|c| c.request);
                        command
                    }
                };
                let command = if let Some((id, key, until)) = pausing {
                    let stale = shared.cancelled.load(Ordering::Acquire)
                        || owner.av.timing_key() != key
                        || owner.av.state() != PlaybackState::Playing
                        || owner.av.check_owner().is_err();
                    if stale || std::time::Instant::now() >= until {
                        pausing = None;
                        complete(
                            &shared,
                            id,
                            if stale {
                                CompletionResult::Cancelled
                            } else {
                                CompletionResult::Rejected(
                                    "initial audio render missing before pause".into(),
                                )
                            },
                        );
                        // It plays on, and the speed change it ended was chosen all the same.
                        if !stale {
                            owner.sound.wants_play = true;
                            if let Err(error) = rate_ramp::finish_interrupted(&mut owner, &shared) {
                                update(&shared, |s| s.last_error = Some(error));
                            }
                        }
                        shared.inbox.lock().unwrap().in_flight = None;
                        None
                    } else if owner.carry.as_ref().is_some_and(|c| c.awaiting_neutral()) {
                        None
                    } else {
                        pausing = None;

                        Some(LiveCommand {
                            session: open.session,
                            request: id,
                            action: LiveAction::Pause,
                        })
                    }
                } else {
                    command
                };
                if let Some(command) = command {
                    if matches!(&command.action, LiveAction::Seek(_)) {
                        end_picture::cancel(&mut owner, &shared, CompletionResult::Superseded);
                    } else if matches!(
                        &command.action,
                        LiveAction::Play
                            | LiveAction::Pause
                            | LiveAction::Rate(_)
                            | LiveAction::RecoverOutput
                            | LiveAction::SelectAudio(_)
                            | LiveAction::ApplyAudioPolicy(_)
                    ) {
                        end_picture::service(&mut owner, &open, &shared, true);
                    }
                    let retrying = matches!(command.action, LiveAction::RecoverOutput)
                        && owner.av.state() == PlaybackState::NeedsOutputRecovery;
                    let result = if let Err(error) = owner.av.check_owner() {
                        // Caption-only commands need the same ownership boundary
                        // as native commands. Keep the prior readable timeline.
                        shared.cancelled.store(true, Ordering::Release);
                        update(&shared, |s| s.native_playback_state = None);
                        Err(error.to_string())
                    } else {
                        let result =
                            apply(&mut owner, &open, &shared, command.request, command.action);
                        if result.is_err()
                            && (shared.gain_ramp.is_some() || shared.rate_ramp.is_some())
                            && owner.av.check_owner().is_err()
                        {
                            shared.cancelled.store(true, Ordering::Release);
                        }
                        let timeline = owner.av.snapshot().ok();
                        let native = owner.av.native_bus_snapshot().ok();
                        let native_playback_state = owner.av.native_playback_state();
                        update(&shared, |s| {
                            if let Some(t) = timeline {
                                s.timeline = Some(owner.end_picture.position(t));
                            } else if !owner.end_picture.masked() {
                                s.timeline = None
                            }
                            s.native = native;
                            s.native_playback_state = native_playback_state
                                .filter(|_| !shared.cancelled.load(Ordering::Acquire));
                        });
                        result
                    };
                    match result {
                        Ok(ApplyDisposition::Immediate) => {
                            complete(&shared, command.request, CompletionResult::Applied)
                        }
                        Ok(ApplyDisposition::Published) => {}
                        Ok(ApplyDisposition::AwaitNeutral) => {
                            pausing = Some((
                                command.request,
                                owner.av.timing_key(),
                                std::time::Instant::now() + Duration::from_millis(180),
                            ));
                        }
                        Ok(ApplyDisposition::Cancelled) => {
                            complete(&shared, command.request, CompletionResult::Cancelled)
                        }
                        Err(error) => {
                            complete(
                                &shared,
                                command.request,
                                if (shared.gain_ramp.is_some() || shared.rate_ramp.is_some())
                                    && shared.cancelled.load(Ordering::Acquire)
                                {
                                    CompletionResult::Cancelled
                                } else {
                                    CompletionResult::Rejected(error.clone())
                                },
                            );
                            if retrying {
                                owner.recovery_error = Some(error.clone());
                            }
                            if owner.av.state() != PlaybackState::NeedsOutputRecovery
                                || error != SessionError::DeviceRecoveryRequired.to_string()
                            {
                                update(&shared, |s| s.last_error = Some(error));
                            }
                        }
                    }
                    let finished = pausing.is_none();
                    if finished {
                        shared.inbox.lock().unwrap().in_flight = None;
                    }
                }
                if shared.cancelled.load(Ordering::Acquire) {
                    break;
                }
                let notice = owner.carry.as_ref().and_then(|c| c.watch_ready(&owner.av));
                end_picture::service(&mut owner, &open, &shared, false);
                tick(&mut owner, &open, &shared);
                // Playing needs waits that end on time. At any other time they would only cost power.
                let playing = owner.av.state() == PlaybackState::Playing
                    && !owner.av.is_idle_timeline()
                    && !shared.snapshot.lock().unwrap().ended;
                if playing != timer.is_some() {
                    timer = playing.then(player_timer::FineTimer::start).flatten();
                }

                let ready = rate_ramp::readiness_changed(&owner);
                // A matching render can be consumed in tick after its wake was already
                // observed. Do not park for another buffer or the expiry timer. Re-enter
                // the command loop, which still owns cancellation and deadline checks.
                let ready = ready
                    || pausing.is_some_and(|(_, key, until)| {
                        owner.av.timing_key() != key
                            || owner.av.state() != PlaybackState::Playing
                            || !owner
                                .carry
                                .as_ref()
                                .is_some_and(|carry| carry.awaiting_neutral())
                            || std::time::Instant::now() >= until
                    });
                let inbox = shared.inbox.lock().unwrap();
                let blocked = pausing.is_some();
                if (inbox.commands.is_empty() || blocked || rate_ramp::step_first(&owner, &inbox))
                    && !shared.cancelled.load(Ordering::Acquire)
                    && !ready
                {
                    if shared.smooth_rate().is_some() {
                        drop(inbox);
                        let can_wait = notice.as_ref().is_none_or(|(wake, epoch)| wake.arm(*epoch));
                        if can_wait {
                            let sleep = owner.gain_ramps.service_interval();
                            let sleep = owner
                                .carry
                                .as_ref()
                                .map_or(sleep, |c| c.reservation_wait(sleep));
                            let sleep = pausing.map_or(sleep, |(_, _, until)| {
                                sleep
                                    .min(until.saturating_duration_since(std::time::Instant::now()))
                            });
                            if sleep <= crate::playback_carry::carry::PRECISE_WAIT {
                                thread::sleep(sleep);
                            } else {
                                thread::park_timeout(sleep);
                            }
                        }
                    } else {
                        let _guard = shared
                            .wake
                            .wait_timeout(inbox, owner.gain_ramps.service_interval())
                            .unwrap();
                    }
                }
                if let Some((wake, _)) = notice {
                    wake.disarm();
                }
            }
            if let Some((id, _, _)) = pausing {
                complete(&shared, id, CompletionResult::Cancelled);
                shared.inbox.lock().unwrap().in_flight = None;
            }
            end_picture::cancel(&mut owner, &shared, CompletionResult::Cancelled);
            let _ = rate_ramp::interrupt(&mut owner, &shared, CompletionResult::Cancelled);
            gain_ramp::cancel(&mut owner, &shared);
            update(&shared, |s| s.native_playback_state = None);
            prepared_audio_bridge::close_preparation(&mut owner, &shared);
            owner.layers.invalidate();

            let closing = owner.av.close().map_err(|e| e.to_string());
            if let Err(e) = closing {
                update(&shared, |s| s.last_error = Some(e));
            }
            clear(&open, &shared, owner.last_key);
            // Owner drops AV before its retained common source guard.
        }
        Err(error) => {
            if let Some(timing) = shared.profiler.request_timing() {
                timing.finish(
                    Operation::open(open.session),
                    if shared.cancelled.load(Ordering::Acquire) {
                        Outcome::Cancelled
                    } else {
                        Outcome::Failed
                    },
                );
            }
            shared.opening.finish();
            let diagnostic = shared.opening.describe();
            let stopped = Stopped::of(&open.path);
            update(&shared, |s| {
                s.phase = LivePhase::Failed;
                s.native_playback_state = None;
                s.last_error = Some(format!("{error}; opening diagnostic: {diagnostic}"));
                s.stopped = Some(stopped);
            });
        }
    }
    prepared_audio_bridge::after_owner_drop(&shared);
    subtitle_processing_gate::after_owner_drop(&shared);
    let mut inbox = shared.inbox.lock().unwrap();
    // An opening failure remains visible until explicit Close or handle Drop.
    while !shared.cancelled.load(Ordering::Acquire) {
        for command in inbox.commands.drain(..) {
            complete(
                &shared,
                command.request,
                CompletionResult::Rejected("session failed to open".into()),
            );
        }
        inbox = shared.wake.wait(inbox).unwrap();
    }
    for command in inbox.commands.drain(..) {
        complete(&shared, command.request, CompletionResult::Cancelled);
    }

    if let Some(request) = inbox.close.take() {
        complete(&shared, request, CompletionResult::Applied);
    }
    inbox.closed = true;
    update(&shared, |s| {
        s.phase = LivePhase::Closed;
        s.native_playback_state = None;
        s.caption_preparation_busy = false;
        s.caption_status = CaptionStatus::Disabled;
        if let Some(t) = &mut s.timeline {
            t.state = PlaybackState::Closed;
        }
    });
}

pub(super) fn drain_captured_audio(
    owner: &mut Owner,
    open: &LiveOpen,
    shared: &Arc<Shared>,
    key: DeliveryKey,
) {
    if open.outputs.audio_mode != AudioOutputMode::NativeDevice {
        // Drain a finite batch so capture output never starves commands.
        for _ in 0..8 {
            let sample = if let Some(c) = owner.carry.as_mut() {
                c.capture(&mut owner.av, key)
            } else {
                owner.av.capture(Duration::ZERO)
            };
            match sample {
                Ok(Some(audio)) => {
                    if let Some(timing) = shared.profiler.request_timing() {
                        timing_pcm::observe(timing, key, &audio);
                    }

                    let deliver = true;
                    if deliver && let Some(callback) = &open.callbacks.capture_audio {
                        callback(audio);
                    }
                }
                _ => break,
            }
        }
    }
}

pub(super) fn tick(owner: &mut Owner, open: &LiveOpen, shared: &Arc<Shared>) {
    tick_with_checkpoint(owner, open, shared, || {});
}

pub(super) fn tick_with_checkpoint(
    owner: &mut Owner,
    open: &LiveOpen,
    shared: &Arc<Shared>,
    after_event: impl FnOnce(),
) {
    let mut ended = false;
    let broke_off = |owner: &Owner| owner.av.state() == PlaybackState::TransitionFailed;
    let stopped_before = shared.snapshot.lock().unwrap().stopped.is_some();
    match owner.av.poll_event(Duration::ZERO) {
        Ok(Some(event)) => match event.kind {
            PlaybackEventKind::Ended => ended = true,
            PlaybackEventKind::DeviceLost(error) => {
                sound_device_bridge::lost(owner, shared, error);
            }
            PlaybackEventKind::Recovered => {}
        },
        Err(SessionError::Obsolete) => {
            shared.cancelled.store(true, Ordering::Release);
            update(shared, |s| s.native_playback_state = None);
            return;
        }
        // Idle polls must not overwrite the actionable sink or retry error.
        Err(SessionError::DeviceRecoveryRequired) => {}
        Err(SessionError::TransitionFailed) if owner.selection_rebind.is_some() => {}
        // The first error says why the film broke off. Those after it only repeat that it did.
        Err(_) if stopped_before && broke_off(owner) => {}
        Err(e) => {
            let stopped = broke_off(owner).then(|| Stopped::of(&open.path));
            update(shared, |s| {
                s.last_error = Some(e.to_string());
                s.stopped = stopped;
            });
        }
        Ok(None) => {}
    }
    if stopped_before && !broke_off(owner) {
        update(shared, |s| s.stopped = None);
    }
    after_event();
    sound_device_bridge::service(owner, open, shared, ended && !owner.end_picture.masked());
    if shared.cancelled.load(Ordering::Acquire) {
        update(shared, |s| s.native_playback_state = None);
        return;
    }
    let flowing_rate_key = rate_ramp::service(owner, shared, ended && !owner.end_picture.masked());
    if owner.carry.as_ref().is_some_and(|c| c.pending_terminal()) {
        // Do not expose a half-presented A/V generation in snapshots/captions.
        gain_ramp::service(owner, shared);
        let key = owner.last_key;
        drain_captured_audio(owner, open, shared, key);
        return;
    }
    gain_ramp::service(owner, shared);
    if shared.cancelled.load(Ordering::Acquire) {
        return;
    }
    let Ok(timeline) = owner.av.snapshot().map(|t| owner.end_picture.position(t)) else {
        update(shared, |s| s.native_playback_state = None);
        return;
    };
    if timeline.key != owner.last_key {
        let previous = owner.last_key;
        owner.av.note_ready_route();
        owner.last_key = timeline.key;
        owner.force = true;
        // Republish the running cue on a flowing rate change. A skipped epoch
        // may contain a seek or graph replacement and still requires replay.
        if flowing_rate_key != Some(timeline.key)
            || timeline.state != PlaybackState::Playing
            || previous.session != timeline.key.session
            || previous.transition.0.checked_add(1) != Some(timeline.key.transition.0)
        {
            owner.layers.invalidate();
        }
    }
    let native = owner.av.native_bus_snapshot().ok();
    let native_playback_state = owner.av.native_playback_state();
    update(shared, |s| {
        // Completion and its authoritative final position must become visible
        // together: a reader may persist this very first completed snapshot.
        if ended && !owner.end_picture.masked() {
            s.ended = true;
        }
        s.timeline = Some(timeline.clone());
        s.native = native;
        s.native_playback_state =
            native_playback_state.filter(|_| !shared.cancelled.load(Ordering::Acquire));
    });
    drain_captured_audio(owner, open, shared, timeline.key);
    let caption_finished = prepared_audio_bridge::service(owner, open, shared);
    deliver_tick_captions(owner, open, shared, &timeline, caption_finished);
    // Even when no frame can be delivered, don't strand a failure or a
    // cancellation in Preparing. Never hold a snapshot lock over a callback.
    if caption_finished {
        sync_layers(owner, shared);
    }
}

pub(super) fn deliver_tick_captions(
    owner: &mut Owner,
    open: &LiveOpen,
    shared: &Arc<Shared>,
    timeline: &crate::contracts::TimelineSnapshot,
    caption_finished: bool,
) {
    let (viewport, viewport_revision, render_revision) = {
        let s = shared.snapshot.lock().unwrap();
        (s.viewport, s.viewport_revision, s.render_revision)
    };
    if !matches!(
        timeline.state,
        PlaybackState::Playing | PlaybackState::Paused
    ) {
        if owner.force {
            clear(open, shared, timeline.key);
            owner.force = false;
        }
        return;
    }
    // A private terminal preroll cannot publish subtitles at the retained
    // public cursor under the new video generation. Final or superseding seeks
    // resume ordinary evaluation with the effective position and key.
    if owner.end_picture.awaiting_private_picture() {
        return;
    }
    let media_ms = timeline.position.as_millis().min(i64::MAX as u128) as i64;
    if let Some(frame) = owner.layers.render(media_ms, viewport, owner.force) {
        if !caption_finished {
            sync_layers(owner, shared);
        }
        let _span = shared.profiler.guard(Span::CaptionPublishCallback);
        (open.callbacks.publish_captions)(CaptionDelivery {
            key: timeline.key,
            viewport_revision,
            render_revision,
            frame,
        });
    }
    owner.force = false;
}
