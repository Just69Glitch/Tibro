//! Physical cleanup is restricted to one exact already-retired owned row.
use crate::{ArtifactId, Cache, CacheError, CacheKey, CleanupReport, ErrorCode, Stage};
use std::sync::atomic::AtomicBool;
impl Cache {
    pub fn cleanup_retired_exact_if_current(
        &mut self,
        key: &CacheKey,
        artifact: ArtifactId,
        expected_epoch: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<CleanupReport>, CacheError> {
        if self.closed {
            return Err(crate::artifact::err(ErrorCode::Closed, Stage::Maintenance));
        }
        if self.poisoned {
            return Err(crate::artifact::err(ErrorCode::Corrupt, Stage::Maintenance));
        }
        if self.epoch() != expected_epoch {
            return Err(crate::artifact::err(
                ErrorCode::StaleTicket,
                Stage::Maintenance,
            ));
        }
        let matches = self.index["entries"]
            .as_array()
            .expect("validated")
            .iter()
            .any(|row| {
                row["state"] == "retired"
                    && crate::artifact::id(row) == artifact.0
                    && crate::artifact::row_key(row, key)
            });
        if !matches {
            return Ok(None);
        }
        self.cleanup(1, cancelled, Some(artifact.0)).map(Some)
    }
}
