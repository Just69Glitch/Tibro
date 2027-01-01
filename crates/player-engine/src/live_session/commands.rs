//! What a request does to the film.
use super::*;

pub(super) fn apply(
    owner: &mut Owner,
    _open: &LiveOpen,
    shared: &Shared,
    request: RequestId,
    action: LiveAction,
) -> Result<ApplyDisposition, String> {
    match action {
        LiveAction::Play => {
            owner.sound.play();
            end_picture::restore_position(owner)?;
            // A rebuilt output has forgotten that the media ended, and setting a speed that the
            // end cut short would make the old one forget it.
            if matches!(
                owner.av.state(),
                PlaybackState::Playing | PlaybackState::Paused
            ) && shared.snapshot.lock().unwrap().ended
            {
                rate_ramp::seek(owner, shared, Duration::ZERO).map_err(|e| e.to_string())?;
            }
            if owner.av.state() != PlaybackState::Playing {
                rate_ramp::interrupt(owner, shared, CompletionResult::Cancelled)?;
            }
            if sound_device_bridge::changed_while_paused(owner, _open, shared) {
                // The next try plays.
                return Ok(ApplyDisposition::Immediate);
            }
            rate_ramp::finish_interrupted(owner, shared)?;
            if let Some(carry) = owner.carry.as_mut() {
                carry.restore_paused_mix(&mut owner.av)?;
            }
            owner.av.play().map_err(|e| e.to_string())?;
            update(shared, |s| s.ended = false);
        }
        LiveAction::Pause => {
            owner.sound.wants_play = false;
            rate_ramp::interrupt(owner, shared, CompletionResult::Cancelled)?;
            if let Some(carry) = owner.carry.as_mut() {
                if owner.av.state() == PlaybackState::Playing && carry.awaiting_neutral() {
                    return Ok(ApplyDisposition::AwaitNeutral);
                }
                carry.pause(&mut owner.av)?;
            } else {
                owner.av.pause().map_err(|e| e.to_string())?;
            }
        }
        LiveAction::Seek(position) => {
            // An output that was rebuilt after the end is paused, the old one was not.
            let keep_playing = owner.carry.is_some()
                && (owner.av.state() == PlaybackState::Playing
                    || (owner.sound.wants_play && shared.snapshot.lock().unwrap().ended));
            rate_ramp::interrupt(owner, shared, CompletionResult::Cancelled)?;
            let before = shared
                .profiler
                .request_timing()
                .map(|t| (t, owner.av.timing_key()));
            if let Some(result) = end_picture::begin(owner, _open, shared, request, position) {
                return Ok(result);
            }
            let result = rate_ramp::seek(owner, shared, position);
            if result.is_ok() {
                owner.end_picture.public_seek_applied()
            }
            if let Some((timing, before)) = before
                && before != owner.av.timing_key()
            {
                let captions = owner.layers.processing_enabled()
                    && !shared.snapshot.lock().unwrap().enabled_subtitles.is_empty();
                timing.bind(
                    Operation::seek(_open.session, request),
                    owner.av.timing_key(),
                    owner.av.timing_modalities(captions),
                );
            }
            result.map_err(|e| e.to_string())?;
            rate_ramp::finish_interrupted(owner, shared)?;
            if keep_playing
                && owner.av.state() == PlaybackState::Paused
                && !shared.cancelled.load(Ordering::Acquire)
            {
                owner.av.play().map_err(|e| e.to_string())?;
            }
            update(shared, |s| s.ended = false);
        }
        LiveAction::Rate(rate) => {
            end_picture::restore_position(owner)?;
            if let Some(options) = shared.rate_ramp {
                return rate_ramp::start(owner, shared, request, rate, options);
            }
            owner.av.set_rate(rate).map_err(|e| e.to_string())?;
        }
        LiveAction::Audio(control) => {
            if shared.gain_ramp.is_some() {
                return gain_ramp::apply(owner, shared, request, control);
            }
            owner
                .av
                .set_audio(control.clone())
                .map_err(|e| e.to_string())?;
            gain_ramp::record_write(owner, shared, &control);
            update_audio(shared, |s| {
                s.audio.retain(|c| c.track != control.track);
                s.audio.push(AudioControl {
                    gain: control.gain.clamp(0.0, 1.5),
                    ..control
                });
            });
        }
        LiveAction::RecoverOutput => {
            // It has come back by itself in the meantime.
            if owner.sound.follows
                && matches!(
                    owner.av.state(),
                    PlaybackState::Playing | PlaybackState::Paused
                )
            {
                return Ok(ApplyDisposition::Immediate);
            }
            recover(owner, shared)?;
            owner.sound.wants_play = false;
        }
        selection @ (LiveAction::SelectAudio(_) | LiveAction::ApplyAudioPolicy(_)) => {
            let keep_playing = owner.carry.is_some() && owner.av.state() == PlaybackState::Playing;
            let ids = match selection {
                LiveAction::SelectAudio(InitialAudio::All) => owner
                    .source
                    .media_info()
                    .tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Audio)
                    .map(|t| t.id.clone())
                    .collect(),
                LiveAction::SelectAudio(InitialAudio::Selected(ids)) => ids,
                LiveAction::SelectAudio(InitialAudio::Policy(_)) => {
                    return Err("audio policy is only valid when opening".into());
                }
                LiveAction::ApplyAudioPolicy(policy) => {
                    owner.av.check_owner().map_err(|e| e.to_string())?;
                    if shared.cancelled.load(Ordering::Acquire) {
                        return Err(SessionError::Obsolete.to_string());
                    }
                    match owner.av.state() {
                        PlaybackState::Closed => return Err(SessionError::Closed.to_string()),
                        PlaybackState::NeedsOutputRecovery => {
                            return Err(SessionError::DeviceRecoveryRequired.to_string());
                        }
                        // TransitionFailed remains eligible for explicit selection retry.
                        _ => {}
                    }
                    if policy.identity != owner.source_identity {
                        return Err("audio policy source identity changed".into());
                    }
                    let audio = || {
                        owner
                            .source
                            .media_info()
                            .tracks
                            .iter()
                            .filter(|track| track.kind == TrackKind::Audio)
                    };
                    // Reject before allocating policy hints or touching the graph.
                    if audio()
                        .take(player_core::audio_policy::MAX_AUDIO_TRACKS + 1)
                        .count()
                        > player_core::audio_policy::MAX_AUDIO_TRACKS
                    {
                        return Err(
                            player_core::audio_policy::PolicyError::TooManyTracks.to_string()
                        );
                    }
                    let tracks: Vec<_> = audio().collect();
                    let hints: Vec<_> = tracks
                        .iter()
                        .map(|track| player_core::audio_policy::AudioTrackHint {
                            language: track.language.as_deref(),
                            title: track.title.as_deref(),
                            is_default: track.is_default,
                        })
                        .collect();
                    let decision = player_core::audio_policy::resolve_audio_selection(
                        &policy.effective_preferences,
                        None,
                        &hints,
                    )
                    .map_err(|error| error.to_string())?;
                    decision
                        .selected_indices
                        .iter()
                        .map(|&index| tracks[index].id.clone())
                        .collect()
                }
                _ => unreachable!(),
            };
            if shared.gain_ramp.is_some() || owner.rate_envelope.is_some() {
                owner
                    .av
                    .validate_audio_selection_cancellable(&ids, shared.cancelled.clone())
                    .map_err(|e| e.to_string())?;
                rate_ramp::interrupt(owner, shared, CompletionResult::Cancelled)?;
                if shared.gain_ramp.is_some() {
                    gain_ramp::settle(owner, shared)?;
                }
            }
            let before = owner.av.timing_key();
            let previous = if let Some(c) = owner.carry.as_mut() {
                owner
                    .av
                    .validate_audio_selection_cancellable(&ids, shared.cancelled.clone())
                    .map_err(|e| e.to_string())?;
                let current = owner.av.enabled_audio();
                let same = ids.len() == current.len() && ids.iter().all(|id| current.contains(id));
                if (!same || owner.av.state() == PlaybackState::TransitionFailed)
                    && owner.selection_rebind.is_none()
                {
                    owner.selection_rebind = Some(c.begin_rebuild(&mut owner.av)?);
                }
                Some(current)
            } else {
                None
            };
            let selected = owner
                .av
                .select_audio_cancellable(ids, shared.cancelled.clone())
                .map_err(|e| e.to_string());
            let selected = if let Some(token) = &owner.selection_rebind {
                let result = selected.and_then(|()| {
                    owner
                        .carry
                        .as_mut()
                        .unwrap()
                        .finish_rebuild(&owner.av, token)
                });
                if let Err(reason) = &result {
                    owner.selection_error = Some(reason.clone());
                    owner.av.reject_retained_selection(previous.unwrap());
                } else {
                    owner.selection_rebind = None;
                }
                result
            } else {
                selected
            };
            selected?;
            // The new tracks play from here on, whatever becomes of the speed.
            update_audio(shared, |s| {
                s.audio = owner.av.audio_controls().to_vec();
                s.enabled_audio = owner.av.enabled_audio();
                if let Some(resolved) = owner.selection_error.take()
                    && s.last_error.as_ref() == Some(&resolved)
                {
                    s.last_error = None;
                }
                if owner.carry.is_some() {
                    s.set_discrete_output(sound_device_bridge::direct_rate(
                        owner.carry.as_ref(),
                        &owner.av,
                    ));
                }
                // The same tracks again change nothing.
                if owner.av.timing_key() != before {
                    s.ended = false;
                }
            });
            rate_ramp::finish_interrupted(owner, shared)?;
            if keep_playing
                && owner.av.state() == PlaybackState::Paused
                && !shared.cancelled.load(Ordering::Acquire)
            {
                owner.av.play().map_err(|e| e.to_string())?;
            }
        }
        action @ (LiveAction::SelectSubtitle(_)
        | LiveAction::CaptionSettings(_)
        | LiveAction::RegisterLayer { .. }
        | LiveAction::LayerSettings { .. }
        | LiveAction::EnableSelection(_)
        | LiveAction::ResetTiming(_)
        | LiveAction::ResetStyle(_)
        | LiveAction::RemoveLayer(_)
        | LiveAction::RetryLayer(_)) => {
            if request.0 <= shared.snapshot.lock().unwrap().render_revision {
                return Err("obsolete caption configuration".into());
            }
            match action {
                LiveAction::SelectSubtitle(track) => {
                    if let Some(track) = &track {
                        let id = owner
                            .layers
                            .id_for_track(track)
                            .ok_or("subtitle not in registered guarded collection")?;
                        if let Some(settings) = owner.deferred_legacy_settings.clone() {
                            owner.layers.select(
                                if settings.enabled {
                                    vec![id.clone()]
                                } else {
                                    vec![]
                                },
                                request.0,
                            )?;
                            owner.layers.settings(&id, settings, request.0)?;
                            owner.deferred_legacy_settings = None;
                        } else {
                            owner.layers.select(vec![id], request.0)?;
                        }
                    } else {
                        owner.layers.select(vec![], request.0)?;
                    }
                    update(shared, |s| s.selected_subtitle = track);
                }
                LiveAction::CaptionSettings(settings) => {
                    let track = shared.snapshot.lock().unwrap().selected_subtitle.clone();
                    if let Some(track) = track {
                        let id = owner
                            .layers
                            .id_for_track(&track)
                            .ok_or("no legacy subtitle target")?;
                        owner.layers.settings(&id, settings, request.0)?;
                        owner.deferred_legacy_settings = None;
                    } else {
                        crate::subtitle_layers::validate_settings(&settings)?;
                        // Legacy callers can configure defaults before any subtitle
                        // selection; this never changes a registered keyed layer.
                        owner.deferred_legacy_settings = Some(settings.clone());
                        update(shared, |s| s.caption_settings = settings);
                    }
                }
                LiveAction::RegisterLayer { id, source } => {
                    owner
                        .layers
                        .register(id, source, &owner.source, request.0)?
                }
                LiveAction::LayerSettings { id, settings } => {
                    owner.layers.settings(&id, settings, request.0)?
                }
                LiveAction::EnableSelection(ids) => owner.layers.select(ids, request.0)?,
                LiveAction::ResetTiming(id) => owner.layers.reset(&id, true, request.0)?,
                LiveAction::ResetStyle(id) => owner.layers.reset(&id, false, request.0)?,
                // A file next to the film would be found again. Switched off, it stays off.
                LiveAction::RemoveLayer(id) if crate::local_subtitles::is_found(&id) => {
                    let mut on = owner.layers.enabled();
                    on.retain(|other| *other != id);
                    owner.layers.select(on, request.0)?;
                }
                LiveAction::RemoveLayer(id) => owner.layers.remove(&id)?,
                LiveAction::RetryLayer(id) => owner.layers.retry(&id, request.0)?,
                _ => unreachable!(),
            }
            if let Some(Prep::Caption(prep)) = &owner.prep
                && !owner.layers.current(&prep.id, prep.generation)
            {
                prep.cancel.cancel();
            }
            update(shared, |s| s.render_revision = request.0);
            sync_layers(owner, shared);
            owner.force = true;
        }
        LiveAction::Viewport { revision, viewport } => {
            if revision <= shared.snapshot.lock().unwrap().viewport_revision {
                return Err("obsolete caption viewport".into());
            }
            if viewport.width == 0
                || viewport.height == 0
                || viewport.width > 8192
                || viewport.height > 8192
            {
                return Err("invalid caption viewport".into());
            }
            update(shared, |s| {
                s.viewport = viewport;
                s.viewport_revision = revision;
            });
            owner.force = true;
        }
    }
    Ok(ApplyDisposition::Immediate)
}

/// Makes a new output for one that was lost, and leaves it paused at the same place.
pub(super) fn recover(owner: &mut Owner, shared: &Shared) -> Result<(), String> {
    rate_ramp::interrupt(owner, shared, CompletionResult::Cancelled)?;
    if owner.recovery_rebind.is_none()
        && let Some(token) = owner.selection_rebind.take()
    {
        // The graph of the last selection was never built. This one takes its place.
        owner.recovery_rebind = Some(token);
        owner.av.await_output_recovery();
    }
    if owner.av.state() == PlaybackState::NeedsOutputRecovery
        && owner.recovery_rebind.is_none()
        && let Some(carry) = owner.carry.as_mut()
    {
        owner.recovery_rebind = Some(carry.begin_rebuild(&mut owner.av)?);
    }
    owner.av.recover_output().map_err(|e| e.to_string())?;
    if let Some(token) = &owner.recovery_rebind {
        if let Err(error) = owner
            .carry
            .as_mut()
            .unwrap()
            .finish_rebuild(&owner.av, token)
        {
            owner.av.await_output_recovery();
            return Err(error);
        }
        owner.recovery_rebind = None;
    }

    let restored = end_picture::restore_position(owner)
        .and_then(|()| match shared.smooth_rate() {
            Some(_) => rate_ramp::restore(owner, shared),
            None => Ok(()),
        })
        .and_then(|()| match shared.gain_ramp {
            Some(_) => gain_ramp::restore_targets(owner, shared),
            None => Ok(()),
        });
    if restored.is_err() && owner.carry.is_some() {
        // Only from there can it be tried again.
        owner.av.await_output_recovery();
    }
    restored?;
    let resolved = owner.recovery_error.take();
    let selection = owner.selection_error.take();
    update(shared, |s| {
        if s.last_error.is_some() && (s.last_error == resolved || s.last_error == selection) {
            s.last_error = None;
        }
    });
    if owner.carry.is_some() {
        sound_device_bridge::publish_route(owner, shared);
    }
    Ok(())
}

pub(super) fn clear(open: &LiveOpen, shared: &Shared, key: DeliveryKey) {
    // Includes final teardown: an obsolete owner cannot publish a clear into
    // the replacement's output lifetime. The presenter remains authoritative.
    if !(open.callbacks.compare_and_advance)(key, key) {
        return;
    }
    let s = shared.snapshot.lock().unwrap();
    let delivery = CaptionDelivery {
        key,
        viewport_revision: s.viewport_revision,
        render_revision: s.render_revision,
        frame: SubtitleFrame {
            width: s.viewport.width,
            height: s.viewport.height,
            images: vec![],
            changed: true,
        },
    };
    drop(s);
    let _span = shared.profiler.guard(Span::CaptionPublishCallback);
    if shared.profiler.request_timing().is_some() {
        timing_caption::generated(key, || (open.callbacks.publish_captions)(delivery));
    } else {
        (open.callbacks.publish_captions)(delivery);
    }
    shared.profiler.add(Counter::CaptionPublishedClears, 1);
}
