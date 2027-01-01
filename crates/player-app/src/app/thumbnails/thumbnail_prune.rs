//! Explicit maintained admission; observing or polling never requests pruning.
use super::{LivePhase, PlaybackState, State};
use player_cache::PruneRequest;

use player_jobs::PruneSubmitError;

use player_thumbnails::client::ClientState;
use std::time::Duration;

impl State {
    pub(in crate::app) fn foreground_blocks_prune(&self) -> bool {
        let native_idle =
            (self.target.is_none() && self.active.is_none() && self.pending.is_none())
                || self.active.as_ref().is_some_and(|active| {
                    !active.closing
                        && self.snapshot.as_ref().is_some_and(|native| {
                            native.session == active.session
                                && native.phase == LivePhase::Ready
                                && native.native_playback_state == Some(PlaybackState::Paused)
                                && !native.caption_preparation_busy
                        })
                });
        !native_idle
            || self.pending.is_some()
            || self.thumbnail_mailbox_pending
            || self.thumbnail_admission_hold
            || self.commands.is_pending()
            || !self.in_flight.is_empty()
            || !self.pending_controls.is_empty()
            || self.play_request.is_some()
            || self.optimistic_seek.is_some()
            || self.pending_save.is_some()
            || self.transport_pending.is_some()
            || self.window_settings.pending.is_some()
            || self.shortcut_settings.pending.is_some()
            || self.increment_settings.pending.is_some()
            || self.audio_settings.pending.is_some()
            || !self.manifest_can_close()
            || self.load_flight.is_some()
            || self.open_loaded.is_some()
            || self.audio_policy.is_some()
            || self.pending_import.is_some()
            || self.playlist_mutations_loading()
            || self
                .playlist
                .as_ref()
                .is_some_and(|playlist| playlist.inspection_busy())
    }

    pub(in crate::app) fn prune_admission(
        &self,
        request: PruneRequest,
    ) -> Result<(), PruneSubmitError> {
        if !(1..=player_cache::MAX_PRUNE_VICTIMS).contains(&request.max_victims)
            || request.work_time < Duration::from_millis(1)
            || request.work_time > player_cache::MAX_PRUNE_WORK_TIME
        {
            return Err(PruneSubmitError::Invalid);
        }
        self.prune_idle_admission()
    }
    pub(in crate::app) fn prune_idle_admission(&self) -> Result<(), PruneSubmitError> {
        if self.shutdown {
            return Err(PruneSubmitError::Closed);
        }
        let bridge = self.thumbnails.as_ref().ok_or(PruneSubmitError::NotReady)?;
        let snapshot = bridge.client_snapshot();
        if bridge.failure().is_some()
            || snapshot.failure.is_some()
            || matches!(
                snapshot.state,
                ClientState::Closing | ClientState::Exited | ClientState::Failed
            )
        {
            return Err(PruneSubmitError::Closed);
        }
        if snapshot.state == ClientState::Starting {
            return Err(PruneSubmitError::NotReady);
        }
        if self.foreground_blocks_prune()
            || self.cache_prune_settings_pending()
            || self.cache_capacity_settings_pending()
            || snapshot.state != ClientState::Ready
            || snapshot.stats.live_graphs != 0
            || bridge.diagnostics().active.is_some()
        {
            return Err(PruneSubmitError::Busy);
        }
        if self.storage.as_ref().is_some_and(|worker| {
            let status = worker.status();
            !status.ready || status.closed
        }) {
            return Err(PruneSubmitError::NotReady);
        }
        Ok(())
    }
}
