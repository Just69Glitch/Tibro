//! The playlist and the film that plays.
use super::*;
use crate::words::key;

impl State {
    pub(in crate::app) fn playlist_command(&mut self, command: PlaylistCommand) {
        if !matches!(command, PlaylistCommand::Details(_)) && self.playlist_mutations_loading() {
            self.playlist_error = Some(key::MESSAGES_PLAYLIST_PLAYLIST_LOADING_TRY_AGAIN.into());
            return;
        }
        let durable = !matches!(command, PlaylistCommand::Details(_));
        let introduces_source = matches!(&command, PlaylistCommand::Append(items) if !items.is_empty())
            || matches!(&command, PlaylistCommand::ReplaceSource { .. });
        let Some(playlist) = self.playlist.as_mut() else {
            self.playlist_error = Some(key::MESSAGES_PLAYLIST_PLAYLIST_WORKER_UNAVAILABLE.into());
            return;
        };
        let revision = playlist.playlist().revision();
        let command = match command {
            PlaylistCommand::Next | PlaylistCommand::Previous => {
                let open = self.target.as_ref().map(|target| target.path());
                match (playlist.playlist()).step(matches!(command, PlaylistCommand::Next), open) {
                    Some(token) => PlaylistCommand::Select(token),
                    None => command,
                }
            }
            command => command,
        };
        let result = playlist.command(command);
        let source_changed = introduces_source && playlist.playlist().revision() != revision;
        match result {
            Ok(effect) => {
                if source_changed {
                    self.fence_cache_startup_for_accepted_source();
                }
                self.playlist_error = None;
                self.playlist_apply_effect(effect, self.play_chosen);
                if durable {
                    self.capture_playlist_manifest();
                }
            }
            Err(error) => self.playlist_error = Some(error.to_string().chars().take(256).collect()),
        }
    }

    pub(super) fn playlist_apply_effect(&mut self, effect: PlaylistEffect, autoplay: bool) {
        if self.shutdown {
            return;
        }
        let PlaylistEffect::Open { token, target } = effect else {
            return;
        };
        // replace_target captures the old accepted owner using State.target;
        // portable current has changed and must never become save authority.
        self.replace_target(false, Some(target.clone()));
        self.playlist_open = Some((token.clone(), target.clone()));
        let session = SessionId(self.delivery.accepted_key().session);
        if let Some(playlist) = self.playlist.as_mut() {
            playlist.bind_open(session, token, target);
        }
        self.playlist_play_after_open = autoplay.then_some(session);
    }

    pub(in crate::app) fn playlist_poll(&mut self) {
        let native_idle = (self.active.is_none() && self.pending.is_none())
            || self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.phase == LivePhase::Ready
                    && (snapshot.native_playback_state == Some(PlaybackState::Paused)
                        || snapshot.ended
                        // Someone looks at the list and wants its lengths and sizes.
                        || self.playlist_view.open)
                    && !snapshot.caption_preparation_busy
            });
        let thumbnail_busy = self.thumbnails.as_ref().is_some_and(|bridge| {
            bridge.client_snapshot().stats.live_graphs != 0 || bridge.diagnostics().active.is_some()
        });
        let allowed = !self.shutdown
            && native_idle
            && self.pending.is_none()
            && !self.thumbnail_mailbox_pending
            && !self.commands.is_pending()
            && self.in_flight.is_empty()
            && self.pending_controls.is_empty()
            && self.play_request.is_none()
            && self.optimistic_seek.is_none()
            && self.load_flight.is_none()
            && self.audio_policy.is_none()
            && self.pending_import.is_none()
            && !thumbnail_busy;
        let Some(playlist) = self.playlist.as_mut() else {
            return;
        };
        playlist.poll();
        let was_busy = playlist.inspection_busy();
        playlist.admit_inspection(allowed);
        let newly_busy = !was_busy && playlist.inspection_busy();
        if let Some(error) = playlist.take_failure() {
            self.playlist_error = Some(error.chars().take(256).collect());
        }
        self.look_for_absent();
        self.sync_playlist_posters();
        if newly_busy
            && let Some(bridge) = self.thumbnails.as_mut()
            && let Err(error) = bridge.revoke_before_command()
        {
            self.thumbnail_error = Some(error.to_string().chars().take(192).collect());
        }
    }

    pub(in crate::app) fn playlist_finish_commands(&mut self) {
        if self.shutdown {
            return;
        }
        if !self.plays_on() && !self.play_chosen {
            self.playlist_play_after_open = None;
        }
        self.video_loop.belongs_to(self.target.as_ref());
        self.follow_end();
        let phase = (self.snapshot.as_ref())
            .filter(|snapshot| self.followed == Some(snapshot.session))
            .map(|snapshot| snapshot.phase);
        // Passed over once it is marked in the list, so this comes to an end.
        if phase == Some(LivePhase::Failed) && self.plays_on() && self.go_on() {
            return;
        }
        if matches!(phase, Some(LivePhase::Ready | LivePhase::Failed)) {
            self.followed = None;
        }
        let ended = self.snapshot.as_ref().is_some_and(|s| s.ended);
        let waiting = (self.playlist.as_ref()).is_some_and(PlaylistRuntime::waits_for_next);
        self.end_seen &= ended;
        if !ended || self.end_seen || waiting {
            return;
        }
        let same = self.video_loop.again();
        if !same && self.playlist_loop && self.go_on() {
            self.end_seen = true;
            return;
        }
        // The only film of a list that loops follows itself.
        let again = same || self.playlist_loop;
        if again && self.play_request.is_none() && self.commands.can_accept(&LiveAction::Play) {
            self.desired_paused = true;
            self.intent(Intent::TogglePlay);
        }
        // Once for each end, also when playing again was refused.
        self.end_seen = !again || self.play_request.is_some();
        if self.end_seen {
            self.video_loop.count_end();
        }
    }

    fn go_on(&mut self) -> bool {
        let open = self.target.as_ref().map(|target| target.path());
        let around = self.playlist_loop;
        if let Some(playlist) = self.playlist.as_mut()
            && let Some(next) = playlist.goes_on_with(open, around)
            && let Ok(effect) = playlist.command(PlaylistCommand::Select(next))
        {
            self.follow(effect);
            return true;
        }
        false
    }

    fn follow(&mut self, effect: PlaylistEffect) {
        if matches!(effect, PlaylistEffect::Open { .. }) {
            self.playlist_apply_effect(effect, true);
            self.followed = self.playlist_play_after_open;
            self.capture_playlist_manifest();
        }
    }

    /// The next film starts by itself.
    pub(in crate::app) fn plays_on(&self) -> bool {
        self.playlist_autoplay_next || self.playlist_loop
    }

    fn follow_end(&mut self) {
        let follow = !self.video_loop.again() && self.plays_on();
        let around = self.playlist_loop;
        let Some(playlist) = self.playlist.as_mut() else {
            return;
        };
        match playlist.take_eos_next(follow, around) {
            Ok(effect) => self.follow(effect),
            Err(error) => self.playlist_error = Some(error.to_string().chars().take(256).collect()),
        }
    }

    pub(in crate::app) fn playlist_exited(&self) -> bool {
        self.playlist
            .as_ref()
            .is_none_or(PlaylistRuntime::is_exited)
    }
}
