//! Exact initialized-owner observation, without preparation or filesystem work.
use super::PlaybackThumbnails;
use player_thumbnails::client::CachePathsUnavailable;
use std::sync::Arc;

impl PlaybackThumbnails {
    pub(crate) fn inspect_root_attestation(
        &self,
    ) -> Result<Arc<player_cache::RootAttestation>, CachePathsUnavailable> {
        if self.closing {
            return Err(CachePathsUnavailable::ClosingOrClosed);
        }
        if self.failure.is_some() {
            return Err(CachePathsUnavailable::Failed);
        }
        self.client.inspect_root_attestation()
    }
}
