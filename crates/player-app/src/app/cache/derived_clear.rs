//! Captured-current Media or explicit category/all admission on existing owners.
use super::*;
use player_cache::{Category, ClearScope};
use player_core::jobs::CancelDisposition;
use player_thumbnails::client::MediaClearSubmitError;
impl State {
    pub(in crate::app) fn request_derived_cache_clear(
        &mut self,
        scope: ClearScope,
    ) -> Result<u64, MediaClearSubmitError> {
        if self.shutdown {
            return Err(MediaClearSubmitError::Closed);
        }
        if let ClearScope::Media(source) = &scope {
            let current = self
                .thumbnails
                .as_ref()
                .and_then(|b| b.binding())
                .cloned()
                .ok_or(MediaClearSubmitError::NotReady)?;
            if current.source != *source {
                return Err(MediaClearSubmitError::StaleSource);
            }
            return self.request_current_media_clear(&current);
        }
        self.prune_idle_admission().map_err(|e| match e {
            player_jobs::PruneSubmitError::NotReady => MediaClearSubmitError::NotReady,
            player_jobs::PruneSubmitError::Busy => MediaClearSubmitError::Busy,
            player_jobs::PruneSubmitError::Closed => MediaClearSubmitError::Closed,
            player_jobs::PruneSubmitError::Invalid => MediaClearSubmitError::Invalid,
            player_jobs::PruneSubmitError::IdExhausted => MediaClearSubmitError::IdExhausted,
        })?;
        let preparations = matches!(
            &scope,
            ClearScope::All | ClearScope::Category(Category::Preparation)
        );
        let sources = match &scope {
            ClearScope::Sources(sources) => Some(sources.clone()),
            _ => None,
        };
        let fence = self
            .thumbnails
            .as_mut()
            .ok_or(MediaClearSubmitError::NotReady)?
            .request_derived_cache_clear(scope)?;
        if preparations {
            self.processing_settings.last_idle = None;
            self.processing_settings.coordinator.clear_preparations();
            self.release_cancelled_processing();
        }
        if let Some(sources) = sources {
            for source in &*sources {
                self.processing_settings.coordinator.clear_source(source);
            }
            if (self.processing_settings.last_idle.as_ref())
                .is_some_and(|(_, source, _)| sources.contains(source))
            {
                self.processing_settings.last_idle = None;
            }
            self.release_cancelled_processing();
        }
        // Revoke only finite thumbnail handoffs. Live prepared media and caption
        // runtimes own their existing resources; clearing cache does not reset them.
        self.thumbnail_clear_all = true;
        self.thumbnail_clear_hover = true;
        self.invalidate_playlist_posters();
        if let Some(reason) = self.thumbnails.as_ref().and_then(|b| b.failure()) {
            self.thumbnail_error = Some(reason.chars().take(192).collect());
        }
        Ok(fence)
    }
    pub(in crate::app) fn cancel_derived_cache_clear(&self, fence: u64) -> CancelDisposition {
        self.thumbnails
            .as_ref()
            .map_or(CancelDisposition::Unknown, |b| {
                b.cancel_derived_cache_clear(fence)
            })
    }
}
