//! Explicit State dispatch of a captured binding; no implicit source selection.
use super::State;
use crate::playback_thumbnails::ThumbnailBinding;

use player_thumbnails::client::MediaClearSubmitError;
impl State {
    pub(in crate::app) fn request_current_media_clear(
        &mut self,
        expected: &ThumbnailBinding,
    ) -> Result<u64, MediaClearSubmitError> {
        if self.shutdown {
            return Err(MediaClearSubmitError::Closed);
        }
        let bridge = self
            .thumbnails
            .as_ref()
            .ok_or(MediaClearSubmitError::NotReady)?;
        let current = bridge.binding().ok_or(MediaClearSubmitError::NotReady)?;
        if current != expected {
            return Err(MediaClearSubmitError::StaleSource);
        }
        let native = self
            .snapshot
            .as_ref()
            .ok_or(MediaClearSubmitError::NotReady)?;
        let metadata = native
            .thumbnail_metadata
            .as_ref()
            .ok_or(MediaClearSubmitError::NotReady)?;
        if native.session.0 != expected.session_id
            || self.target.as_ref().and_then(|target| target.item()) != expected.item_id.as_ref()
            || metadata.source != expected.source
            || metadata.duration_ns != expected.duration_ns
            || metadata.video_ordinal != expected.video_ordinal
        {
            return Err(MediaClearSubmitError::StaleSource);
        }
        // The existing admission check is read-only: it checks actual paused
        // native/current Client state and every maintained pending-work barrier.
        self.prune_admission(player_cache::PruneRequest {
            target_payload_charge_bytes: u64::MAX,
            max_victims: 1,
            work_time: std::time::Duration::from_millis(1),
        })
        .map_err(|error| match error {
            player_jobs::PruneSubmitError::NotReady => MediaClearSubmitError::NotReady,
            player_jobs::PruneSubmitError::Busy => MediaClearSubmitError::Busy,
            player_jobs::PruneSubmitError::Closed => MediaClearSubmitError::Closed,
            player_jobs::PruneSubmitError::Invalid => MediaClearSubmitError::Invalid,
            player_jobs::PruneSubmitError::IdExhausted => MediaClearSubmitError::IdExhausted,
        })?;
        let fence = self
            .thumbnails
            .as_mut()
            .ok_or(MediaClearSubmitError::NotReady)?
            .request_current_media_clear(expected)?;
        // Only accepted requests revoke the existing UI handoff. The helper
        // uses the old finite window invalidation; it never starts native work.
        if self
            .processing_settings
            .last_idle
            .as_ref()
            .is_some_and(|(_, source, _)| source == &expected.source)
        {
            self.processing_settings.last_idle = None;
        }
        self.processing_settings
            .coordinator
            .clear_source(&expected.source);
        self.release_cancelled_processing();
        self.thumbnail_clear_all = true;
        self.thumbnail_clear_hover = true;
        self.invalidate_playlist_posters();
        if let Some(reason) = self.thumbnails.as_ref().and_then(|bridge| bridge.failure()) {
            self.thumbnail_error = Some(reason.to_owned());
        }
        Ok(fence)
    }
}
