//! Opening a film, changing to another one and closing it.
use super::*;
use player_state::playlist::Readiness;

impl State {
    pub(in crate::app) fn replace(&mut self, shutdown: bool) {
        let rebound = (!shutdown).then(|| self.playlist_open.clone()).flatten();
        self.replace_target(shutdown, None);
        if let Some((token, target)) = rebound
            && self.target.as_ref() == Some(&target)
            && let Some(playlist) = self.playlist.as_mut()
        {
            let row = playlist.playlist().details(token.id());
            let failed = row.is_some_and(|row| matches!(row.readiness(), Readiness::Failed(_)));
            let (token, target) = match playlist.playlist().token(token.id()) {
                Some(row) if failed => match playlist.command(PlaylistCommand::Select(row)) {
                    Ok(PlaylistEffect::Open { token, target }) => (token, target),
                    _ => (token, target),
                },
                _ => (token, target),
            };
            self.playlist_open = Some((token.clone(), target.clone()));
            playlist.bind_open(
                SessionId(self.delivery.accepted_key().session),
                token,
                target,
            );
        }
    }

    /// The film goes, with its place saved. The player and its playlist stay.
    pub(in crate::app) fn stop(&mut self) {
        if self.target.is_none() || self.shutdown {
            return;
        }
        self.playlist_open = None;
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.detach_open();
        }
        self.replace_target(false, None);
        // Only now: the place was saved under the old target.
        self.target = None;
        self.pending = None;
        self.continued = None;
        self.source_dirty = true;
    }

    pub(in crate::app) fn replace_target(
        &mut self,
        shutdown: bool,
        target: Option<player_state::OpenTarget>,
    ) {
        if self.shutdown {
            return;
        }
        if let Some(timing) = self.profiler.request_timing() {
            self.delivery.publish_request_timing();
            timing.fence(
                SessionId(self.delivery.accepted_key().session),
                if shutdown {
                    TimingFence::Closed
                } else {
                    TimingFence::Replaced
                },
            );
        }
        self.invalidate_current_media_usage();
        self.processing_settings.last_idle = None;
        self.processing_settings.coordinator.invalidate();
        self.release_cancelled_processing();
        self.fence_cache_startup_for_accepted_source();
        // Freeze accepted targets before changing the old delivery or occurrence.
        // Further replacements can only replace pending opens; they cannot relabel this save.
        let freeze_control_targets = (self.gain_ramp.is_some() || self.rate_ramp.is_some())
            && self.active.as_ref().is_some_and(|active| {
                !active.closing && active.session.0 == self.delivery.accepted_key().session
            });
        let frozen_controls = if freeze_control_targets {
            let request = self.commands.next_id();
            let active = self.active.as_mut().unwrap();
            active.closing = true;
            let frozen = active.live.close_with_playback_control_snapshot(request);
            (frozen.audio.playback.session == active.session).then_some(frozen)
        } else {
            None
        };
        self.playlist_play_after_open = None;
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.admit_inspection(false);
            if shutdown {
                playlist.close();
            }
        }
        if shutdown {
            if let Some(endpoint) = &self.endpoint_presentation {
                endpoint.close();
            }
            self.capacity.discard_prepared();
            self.playlist_open = None;
        }
        self.thumbnail_clear_all = true;
        self.thumbnail_clear_hover = true;
        if let Some(bridge) = &mut self.thumbnails {
            if shutdown {
                bridge.close();
            } else if let Err(error) = bridge.invalidate_source() {
                self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
            }
        }
        if let Some(frozen) = &frozen_controls {
            self.capture_save_snapshot(Some(frozen));
        } else {
            self.capture_save();
        }
        // Capture the accepted old owner under its old occurrence before selecting a new target.
        if let Some(target) = target {
            self.target = Some(target);
            self.source_dirty = true;
        }
        if !shutdown {
            self.error = None;
            self.load_error = None;
        }
        self.delivery.set_video_ready(false);
        if shutdown {
            self.shutdown_started = Some(Instant::now());
        }
        self.master_gain = 0.25;
        self.master_muted = false;
        self.last_captured = None;
        self.forgotten = false;
        self.pending_import = None;
        self.open_loaded = None;
        // An admitted producer owns the worker's one latest-result slot until
        // its exact ticket drains, even after its session has become obsolete.
        self.invalidate_audio_policy();
        self.pending_controls.clear();
        self.in_flight.clear();
        self.layers.clear();
        self.desired_layers.clear();
        self.render_revision = 0;
        self.captions = CaptionSettings::default();
        self.rate_index = 4;
        self.rate_reconcile = false;
        if !shutdown || !self.shutdown {
            self.closed_ack = None;
        }
        let session = reserve_session_id();
        self.shutdown |= shutdown;
        self.pending = (!self.shutdown && self.target.is_some()).then_some(PendingOpen { session });
        if let Some(timing) = self.profiler.request_timing()
            && self.pending.is_some()
        {
            timing.accept(TimedOperation::open(session), None);
        }
        self.delivery.replace_key(PresentationKey {
            session: session.0,
            transition: 0,
        });
        self.processing_settings.inactivity.rebind(session.0);
        self.commands.set_session(session);
        self.snapshot = None;
        self.optimistic_seek = None;
        self.play_request = None;
        self.desired_paused = true;
        self.initialized = false;
        self.audio.clear();
        self.audio_names = track_names::FileNames::default();
        self.marks.loaded(Default::default());
        self.subtitle_tracks.clear();
        self.subtitle_index = 0;
        self.models_dirty = true;
        if let Some(active) = &mut self.active
            && !active.closing
        {
            active.closing = true;
            active.live.close(self.commands.next_id());
        }
    }

    /// What closing still waits for, in words for the log.
    pub(in crate::app) fn still_open(&self) -> String {
        [
            (self.active.is_none(), "film"),
            (self.cache_history_results_drained(), "cache history"),
            (self.cache_migration_results_drained(), "cache move"),
            (
                self.storage.as_ref().is_none_or(|s| s.status().closed),
                "saved state",
            ),
            (self.pending_save.is_none(), "unsaved position"),
            (self.manifest_can_close(), "unsaved playlist"),
            (self.thumbnails_exited(), "seek pictures"),
            (self.playlist_exited(), "playlist"),
            (self.endpoint_shutdown_finished(), "last picture"),
        ]
        .iter()
        .filter(|(done, _)| !done)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(", ")
    }

    pub(in crate::app) fn start_pending(&mut self) {
        self.start_pending_with(|_| {});
    }

    pub(in crate::app) fn enable_endpoint_presentation(&mut self) {
        if self.endpoint_presentation.is_some() {
            return;
        }
        let endpoint = EndpointPresentation::default();
        let interest = endpoint.clone();
        let replacing = endpoint.clone();
        let observer = endpoint.clone();
        self.delivery.observe_video_assignments(
            move || interest.pending(),
            move || replacing.assigned(None),
            move |frame| {
                observer.assigned(
                    frame.map(|v| (v.key.session, v.key.transition, v.sequence, v.stream_ns)),
                );
            },
        );
        self.endpoint_presentation = Some(endpoint);
    }

    // One construction path; tests may select a headless output without replacing owners.
    pub(in crate::app) fn start_pending_with(&mut self, configure: impl FnOnce(&mut LiveOpen)) {
        if self.active.is_some() || self.shutdown {
            return;
        }
        let Some(target) = &self.target else {
            return;
        };
        if self.pending_save.is_some() {
            return;
        }
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        let loaded = if self.storage.is_some() {
            let Some(loaded) = &self.open_loaded else {
                return;
            };
            if pending.session != loaded.session {
                return;
            }
            self.open_loaded.take().unwrap()
        } else {
            LoadedOpen::defaults(pending.session)
        };
        let open = self.pending.take().unwrap();
        self.closed_ack = None;
        let sink = keyed_video_sink(
            self.delivery.clone(),
            Arc::new(|sample| {
                player_engine::native_epoch::sample_stamp(sample).map(|stamp| key(stamp.key))
            }),
        );
        if self.graphics_card_pictures {
            sink.set_caps(Some(&crate::presentation::graphics_card_caps()));
        }
        let transitions = self.delivery.clone();
        let captions = self.delivery.clone();
        let mut request = LiveOpen {
            session: open.session,
            path: target.path().to_owned(),
            outputs: NativeOutputs {
                audio_mode: AudioOutputMode::NativeDevice,
                video: Some(sink.clone().upcast()),
                subtitle: None,
            },
            callbacks: OutputCallbacks {
                compare_and_advance: Arc::new(move |old, new| {
                    transitions.compare_and_advance(key(old), key(new))
                }),
                publish_captions: Arc::new(move |result| {
                    // Publications carry actual revisions; they never select the target.
                    let _ = captions.submit_captions(
                        key(result.key),
                        result.viewport_revision,
                        result.render_revision,
                        result.frame,
                    );
                }),
                capture_audio: None,
            },
            initial_audio: InitialAudio::Policy(loaded.policy),
            master_gain: self.master_gain,
            master_muted: self.master_muted,
            viewport: self.viewport,
            scratch: self.scratch.clone(),
        };
        configure(&mut request);
        if let Some(bridge) = &self.thumbnails {
            self.install_font_cache(bridge);
        }
        let transitions = LiveTransitionOptions {
            gain_ramp: self.gain_ramp,
            rate_ramp: self.rate_ramp,
        };
        let saved = loaded.restored.as_ref();
        self.continued = Some(saved.map_or(Duration::ZERO, |saved| {
            Duration::from_millis(saved.state.position_ms)
        }));
        let spawned = LiveSession::spawn_profiled_restored_with_endpoint(
            request,
            self.profiler.clone(),
            loaded.restored,
            Some(loaded.subtitles),
            transitions,
            Some(self.font_cache.clone()),
            (
                self.subtitle_processing_open(),
                self.endpoint_presentation.clone(),
            ),
        );
        match spawned {
            Ok(live) => {
                self.active = Some(Active {
                    first_picture: FirstPicture::Opening,
                    session: open.session,
                    live,
                    sink,
                    closing: false,
                });
                self.queue_drops = CumulativeCounter::default();
                self.base_drops = CumulativeCounter::default();
                // Reopened workers start at zero revisions. Caller revisions remain monotonic.
                self.queue_viewport();
            }
            Err(error) => {
                if let Some(timing) = self.profiler.request_timing() {
                    timing.finish(TimedOperation::open(open.session), TimedOutcome::Failed);
                }
                self.error = Some(error);
            }
        }
    }

    pub(in crate::app) fn final_profile_ready(&self) -> bool {
        self.shutdown
            && self.endpoint_shutdown_finished()
            && !self.save_failed
            && self.auto_cleanup_flight_id().is_none()
            && self.expiry_flight_id().is_none()
            && !self.cache_prune_settings_pending()
            && !self.cache_capacity_settings_pending()
            && self.cache_location_close_ok()
            && self.cache_migration_results_drained()
            && self.active.is_none()
            && self.pending.is_none()
            && self.closed_ack.is_some()
            && self.playlist_exited()
            && self.thumbnail_error.is_none()
            && self.thumbnails.as_ref().is_none_or(|bridge| {
                bridge.is_exited()
                    && bridge.failure().is_none()
                    && bridge.client_snapshot().failure.is_none()
            })
            && self.storage.as_ref().is_none_or(|s| {
                let automatic = s.status_with_cache_auto_cleanup_settings();
                let automatic_finished = automatic.settings.is_none() || automatic.error.is_none();
                let expiry = s.status_with_cache_expiry_settings();
                let expiry_finished = expiry.settings.is_none() || expiry.error.is_none();
                let capacity = s.status_with_cache_capacity_settings();
                let capacity_finished = capacity.settings.is_none() || capacity.error.is_none();
                let captured = capacity.playback;
                // Initial optional-family unreadability is independent of a
                // healthy playback Close. An accepted failed settings write
                // retains readable old settings plus an explicit write error.
                let settings_finished = captured.settings.is_none() || captured.error.is_none();
                let status = captured
                    .playback
                    .playback
                    .playback
                    .playback
                    .playback
                    .playback
                    .playback;
                status.closed
                    && automatic_finished
                    && expiry_finished
                    && capacity_finished
                    && settings_finished
                    && self
                        .storage_close
                        .is_some_and(|ticket| status.flushed_ticket == ticket)
                    && status.error.is_none()
            })
    }

    pub(in crate::app) fn endpoint_shutdown_finished(&self) -> bool {
        self.endpoint_presentation
            .as_ref()
            .is_none_or(EndpointPresentation::shutdown_finished)
    }

    pub(in crate::app) fn acknowledge_closed(
        &mut self,
        active_session: SessionId,
        snapshot: &LiveSnapshot,
    ) -> bool {
        if snapshot.session == active_session && snapshot.phase == LivePhase::Closed {
            self.closed_ack = Some(active_session);
            true
        } else {
            false
        }
    }
}
