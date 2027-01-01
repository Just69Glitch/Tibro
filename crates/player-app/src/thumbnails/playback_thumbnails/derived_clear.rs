//! Explicit derived clearing uses the same Client fence and finite handoff.
use super::*;
use player_cache::ClearScope;
use player_core::jobs::CancelDisposition;
use player_thumbnails::client::MediaClearSubmitError;
impl PlaybackThumbnails {
    pub fn request_derived_cache_clear(
        &mut self,
        scope: ClearScope,
    ) -> Result<u64, MediaClearSubmitError> {
        if let ClearScope::Media(source) = &scope {
            let current = self
                .binding
                .as_deref()
                .ok_or(MediaClearSubmitError::NotReady)?
                .clone();
            if current.source != *source {
                return Err(MediaClearSubmitError::StaleSource);
            }
            return self.request_current_media_clear(&current);
        }
        if self.closing || self.failure.is_some() {
            return Err(MediaClearSubmitError::Closed);
        }
        let authority = self
            .authority
            .checked_add(1)
            .ok_or(MediaClearSubmitError::IdExhausted)?;
        let fence = self.client.request_derived_cache_clear(scope)?;
        // Acceptance survives later subordinate failure; never retract a fence.
        self.media_clear = Some(fence);
        self.authority = authority;
        self.policy.clear();
        let budget = self
            .client
            .set_page_budget(SpeculativePageBudget::Admissions(0));
        let _ = self.checked(budget);
        Ok(fence)
    }
    pub fn cancel_derived_cache_clear(&self, fence: u64) -> CancelDisposition {
        if self.media_clear != Some(fence) {
            return CancelDisposition::Unknown;
        }
        self.client.cancel_derived_cache_clear(fence)
    }
}
