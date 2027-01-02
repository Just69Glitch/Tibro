//! What the engine reports, and the lines about it.
use super::*;
use crate::words::{is, key, with};

impl State {
    pub(in crate::app) fn read_snapshot(&mut self) {
        if self.profiler.request_timing().is_some() {
            self.delivery.publish_request_timing();
        }
        let Some(active) = &self.active else {
            return;
        };
        // While the speed selector is optimistic, take playback and the
        // accepted endpoint under one native publication lock. The ordinary
        // polling path still reads only playback.
        let (snapshot, accepted_rate) = if self.needs_rate_snapshot() {
            self.split_rate_snapshot(active.live.playback_control_snapshot())
        } else {
            (active.live.snapshot(), None)
        };
        let active_session = active.session;
        let closing = active.closing;
        if snapshot.session != active_session {
            return;
        }
        if self.acknowledge_closed(active_session, &snapshot) {
            self.active = None;
            self.snapshot = None;
            return;
        }
        if closing || snapshot.session.0 != self.delivery.accepted_key().session {
            return;
        }
        self.observe_with_rate(snapshot, accepted_rate);
        self.check_first_picture(Instant::now());
    }

    /// A pipeline can finish preroll without delivering a usable stamped picture.
    /// Re-preroll the same paused position once. Do not start the clock, consume
    /// a manual seek, or retry an old position after its owner has changed.
    fn check_first_picture(&mut self, now: Instant) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if matches!(active.first_picture, FirstPicture::Done) {
            return;
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        if snapshot.session != active.session || active.closing || self.shutdown {
            active.first_picture = FirstPicture::Done;
            return;
        }
        if snapshot.phase != LivePhase::Ready {
            return;
        }
        let watch = std::mem::replace(&mut active.first_picture, FirstPicture::Done);
        let Some(timeline) = &snapshot.timeline else {
            return;
        };
        let current = key(timeline.key);
        if snapshot.stopped.is_some()
            || snapshot.ended
            || timeline.state != PlaybackState::Paused
            || snapshot.native_playback_state != Some(PlaybackState::Paused)
            || timeline.duration.is_some_and(|d| timeline.position >= d)
            || self.play_request.is_some()
            || !self.desired_paused
            || self.optimistic_seek.is_some()
            || self.commands.pending_seek().is_some()
            || !self.delivery.missing_picture(current)
        {
            return;
        }
        match watch {
            FirstPicture::Opening => {
                if snapshot
                    .media_info
                    .as_ref()
                    .is_some_and(|m| m.tracks.iter().any(|t| t.kind == TrackKind::Video))
                {
                    active.first_picture = FirstPicture::Waiting(current, timeline.position, now);
                }
            }
            FirstPicture::Waiting(expected, position, since)
                if expected == current && position == timeline.position =>
            {
                if now.duration_since(since) < Duration::from_millis(500) {
                    active.first_picture = watch;
                } else if self.commands.can_accept(&LiveAction::Seek(position)) {
                    self.queue(LiveAction::Seek(position));
                }
            }
            _ => {}
        }
    }

    pub(in crate::app) fn needs_rate_snapshot(&self) -> bool {
        self.rate_ramp.is_some() && (self.rate_reconcile || self.pending_control(&Control::Rate))
    }

    pub(in crate::app) fn split_rate_snapshot(
        &self,
        controls: PlaybackControlSnapshot,
    ) -> (LiveSnapshot, Option<usize>) {
        let accepted = shortcuts::validated_rate_target_index(
            &controls,
            controls.audio.playback.session,
            self.delivery.accepted_key(),
        );
        (controls.audio.playback, accepted)
    }

    pub(in crate::app) fn observe_with_rate(
        &mut self,
        snapshot: LiveSnapshot,
        accepted_rate: Option<usize>,
    ) {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|old| old.session == snapshot.session && old.revision > snapshot.revision)
        {
            return;
        }
        if snapshot.session.0 != self.delivery.accepted_key().session {
            return;
        }
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.observe(&snapshot);
        }
        let autoplay_ready = self.playlist_play_after_open == Some(snapshot.session)
            && snapshot.phase == LivePhase::Ready
            && snapshot.stopped.is_none()
            && !snapshot.ended;
        // One that breaks off at once is not opened again and again.
        if snapshot.phase == LivePhase::Failed || snapshot.stopped.is_some() {
            self.playlist_play_after_open = None;
        }
        if let Some(operation) = &self.audio_policy
            && let Some(request) = operation.native_request
            && let Some(completion) = snapshot.completions.iter().find(|c| c.request == request)
        {
            self.rejected_reset = (operation.reset
                && matches!(completion.result, CompletionResult::Rejected(_)))
            .then_some(request);
            let result = match &completion.result {
                CompletionResult::Applied => key::MESSAGES_SOUND_APPLIED.into(),
                CompletionResult::Rejected(error) => with(
                    key::MESSAGES_SOUND_APPLY_REJECTED,
                    &[&error.chars().take(400).collect::<String>()],
                ),
                CompletionResult::Superseded => key::MESSAGES_SOUND_APPLY_SUPERSEDED.into(),
                CompletionResult::Cancelled => key::MESSAGES_SOUND_APPLY_CANCELLED.into(),
            };
            let told = if operation.reset {
                key::MESSAGES_SOUND_MEDIA_OVERRIDE_CLEARED_DURABLY_AUDIO_POLICY
            } else {
                key::MESSAGES_SOUND_AUDIO_POLICY
            };
            self.policy_notice = Some(with(told, &[&result]));
            self.audio_policy = None;
        }
        self.in_flight
            .retain(|request| !snapshot.completions.iter().any(|c| &c.request == request));
        let old_audio = self
            .audio
            .iter()
            .map(|a| (track_label(&a.descriptor), a.enabled, a.gain, a.muted))
            .collect::<Vec<_>>();
        let old_layers = self.layers.clone();
        let rejected = self.pending_controls.iter().find_map(|(_, request)| {
            // This exact reset rejection has a richer durable+native outcome below.
            // Other controls keep the existing generic error priority.
            if self.rejected_reset == Some(*request) {
                return None;
            }
            snapshot.completions.iter().find_map(|c| {
                if &c.request == request {
                    if let CompletionResult::Rejected(error) = &c.result {
                        Some(error.chars().take(512).collect::<String>())
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
        });
        let settling_rate = self.needs_rate_snapshot();
        self.pending_controls
            .retain(|(_, id)| !snapshot.completions.iter().any(|c| &c.request == id));
        if let Some(error) = rejected {
            self.error = Some(error);
        }
        if let Some(Completion {
            result: CompletionResult::Rejected(error),
            ..
        }) = snapshot
            .completions
            .iter()
            .find(|c| c.request.0 == self.render_revision)
        {
            let expected = self.render_revision;
            if self.delivery.reconcile_caption_target_preserving_display(
                self.delivery.accepted_key(),
                self.viewport_revision,
                expected,
                snapshot.render_revision,
            ) {
                self.render_revision = snapshot.render_revision;
            }
            self.error = Some(with(
                key::MESSAGES_SUBTITLES_SUBTITLE_SELECTION_SETTINGS_REJECTED,
                &[&error.chars().take(450).collect::<String>()],
            ));
        }
        if let Some(info) = &snapshot.media_info {
            let selection_pending = self.pending_control(&Control::AudioSelection);
            let mut audio = Vec::new();
            for descriptor in info.tracks.iter().filter(|t| t.kind == TrackKind::Audio) {
                let old = self.audio.iter().find(|a| a.descriptor.id == descriptor.id);
                let applied = snapshot
                    .audio
                    .iter()
                    .find(|a| a.track.as_ref() == Some(&descriptor.id));
                let pending = self.pending_control(&Control::Audio(Some(descriptor.id.clone())));
                audio.push(TrackControl {
                    descriptor: descriptor.clone(),
                    enabled: if selection_pending {
                        old.is_some_and(|a| a.enabled)
                    } else {
                        snapshot.enabled_audio.contains(&descriptor.id)
                    },
                    gain: if pending {
                        old.map_or(1.0, |a| a.gain)
                    } else {
                        applied.map_or_else(|| old.map_or(1.0, |a| a.gain), |a| a.gain)
                    },
                    muted: if pending {
                        old.is_some_and(|a| a.muted)
                    } else {
                        applied.map_or_else(|| old.is_some_and(|a| a.muted), |a| a.muted)
                    },
                });
            }
            self.audio = audio;
            self.subtitle_tracks = info
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Subtitle)
                .cloned()
                .collect();
        }
        if !self.pending_control(&Control::Audio(None))
            && let Some(master) = snapshot.audio.iter().find(|a| a.track.is_none())
        {
            self.master_gain = master.gain;
            self.master_muted = master.muted;
        }
        // A seek can advance delivery between reading the native publication
        // and consuming its terminal request. Drain the request normally, but
        // keep reading paired state until the timeline catches up.
        self.rate_reconcile = settling_rate
            && accepted_rate.is_none()
            && !self.pending_control(&Control::Rate)
            && snapshot.phase == LivePhase::Ready
            && snapshot
                .timeline
                .as_ref()
                .is_some_and(|t| key(t.key) != self.delivery.accepted_key());
        if !self.rate_reconcile
            && !self.pending_control(&Control::Rate)
            && let Some(timeline) = &snapshot.timeline
        {
            // A cancelled ramp can stop exactly on a different preset. Keep
            // its accepted endpoint across repeated observations of that step.
            let index = accepted_rate.or_else(|| {
                if self.rate_ramp.is_some()
                    && !settling_rate
                    && self
                        .snapshot
                        .as_ref()
                        .and_then(|old| old.timeline.as_ref())
                        .is_some_and(|old| old.rate == timeline.rate)
                {
                    return None;
                }
                RATES.iter().position(|r| *r == timeline.rate)
            });
            if let Some(index) = index {
                self.rate_index = index;
            }
        }
        let focused = self.focused_id();
        let selection_pending = self.pending_control(&Control::LayerSelection);
        if !selection_pending {
            self.desired_layers = snapshot.enabled_subtitles.clone();
        }
        self.layers = snapshot
            .subtitle_layers
            .iter()
            .map(|applied| {
                let mut layer = applied.clone();
                if let Some(old) = self.layers.iter().find(|l| l.id == applied.id) {
                    if self.pending_control(&Control::Layer(applied.id.clone())) {
                        layer.settings = old.settings.clone();
                    }
                    if selection_pending {
                        layer.settings.enabled = old.settings.enabled;
                    }
                }
                layer
            })
            .collect();
        if !self.layers.is_empty() {
            self.subtitle_index = focused
                .and_then(|id| self.layers.iter().position(|l| l.id == id))
                .map_or(1, |i| i + 1);
            self.select_caption();
        } else if !self.initialized && !self.pending_control(&Control::LegacyCaption) {
            self.captions = snapshot.caption_settings.clone();
            self.subtitle_index = snapshot
                .selected_subtitle
                .as_ref()
                .and_then(|id| self.subtitle_tracks.iter().position(|t| &t.id == id))
                .map_or(0, |i| i + 1);
        }
        self.initialized = true;
        self.models_dirty |= old_layers != self.layers
            || old_audio
                != self
                    .audio
                    .iter()
                    .map(|a| (track_label(&a.descriptor), a.enabled, a.gain, a.muted))
                    .collect::<Vec<_>>();
        if snapshot.phase == LivePhase::Ready {
            self.delivery.set_video_ready(true);
        }
        if let Some((request, _)) = self.optimistic_seek
            && snapshot.completions.iter().any(|c| c.request == request)
        {
            self.optimistic_seek = None;
        }
        if self
            .play_request
            .is_some_and(|request| snapshot.completions.iter().any(|c| c.request == request))
        {
            self.play_request = None;
        }
        if self.play_request.is_none()
            && let Some(timeline) = &snapshot.timeline
        {
            self.desired_paused = snapshot.ended || timeline.state != PlaybackState::Playing;
        }
        let paused_now = snapshot
            .timeline
            .as_ref()
            .is_some_and(|t| t.state == PlaybackState::Paused);
        let was_playing = self
            .snapshot
            .as_ref()
            .and_then(|s| s.timeline.as_ref())
            .is_some_and(|t| t.state == PlaybackState::Playing);
        self.snapshot = Some(snapshot);
        self.note_request_ready(OwnerStage::AppReady);
        self.refresh_processing();
        self.sync_thumbnails();
        if autoplay_ready
            && (self.plays_on() || self.play_chosen)
            && self.commands.can_accept(&LiveAction::Play)
        {
            // This owner also performs the following push: local queue pressure
            // cannot consume automatic intent before Play can be admitted.
            self.playlist_play_after_open = None;
            self.desired_paused = true;
            self.intent(Intent::TogglePlay);
        }
        if paused_now
            && (was_playing || (self.pending_controls.is_empty() && !self.commands.is_pending()))
        {
            self.capture_save();
        }
    }

    /// A film with pictures is playing in a window that is not minimized.
    pub(in crate::app) fn shows_moving_film(&self) -> bool {
        let info = self.snapshot.as_ref().and_then(|s| s.media_info.as_ref());
        !self.paused()
            && !self.shutdown
            && self.window_settings.minimized != Some(true)
            && info.is_some_and(|i| i.tracks.iter().any(|t| t.kind == TrackKind::Video))
    }

    pub(in crate::app) fn video_hud_stats(
        &self,
        active: Option<SessionId>,
    ) -> Option<ClipVideoStats> {
        let session = active?;
        let snapshot = self.snapshot.as_ref()?;
        // Audio-only opens keep the offered video sink outside the playback graph.
        if snapshot.session != session
            || snapshot.phase != LivePhase::Ready
            || !snapshot
                .media_info
                .as_ref()?
                .tracks
                .iter()
                .any(|t| t.kind == TrackKind::Video)
        {
            return None;
        }
        let clip = self.delivery.clip_video_stats();
        // The small steps of a speed change move the picture's key ahead of the snapshot's.
        (clip.key.session == session.0 && self.delivery.shows(key(snapshot.timeline.as_ref()?.key)))
            .then_some(clip)
    }

    pub(in crate::app) fn note_request_ready(&self, stage: OwnerStage) {
        let Some(timing) = self.profiler.request_timing() else {
            return;
        };
        if self.ready()
            && let Some(timeline) = self.snapshot.as_ref().and_then(|s| s.timeline.as_ref())
            && key(timeline.key) == self.delivery.accepted_key()
        {
            // A seek requires a real duration for the maintained slider to act.
            let seekable = timeline.duration.is_some_and(|d| !d.is_zero());
            if seekable
                || timing
                    .snapshot()
                    .rows
                    .iter()
                    .flatten()
                    .any(|r| r.key == Some(timeline.key) && r.operation.seek.is_none())
            {
                timing.mark_key(timeline.key, stage);
            }
        }
    }

    pub(in crate::app) fn ready(&self) -> bool {
        !self.shutdown
            && self.pending.is_none()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.phase == LivePhase::Ready)
    }

    pub(in crate::app) fn paused(&self) -> bool {
        if !self.ready() {
            return true;
        }
        if self.play_request.is_some() {
            return self.desired_paused;
        }
        self.snapshot.as_ref().is_none_or(|s| {
            s.ended
                || s.timeline
                    .as_ref()
                    .is_none_or(|t| t.state != PlaybackState::Playing)
        })
    }

    pub(in crate::app) fn status(&self) -> String {
        if self.shutdown {
            return if self.active.is_some() {
                key::MESSAGES_PLAYBACK_CLOSING_NATIVE_PLAYBACK
            } else {
                key::MESSAGES_PLAYBACK_FLUSHING_SAVED_STATE
            }
            .into();
        }
        if self.active.as_ref().is_some_and(|a| a.closing) {
            return key::MESSAGES_PLAYBACK_WAITING_PREVIOUS_PLAYBACK_CLOSE.into();
        }
        if let Some(error) = self
            .error
            .as_ref()
            .or(self.storage_error.as_ref())
            .or(self.load_error.as_ref())
        {
            return error.clone();
        }
        if let Some(error) = &self.playlist_error {
            return self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.last_error.as_ref())
                .unwrap_or(error)
                .clone();
        }
        if self.audio_policy.is_some()
            && let Some(notice) = &self.policy_notice
        {
            return notice.clone();
        }
        if self.pending_control(&Control::AudioSelection) {
            return key::MESSAGES_SOUND_APPLYING_AUDIO_SELECTION.into();
        }
        if self.pending_import.is_some()
            || self
                .load_flight
                .as_ref()
                .is_some_and(|l| matches!(l.purpose, LoadPurpose::Import(_)))
        {
            return key::MESSAGES_SUBTITLES_IDENTIFYING_SUBTITLE_SOURCE_BACKGROUND.into();
        }
        let Some(snapshot) = &self.snapshot else {
            return if self.target.is_none() {
                key::MESSAGES_PLAYBACK_OPEN_LOCAL_SOURCE_BEGIN.into()
            } else {
                key::MESSAGES_PLAYBACK_OPENING_NATIVE_SHARED_PLAYBACK.into()
            };
        };
        if let Some(request) = self.rejected_reset
            && let Some(index) = snapshot
                .completions
                .iter()
                .position(|c| c.request == request)
            && let CompletionResult::Rejected(error) = &snapshot.completions[index].result
            && snapshot
                .last_error
                .as_ref()
                .is_none_or(|last| last == error)
            && !snapshot.completions[index + 1..]
                .iter()
                .any(|c| matches!(c.result, CompletionResult::Rejected(_)))
            && let Some(notice) = &self.policy_notice
        {
            return notice.clone();
        }
        if let Some(error) = &snapshot.last_error {
            return error.clone();
        }
        if let Some(notice) = &self.policy_notice {
            return notice.clone();
        }
        if snapshot.ended {
            return [
                key::MESSAGES_PLAYBACK_ENDED,
                key::MESSAGES_PLAYBACK_PLAY_TO_REPLAY,
            ]
            .join(" · ");
        }
        match snapshot.phase {
            LivePhase::Opening => key::MESSAGES_PLAYBACK_OPENING_NATIVE_SHARED_PLAYBACK.into(),
            LivePhase::Ready => [
                key::MESSAGES_PLAYBACK_SHARED_NATIVE_AUDIO_VIDEO,
                key::MESSAGES_PLAYBACK_LIVE_NATIVE_SUBTITLES,
                self.renderer_label,
            ]
            .join(" · "),
            LivePhase::Failed => key::MESSAGES_PLAYBACK_PLAYBACK_FAILED.into(),
            LivePhase::Closed => key::MESSAGES_PLAYBACK_CLOSED.into(),
        }
    }

    pub(in crate::app) fn caption_status(&self) -> String {
        if let Some(error) = &self.error
            && is(
                error,
                key::MESSAGES_SUBTITLES_SUBTITLE_SELECTION_SETTINGS_REJECTED,
            )
        {
            return error.clone();
        }
        let Some(snapshot) = &self.snapshot else {
            return key::MESSAGES_SUBTITLES_WAITING_SUBTITLE_DISCOVERY.into();
        };
        if let Some(Completion {
            result: CompletionResult::Rejected(error),
            ..
        }) = snapshot
            .completions
            .iter()
            .find(|c| c.request.0 == self.render_revision)
        {
            return with(
                key::MESSAGES_SUBTITLES_SUBTITLE_SELECTION_SETTINGS_REJECTED,
                &[&error],
            );
        }
        if let Some(layer) = self
            .subtitle_index
            .checked_sub(1)
            .and_then(|i| self.layers.get(i))
        {
            let on = self.layers.iter().filter(|l| l.settings.enabled).count();
            return [
                with(key::MESSAGES_SUBTITLES_EDITING, &[&layer.id.0]),
                layer_status(&layer.status),
                with(key::MESSAGES_SUBTITLES_OF_4_ENABLED, &[&on]),
            ]
            .join(" · ");
        }
        match &snapshot.caption_status {
            CaptionStatus::Unavailable if !self.subtitle_tracks.is_empty() => [
                key::MESSAGES_SUBTITLES_SELECTED_SUBTITLE_UNAVAILABLE_UNSUPPORTED,
                key::MESSAGES_SUBTITLES_ASS_COVERAGE_ONLY,
            ]
            .join(" · "),
            CaptionStatus::Unavailable => {
                key::MESSAGES_SUBTITLES_NO_SUPPORTED_SUBTITLE_SELECTED.into()
            }
            CaptionStatus::Preparing => [
                key::MESSAGES_SUBTITLES_PREPARING_SELECTED_SUBTITLES,
                key::MESSAGES_SUBTITLES_PLAYBACK_IS_INDEPENDENT,
            ]
            .join(" · "),
            CaptionStatus::Ready => [
                key::MESSAGES_SUBTITLES_NATIVE_LIBASS,
                key::MESSAGES_SUBTITLES_LIVE_CAPTIONS,
            ]
            .join(" · "),
            CaptionStatus::Disabled => key::MESSAGES_SUBTITLES_SUBTITLES_DISABLED.into(),
            CaptionStatus::Failed(error) => with(key::MESSAGES_SUBTITLES_SUBTITLE_ERROR, &[&error]),
        }
    }
}

pub(in crate::app) fn layer_status(status: &CaptionStatus) -> String {
    match status {
        CaptionStatus::Unavailable => key::MESSAGES_SUBTITLES_UNAVAILABLE.into(),
        CaptionStatus::Preparing => key::MESSAGES_SUBTITLES_PREPARING.into(),
        CaptionStatus::Ready => key::MESSAGES_SUBTITLES_READY.into(),
        CaptionStatus::Disabled => key::MESSAGES_SUBTITLES_DISABLED.into(),
        CaptionStatus::Failed(error) => with(key::MESSAGES_SUBTITLES_FAILED, &[error]),
    }
}
