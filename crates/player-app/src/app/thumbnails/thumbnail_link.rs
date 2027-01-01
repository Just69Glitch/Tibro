//! Preview pictures: which film, which place, and when they stop.
use super::*;

impl State {
    pub(in crate::app) fn thumbnail_before_intent(&mut self, intent: &Intent) {
        if self.shutdown {
            return;
        }
        if let Intent::Bound {
            session, action, ..
        } = intent
        {
            if session.0 == self.delivery.accepted_key().session {
                self.thumbnail_before_intent(action);
            }
            return;
        }
        if matches!(
            intent,
            Intent::TogglePlay
                | Intent::Seek(_)
                | Intent::TransportAction(_)
                | Intent::OpenSource(_)
                | Intent::Open
                | Intent::Close
                | Intent::ThumbnailClear
                | Intent::Playlist(_)
                | Intent::Import(_)
        ) {
            self.revoke_auto_cleanup();
        }
        if matches!(
            intent,
            Intent::Playlist(_)
                | Intent::OpenSource(_)
                | Intent::Open
                | Intent::Stop
                | Intent::Close
                | Intent::ThumbnailClear
        ) {
            let before = self.playlist_view.invalidated;
            self.invalidate_playlist_posters();
            // Another film of the same list changes no row, so the pictures stay.
            self.playlist_view.invalidated = before
                || !matches!(
                    intent,
                    Intent::Playlist(
                        PlaylistCommand::Next
                            | PlaylistCommand::Previous
                            | PlaylistCommand::Select(_)
                    )
                );
        }
        let source_change = matches!(
            intent,
            Intent::OpenSource(_) | Intent::Stop | Intent::Close | Intent::ThumbnailClear
        ) || (matches!(intent, Intent::Open) && self.target.is_some());
        self.thumbnail_clear_all |= source_change;
        self.thumbnail_clear_hover |= !matches!(
            intent,
            Intent::InputError(_)
                | Intent::ThumbnailHover(_)
                | Intent::MasterGain(_)
                | Intent::MasterMute
                | Intent::TrackGain(_, _)
                | Intent::TrackMute(_)
        );
        let Some(bridge) = self.thumbnails.as_mut() else {
            return;
        };
        let result = match intent {
            Intent::Close => {
                bridge.close();
                Ok(())
            }
            Intent::OpenSource(_) | Intent::Stop => bridge.invalidate_source(),
            Intent::Open if self.target.is_some() => bridge.invalidate_source(),
            Intent::ThumbnailHover(_) if bridge.swift => Ok(()),
            Intent::ThumbnailHover(_) | Intent::ThumbnailLeave => bridge.leave(),
            Intent::ThumbnailClear => bridge.invalidate_display(),
            Intent::TogglePlay
            | Intent::Playlist(_)
            | Intent::Recover
            | Intent::Seek(_)
            | Intent::TransportAction(_)
            | Intent::Rate(_)
            | Intent::TrackEnable(_)
            | Intent::AudioAll
            | Intent::AudioNone
            | Intent::AudioSolo(_)
            | Intent::AudioPolicyReapply
            | Intent::AudioPolicyResetOverride
            | Intent::CaptionEnabled
            | Intent::CaptionTrack(_)
            | Intent::CaptionOffset(_)
            | Intent::CaptionOffsetStep(_)
            | Intent::CaptionSize(_)
            | Intent::CaptionOutline(_)
            | Intent::CaptionColor(_)
            | Intent::CaptionPart(_, _)
            | Intent::CaptionReset
            | Intent::CaptionResetTiming
            | Intent::LayerEnable(_)
            | Intent::LayerAll
            | Intent::LayerNone
            | Intent::LayerSolo(_)
            | Intent::LayerRetry(_)
            | Intent::LayerRemove(_)
            | Intent::Import(_)
            | Intent::QueueBusy => bridge.revoke_before_command(),
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
        }
    }

    pub(in crate::app) fn sync_thumbnails(&mut self) {
        self.sync_playlist_posters();
        if self.shutdown {
            if let Some(bridge) = &mut self.thumbnails {
                bridge.close();
            }
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let context = PlaybackThumbnailContext {
            session_id: snapshot.session.0,
            revision: snapshot.revision,
            item_id: self
                .target
                .as_ref()
                .and_then(|target| target.item().cloned()),
            metadata: snapshot.thumbnail_metadata.clone(),
            phase_ready: snapshot.phase == LivePhase::Ready,
            native_paused_settled: snapshot.native_playback_state == Some(PlaybackState::Paused),
            native_playing_confirmed: snapshot.native_playback_state
                == Some(PlaybackState::Playing),
            ended: snapshot.ended,
            command_pending: self.thumbnail_admission_hold
                || self.thumbnail_mailbox_pending
                || self
                    .playlist
                    .as_ref()
                    .is_some_and(PlaylistRuntime::inspection_busy)
                || self.commands.is_pending()
                || !self.in_flight.is_empty()
                || !self.pending_controls.is_empty()
                || self.play_request.is_some()
                || self.optimistic_seek.is_some()
                || self.audio_policy.is_some()
                || self.pending_import.is_some()
                || self.load_flight.is_some(),
            caption_preparation_busy: snapshot.caption_preparation_busy,
        };
        let Some(bridge) = &mut self.thumbnails else {
            return;
        };
        bridge.swift = self.play_chosen;
        let current_token = self
            .playlist
            .as_ref()
            .and_then(PlaylistRuntime::current_poster_token);
        if let Err(error) = bridge
            .set_preview_demand(!self.playlist_view.queued_current_hidden)
            .and_then(|()| bridge.set_current_playlist_token(current_token))
            .and_then(|()| bridge.observe(context))
        {
            self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
        }
        if let Some(error) = bridge.failure() {
            self.thumbnail_error = Some(error.chars().take(192).collect());
        }
    }

    pub(in crate::app) fn flush_thumbnail_invalidations(&mut self, ui: &PlayerWindow) {
        playlist_frontend::clear_images(ui, self);
        if self.thumbnail_clear_all {
            self.thumbnail_ui.invalidate_all(ui);
        } else if self.thumbnail_clear_hover {
            self.thumbnail_ui.invalidate_hover(ui);
        }
        self.thumbnail_clear_all = false;
        self.thumbnail_clear_hover = false;
    }

    pub(in crate::app) fn apply_thumbnails(&mut self, ui: &PlayerWindow) {
        ui.set_thumbnail_hover_enabled(
            !self.shutdown
                && self.thumbnails.as_ref().is_some_and(|bridge| {
                    bridge
                        .preferences()
                        .is_some_and(|value| value.timeline.generates())
                }),
        );
        ui.set_thumbnail_controls_enabled(
            !self.shutdown
                && self.thumbnails.as_ref().is_some_and(|bridge| {
                    bridge.client_snapshot().state == player_thumbnails::client::ClientState::Ready
                }),
        );
        self.flush_thumbnail_invalidations(ui);
        if self.playlist_view.queued_current_hidden {
            self.thumbnail_ui.invalidate_all(ui);
            ui.set_thumbnail_status("Preview command pending".into());
            return;
        }
        if let Some(bridge) = &self.thumbnails {
            self.thumbnail_ui.apply(
                ui,
                bridge,
                self.delivery.accepted_key().session,
                self.target.as_ref().and_then(|target| target.item()),
                self.snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.thumbnail_metadata.as_ref()),
            );
        } else if self.thumbnail_error.is_some() {
            ui.set_thumbnail_status("Previews unavailable".into());
        } else {
            ui.set_thumbnail_status("Previews disabled".into());
        }
    }

    pub(in crate::app) fn thumbnails_exited(&self) -> bool {
        self.thumbnails
            .as_ref()
            .is_none_or(|bridge| bridge.is_exited())
    }
}
