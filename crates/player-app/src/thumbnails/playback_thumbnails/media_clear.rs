//! Explicit clear authorized by the complete captured current binding.
use super::{PlaybackThumbnails, ThumbnailBinding};
use player_core::jobs::CancelDisposition;
use player_thumbnails::client::MediaClearSubmitError;

impl PlaybackThumbnails {
    pub fn request_current_media_clear(
        &mut self,
        expected: &ThumbnailBinding,
    ) -> Result<u64, MediaClearSubmitError> {
        self.request_current_media_clear_inner(expected)
    }
    fn request_current_media_clear_inner(
        &mut self,
        expected: &ThumbnailBinding,
    ) -> Result<u64, MediaClearSubmitError> {
        // Validate without changing display, budgets or Client authority. In
        // particular, never recapture the source identity on this caller path.
        let source = std::path::Path::new(&expected.source.canonical_path);
        if !super::valid_absolute_path(source)
            || expected.source.canonical_path.len() > 4096
            || expected.source.canonical_path.contains('\0')
            || super::source_under_parent(source, &self.cache_parent)
            || expected.duration_ns == 0
            || expected.duration_ns > i64::MAX as u64
            || expected.video_ordinal >= 128
            || expected.entry_id == 0
            || expected
                .item_id
                .as_ref()
                .is_some_and(|id| id.0.len() > 4096 || id.0.contains('\0'))
        {
            return Err(MediaClearSubmitError::Invalid);
        }
        if self.closing || self.failure.is_some() {
            return Err(MediaClearSubmitError::Closed);
        }
        let current = self
            .binding
            .as_deref()
            .ok_or(MediaClearSubmitError::NotReady)?;
        if current != expected {
            return Err(MediaClearSubmitError::StaleSource);
        }
        if !self.display_enabled {
            return Err(MediaClearSubmitError::NotReady);
        }
        let authority = self
            .authority
            .checked_add(1)
            .ok_or(MediaClearSubmitError::IdExhausted)?;
        let fence = self.client.request_media_clear(expected.source.clone())?;
        // Acceptance is irrevocable caller truth. Retain cancellation authority
        // before any subordinate action can fail or trigger normal teardown.
        self.media_clear = Some(fence);
        self.authority = authority;
        self.policy.clear();

        let budget = self
            .client
            .set_page_budget(super::SpeculativePageBudget::Admissions(0));
        let _ = self.checked(budget);
        Ok(fence)
    }
    pub fn cancel_media_clear(&self, fence: u64) -> CancelDisposition {
        if self.media_clear != Some(fence) {
            return CancelDisposition::Unknown;
        }
        self.client.cancel_media_clear(fence)
    }
    pub(super) fn cancel_optional_media_clear(&self) {
        if let Some(fence) = self.media_clear {
            let _ = self.cancel_media_clear(fence);
        }
    }
}
