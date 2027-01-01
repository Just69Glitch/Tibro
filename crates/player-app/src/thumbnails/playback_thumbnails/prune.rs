//! Explicit optional prune work on the existing maintained Client.
use super::PlaybackThumbnails;
use player_cache::PruneRequest;
use player_core::jobs::CancelDisposition;
use player_jobs::{CacheControlStatus, PruneId, PruneResult, PruneSubmitError};

impl PlaybackThumbnails {
    pub fn request_prune(&mut self, request: PruneRequest) -> Result<PruneId, PruneSubmitError> {
        if self.closing {
            return Err(PruneSubmitError::Closed);
        }
        if self.prune.is_some() {
            return Err(PruneSubmitError::Busy);
        }
        let id = self.client.request_prune(request)?;
        self.prune = Some(id);
        Ok(id)
    }
    pub fn cancel_prune(&self, id: PruneId) -> CancelDisposition {
        if self.prune != Some(id) {
            return CancelDisposition::Unknown;
        }
        self.client.cancel_prune(id)
    }
    pub fn prune_status(&self, id: PruneId) -> Option<CacheControlStatus> {
        if self.prune != Some(id) {
            return None;
        }
        self.client.prune_status(id)
    }
    pub fn take_prune_result(&mut self, id: PruneId) -> Option<PruneResult> {
        if self.prune != Some(id) {
            return None;
        }
        let result = self.client.take_prune_result(id)?;
        self.prune = None;
        Some(result)
    }
    pub(super) fn cancel_optional_prune(&self) {
        if let Some(id) = self.prune {
            let _ = self.cancel_prune(id);
        }
    }
}
