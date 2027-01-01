//! Opening a film: the graph, its tracks and subtitles, and what was saved about it.
use super::*;

pub(super) fn thumbnail_metadata(
    source: &player_state::SourceIdentity,
    info: &MediaInfo,
    video: Option<&TrackId>,
) -> Option<ThumbnailMetadata> {
    let video = video?;
    let duration_ns = info.duration?.as_nanos();
    if duration_ns == 0 || duration_ns > i64::MAX as u128 {
        return None;
    }
    let video_ordinal = info
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video)
        .position(|track| &track.id == video)?;
    if video_ordinal >= 128 {
        return None;
    }
    Some(ThumbnailMetadata {
        source: source.clone(),
        duration_ns: duration_ns as u64,
        video_ordinal: video_ordinal as u32,
    })
}

pub(super) fn open_owner_with_subtitle_selection(
    open: &LiveOpen,
    shared: &Arc<Shared>,
    restored: Option<RestoredPlayback>,
    subtitles: Option<SubtitleSelectionOpen>,
) -> Result<Owner, String> {
    if !open.master_gain.is_finite()
        || open.viewport.width == 0
        || open.viewport.height == 0
        || open.viewport.width > 8192
        || open.viewport.height > 8192
    {
        return Err("invalid initial gain or caption viewport".into());
    }
    let external = open.callbacks.compare_and_advance.clone();
    let cancelled = Arc::downgrade(shared);
    let observer: TransitionObserver = Arc::new(move |old, new| {
        cancelled
            .upgrade()
            .is_some_and(|shared| !shared.cancelled.load(Ordering::Acquire) && external(old, new))
    });
    let initial_key = DeliveryKey {
        session: open.session,
        transition: TransitionId(0),
    };
    let initial_observer = observer.clone();
    let budget = TransitionBudget::new(
        Some(shared.cancelled.clone()),
        Some(Arc::new(move || initial_observer(initial_key, initial_key))),
    )
    .with_diagnostic(shared.opening.clone(), "construction");
    let search =
        (subtitles.as_ref()).map(|wanted| local_subtitles::start(&open.path, &wanted.preferences));
    // Protect the version before either native path opens it. Guard outlives AV.
    let source = CaptionSource::open_controlled(&open.path, &budget).map_err(|e| e.to_string())?;
    if let Some(timing) = shared.profiler.request_timing() {
        timing.mark(Operation::open(open.session), OwnerStage::Discovery);
    }
    budget.guard(budget.check()).map_err(|e| e.to_string())?;
    budget.stage("source-identity");
    let source_identity = budget
        .guard(player_state::SourceIdentity::capture(source.path()))
        .map_err(|e| e.to_string())?;
    budget.guard(budget.check()).map_err(|e| e.to_string())?;
    let info = source.media_info().clone();
    // Capture only after the protected deny-write/delete lease is held.
    let mut restore_error = None;
    let restored = restored.and_then(|saved| {
        if source_identity != saved.identity {
            restore_error = Some("saved media identity changed; defaults used".into());
            return None;
        }
        let document = player_state::Document {
            media: vec![player_state::MediaRecord {
                identity: source_identity.clone(),
                defaults: player_state::PlaybackState {
                    master_gain: saved.state.master_gain,
                    master_muted: saved.state.master_muted,
                    rate: saved.state.rate,
                    position_ms: saved.state.position_ms,
                    audio: saved.state.audio.clone(),
                    subtitles: vec![],
                },
            }],
            ..player_state::Document::default()
        };
        match document.validate() {
            Ok(()) => Some(saved.state),
            Err(e) => {
                restore_error = Some(e.to_string());
                None
            }
        }
    });
    // Check collection bounds before allocating or applying any saved rows.
    // Per-layer native style/font/range validation remains isolated below.
    let restore_subtitles = restored.as_ref().is_none_or(|saved| {
        saved.subtitles.len() <= crate::subtitle_layers::MAX_LAYERS
            && saved
                .subtitles
                .iter()
                .filter(|layer| layer.enabled)
                .take(crate::subtitle_layers::MAX_ENABLED + 1)
                .count()
                <= crate::subtitle_layers::MAX_ENABLED
    });
    if !restore_subtitles {
        restore_error=Some("saved subtitle collection exceeds16registered/4enabled; default subtitle collection retained".into());
    }
    budget.stage("audio-policy");
    budget.guard(budget.check()).map_err(|e| e.to_string())?;
    let mut startup_audio_policy = None;
    let enabled_audio = if let Some(saved) = &restored {
        if let InitialAudio::Policy(policy) = &open.initial_audio {
            let override_mode = policy.media_override.as_ref().and_then(|value| {
                if value.identity == source_identity {
                    Some(value.mode)
                } else {
                    let notice = "audio override identity changed; global policy used";
                    restore_error = Some(restore_error.take().map_or_else(
                        || notice.to_owned(),
                        |previous| format!("{previous}; {notice}"),
                    ));
                    None
                }
            });
            startup_audio_policy = Some(StartupAudioPolicy {
                requested_mode: policy.preferences.mode,
                effective_mode: override_mode.unwrap_or(policy.preferences.mode),
                origin: StartupAudioOrigin::SavedState,
                profile: None,
                reason: None,
                preferences_revision: policy.preferences_revision,
            });
        }
        let mut ids = vec![];
        for control in &saved.audio {
            if let Some(id) = resolve_track(&info, &control.key) {
                if control.enabled {
                    ids.push(id);
                }
            } else {
                let notice = "saved audio key unavailable; unmatched track omitted";
                restore_error = Some(restore_error.take().map_or_else(
                    || notice.to_owned(),
                    |previous| format!("{previous}; {notice}"),
                ));
            }
        }
        ids
    } else {
        match &open.initial_audio {
            InitialAudio::All => info
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Audio)
                .map(|t| t.id.clone())
                .collect(),
            InitialAudio::Selected(ids) => ids.clone(),
            InitialAudio::Policy(policy) => {
                let override_mode = policy.media_override.as_ref().and_then(|value| {
                    if value.identity == source_identity {
                        Some(value.mode)
                    } else {
                        let notice = "audio override identity changed; global policy used";
                        restore_error = Some(restore_error.take().map_or_else(
                            || notice.to_owned(),
                            |previous| format!("{previous}; {notice}"),
                        ));
                        None
                    }
                });
                let tracks: Vec<_> = info
                    .tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Audio)
                    .collect();
                let hints: Vec<_> = tracks
                    .iter()
                    .map(|t| player_core::audio_policy::AudioTrackHint {
                        language: t.language.as_deref(),
                        title: t.title.as_deref(),
                        is_default: t.is_default,
                    })
                    .collect();
                let decision = budget
                    .guard(player_core::audio_policy::resolve_audio_selection(
                        &policy.preferences,
                        override_mode,
                        &hints,
                    ))
                    .map_err(|e| e.to_string())?;
                let ids = decision
                    .selected_indices
                    .iter()
                    .map(|&index| tracks[index].id.clone())
                    .collect();
                startup_audio_policy = Some(StartupAudioPolicy {
                    requested_mode: policy.preferences.mode,
                    effective_mode: decision.mode,
                    origin: match decision.origin {
                        player_core::audio_policy::SelectionOrigin::Global => {
                            StartupAudioOrigin::GlobalPolicy
                        }
                        player_core::audio_policy::SelectionOrigin::MediaOverride => {
                            StartupAudioOrigin::MediaOverride
                        }
                    },
                    profile: Some(decision.profile),
                    reason: Some(decision.reason),
                    preferences_revision: policy.preferences_revision,
                });
                ids
            }
        }
    };
    budget.guard(budget.check()).map_err(|e| e.to_string())?;
    let video = if open.outputs.video.is_some() {
        info.tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .map(|t| t.id.clone())
    } else {
        None
    };
    let thumbnail_metadata = thumbnail_metadata(&source_identity, &info, video.as_ref());
    // The presentation offers a video sink before probing the source. An audio-only source can play without attaching that sink.
    let mut outputs = open.outputs.clone();
    if video.is_none() && info.tracks.iter().any(|t| t.kind == TrackKind::Audio) {
        outputs.video = None;
    }
    let retained_output = if shared.rate_ramp.is_some()
        && video.is_some()
        && info.tracks.iter().any(|t| t.kind == TrackKind::Audio)
    {
        let sink = outputs
            .video
            .as_ref()
            .ok_or("missing selected video output")?;
        let output = crate::session::retained_rate_carry::RetainedOutput::for_user_sink(sink)?;
        if output.is_none() {
            let _ = shared
                .rate_unavailable
                .set("smooth rate unavailable: video output cannot be observed".into());
        }
        output
    } else {
        None
    };
    let builder = if let Some(output) = &retained_output {
        outputs.video = Some(output.input_element());
        FeasibilitySession::open_av_prepared_retained
    } else {
        FeasibilitySession::open_av_prepared
    };
    let sound = sound_device_bridge::Follower::new(open, &source, retained_output.is_some());
    let mut av = budget
        .guard(builder(
            open.session,
            OpenRequest {
                path: source.path().to_path_buf(),
                enabled_audio: enabled_audio.clone(),
            },
            AvSelection {
                video,
                subtitle: None,
            },
            outputs,
            observer,
            shared.profiler.clone(),
            (&source, &budget),
        ))
        .map_err(|e| e.to_string())?;
    if shared.smooth_rate().is_some() {
        let owner_thread = thread::current();
        let wake = owner_thread.clone();
        let retained_enabled = retained_output.is_some();
        let enabling = if retained_enabled {
            // Original-rate PCM feeds the retained terminal. Declining the
            // pitch processor here would leave no valid retained route.
            av.enable_rate_transitions(Arc::new(move || wake.unpark()))
                .map_err(|e| format!("retained ordinary pitch setup: {e}"))?;
            Ok(())
        } else {
            let notify = Arc::new(move || wake.unpark());
            av.enable_rate_transitions(notify)
        };
        match enabling {
            Ok(()) => {
                let _ = shared.wake.parked.set(owner_thread);
            }
            Err(error) if crate::audio::rate_transition::is_unavailable(&error) => {
                let _ = shared.rate_unavailable.set(error.to_string());
            }
            Err(error) => return Err(error.to_string()),
        }
        // Enabling native rate control can advance the initial delivery epoch.
        // Check the current session key and keep the original construction deadline.
        budget
            .guard(
                av.check_owner()
                    .and_then(|()| budget.remaining().map(|_| ())),
            )
            .map_err(|e| e.to_string())?;
    }
    shared.opening.stage("restore", "restore-controls", None);
    let master = AudioControl {
        track: None,
        gain: restored
            .as_ref()
            .map_or(open.master_gain, |s| s.master_gain)
            .clamp(0.0, 1.5),
        muted: restored
            .as_ref()
            .map_or(open.master_muted, |s| s.master_muted),
    };
    budget
        .guard(av.set_audio(master))
        .map_err(|e| e.to_string())?;
    let files = search.map(local_subtitles::wait).unwrap_or_default();
    let mut layers = match &subtitles {
        Some(selection) => SubtitleLayers::new_with_selection(
            &source,
            shared.profiler.clone(),
            &selection.preferences,
            &files,
        )?,
        None => SubtitleLayers::new(&source, shared.profiler.clone()),
    };
    let had_restore = restored.is_some();
    if let Some(saved) = restored {
        for control in saved.audio {
            if let Some(id) = resolve_track(&info, &control.key) {
                budget
                    .guard(av.set_audio(AudioControl {
                        track: Some(id),
                        gain: control.gain,
                        muted: control.muted,
                    }))
                    .map_err(|e| e.to_string())?;
            }
        }
        if restore_subtitles {
            // The restored collection is authoritative, including an empty collection.
            for old in layers.snapshots() {
                budget.guard(layers.remove(&old.id))?;
            }
            let mut enabled = vec![];
            let (mut gone, mut room) = (false, false);
            let full = saved.subtitles.len() >= crate::subtitle_layers::MAX_LAYERS;
            for saved_layer in saved.subtitles {
                if local_subtitles::is_gone(&saved_layer) {
                    gone |= saved_layer.enabled;
                    room |= full;
                    continue;
                }
                if let Err(error) =
                    layers.register(saved_layer.id.clone(), saved_layer.source, &source, 0)
                {
                    restore_error = Some(match restore_error.take() {
                        Some(previous) => format!("{previous}; {error}"),
                        None => error,
                    });
                    continue;
                }
                let settings = crate::caption_runtime::CaptionSettings {
                    enabled: false,
                    offset_ms: saved_layer.offset_ms,
                    style: player_subtitles::SubtitleStyle {
                        override_policy: match saved_layer.style.override_policy {
                            player_state::StyleOverridePolicy::StyleDefaults => {
                                player_subtitles::StyleOverridePolicy::StyleDefaults
                            }
                            player_state::StyleOverridePolicy::Authored => {
                                player_subtitles::StyleOverridePolicy::Authored
                            }
                        },
                        font_family: saved_layer.style.font_family,
                        font_size: saved_layer.style.font_size,
                        color: saved_layer.style.color,
                        outline: saved_layer.style.outline,
                        outline_color: saved_layer.style.outline_color,
                        background: saved_layer.style.background,
                        background_size: saved_layer.style.background_size,
                        alignment: saved_layer.style.alignment,
                        margin_vertical: saved_layer.style.margin_vertical,
                        margin_left: saved_layer.style.margin_left,
                        margin_right: saved_layer.style.margin_right,
                    },
                    font_policy: player_subtitles::FontPolicy {
                        fallback_family: saved_layer.font_policy.fallback_family,
                        system_fonts: saved_layer.font_policy.system_fonts,
                    },
                };
                budget.guard(layers.restore_settings(&saved_layer.id, settings, 0))?;
                if saved_layer.enabled {
                    enabled.push(saved_layer.id);
                }
            }
            // The user's choice stays. Only where there was nothing to choose from, or the
            // chosen file is gone, the film starts like a new one.
            let anew = enabled.is_empty() && (gone || layers.nothing_usable());
            budget.guard(layers.select(enabled, 0))?;
            if room {
                // Files had taken the rows of tracks.
                layers.fill_with_tracks(&source);
            }
            layers.offer(&files, &source);
            if let Some(selection) = subtitles.as_ref().filter(|_| anew) {
                budget.guard(layers.choose(&source, &selection.preferences, &files))?;
            }
        }
        let direct = retained_output.is_some()
            && saved.rate != 1.0
            && !av.is_idle_timeline()
            && !enabled_audio.is_empty();
        if saved.rate != 1.0 {
            shared.opening.stage("restore-rate", "begin", None);
            av.set_opening_scope("restore-rate");
            budget
                .guard(if direct {
                    av.check_owner()
                } else {
                    av.set_rate(saved.rate)
                })
                .map_err(|e| e.to_string())?;
        }
        let mut position = Duration::from_millis(saved.position_ms);
        if info.duration.is_some_and(|duration| {
            !duration.is_zero() && saved.position_ms as u128 >= duration.as_millis()
        }) {
            position = Duration::ZERO;
            let note = "saved position reached media end; restart from zero";
            restore_error = Some(
                restore_error
                    .map_or_else(|| note.to_owned(), |previous| format!("{previous}; {note}")),
            );
        }
        shared.opening.stage("restore-seek", "begin", None);
        av.set_opening_scope("restore-seek");
        budget
            .guard(if direct {
                av.restore_paused_at(saved.rate, position)
            } else {
                av.seek(position)
            })
            .map_err(|e| e.to_string())?;
    } else if !av.is_idle_timeline() {
        shared.opening.stage("initial-seek", "begin", None);
        av.set_opening_scope("initial-seek");
        budget
            .guard(av.seek(Duration::ZERO))
            .map_err(|e| e.to_string())?;
    }
    shared.opening.stage("restore", "final-snapshot", None);
    let timeline = budget.guard(av.snapshot()).map_err(|e| e.to_string())?;
    // Prepare owned caption data before publishing a saveable Ready snapshot.
    layers.set_processing_enabled(subtitle_processing_gate::initially_enabled(shared));
    let layer_snapshots = layers.snapshots();
    let enabled_subtitles = layers.enabled();
    let caption_preparation_busy = layers.has_pending_preparation();
    // Finish fallible terminal attachment before the final owner check and Ready publication.
    let carry = retained_output
        .map(|output| crate::playback_carry::carry::PlaybackCarry::attach(output, &av))
        .transpose()?;
    // Query the actual native owner before acquiring shared mailbox/snapshot locks.
    let native_playback_state = av.native_playback_state();
    // Serialize first Ready against Close; restore transitions keep their own
    // existing budgets rather than extending the initial construction deadline.
    let inbox = shared.inbox.lock().unwrap();
    shared.opening.stage("restore", "final-owner-check", None);

    budget.guard(av.check_owner()).map_err(|e| e.to_string())?;
    update_audio(shared, |s| {
        s.media_info = Some(info);
        s.source_identity = Some(source_identity.clone());
        s.thumbnail_metadata = thumbnail_metadata;
        s.caption_preparation_busy = caption_preparation_busy;
        s.native_playback_state = native_playback_state;
        s.audio = av.audio_controls().to_vec();
        s.enabled_audio = av.enabled_audio();
        s.startup_audio_policy = startup_audio_policy;
        s.timeline = Some(timeline.clone());
        s.phase = LivePhase::Ready;
        if let Some(timing) = shared.profiler.request_timing() {
            let op = Operation::open(open.session);
            timing.bind(
                op,
                timeline.key,
                av.timing_modalities(layers.processing_enabled() && !enabled_subtitles.is_empty()),
            );
            let restore = if restore_error.is_some() {
                Restoration::FallbackOrPartial
            } else if had_restore {
                Restoration::Restored
            } else {
                Restoration::Defaults
            };
            timing.restored(
                open.session,
                restore,
                timeline.position.as_nanos().try_into().ok(),
            );
            timing.mark(op, OwnerStage::NativeReady);
            timing.finish(op, Outcome::Applied);
        }
        s.last_error = match (restore_error, shared.rate_unavailable.get()) {
            (Some(restore), Some(reason)) => Some(format!("{restore}; {reason}")),
            (restore, unavailable) => restore.or_else(|| unavailable.cloned()),
        };
        if carry.is_some() {
            s.set_discrete_output(sound_device_bridge::direct_rate(carry.as_ref(), &av));
        }
        apply_layer_snapshot(s, layer_snapshots, enabled_subtitles);
        if !layers.processing_enabled() {
            s.caption_status = CaptionStatus::Disabled;
        }
    });
    shared.opening.finish();
    av.finish_opening_diagnostic();
    drop(inbox);
    av.note_ready_route();

    let owner = Owner {
        carry,
        recovery_rebind: None,
        sound,
        selection_rebind: None,
        selection_error: None,
        recovery_error: None,
        rate_error: None,
        end_picture: Default::default(),
        av,
        source,
        source_identity,
        layers,
        deferred_legacy_settings: None,
        prep: None,
        last_preparation: prepared_audio_bridge::PreparationKind::Audio,
        force: true,
        last_key: timeline.key,
        gain_ramps: gain_ramp::Ramps::default(),
        rate_envelope: None,
    };
    Ok(owner)
}
