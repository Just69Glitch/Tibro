//! Exact expiry control interface on the maintained thumbnail owner.
use super::PlaybackThumbnails;
use player_cache::ExpiryRequest;
use player_core::jobs::CancelDisposition;
use player_jobs::{CacheControlStatus, ExpiryId, ExpiryResult, ExpirySubmitError};
use std::sync::Arc;

impl PlaybackThumbnails {
    pub(crate) fn cache_owner_token(&self) -> &Arc<()> {
        &self.cache_owner
    }
    pub fn request_expiry(
        &mut self,
        request: ExpiryRequest,
    ) -> Result<ExpiryId, ExpirySubmitError> {
        if self.closing {
            return Err(ExpirySubmitError::Closed);
        }
        if self.expiry.is_some() || self.prune.is_some() {
            return Err(ExpirySubmitError::Busy);
        }
        let id = self.client.request_expiry(request)?;
        self.expiry = Some(id);
        Ok(id)
    }
    pub fn expiry_status(&self, id: ExpiryId) -> Option<CacheControlStatus> {
        self.expiry.filter(|own| *own == id)?;
        self.client.expiry_status(id)
    }
    pub fn cancel_expiry(&self, id: ExpiryId) -> CancelDisposition {
        if self.expiry != Some(id) {
            return CancelDisposition::Unknown;
        }
        self.client.cancel_expiry(id)
    }
    pub fn take_expiry_result(&mut self, id: ExpiryId) -> Option<ExpiryResult> {
        self.expiry.filter(|own| *own == id)?;
        let result = self.client.take_expiry_result(id)?;
        self.expiry = None;
        Some(result)
    }
    pub(super) fn cancel_optional_expiry(&self) {
        if let Some(id) = self.expiry {
            let _ = self.cancel_expiry(id);
        }
    }
}
