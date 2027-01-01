//! Retire only the precise cache product which a consumer found invalid.
use crate::{ArtifactId, Cache, CacheError, CacheKey};

impl Cache {
    pub fn retire_ready_if_current(
        &mut self,
        key: &CacheKey,
        id: ArtifactId,
        expected_epoch: u64,
    ) -> Result<bool, CacheError> {
        use crate::{ErrorCode, Stage};
        if self.closed {
            return Err(crate::artifact::err(ErrorCode::Closed, Stage::Maintenance));
        }
        if self.poisoned {
            return Err(crate::artifact::err(ErrorCode::Corrupt, Stage::Maintenance));
        }
        if self.epoch() != expected_epoch {
            return Ok(false);
        }
        let Some(index) = self.index["entries"]
            .as_array()
            .expect("validated")
            .iter()
            .position(|row| {
                row["state"] == "ready"
                    && crate::artifact::id(row) == id.0
                    && crate::artifact::row_key(row, key)
            })
        else {
            return Ok(false);
        };
        self.recheck()?;
        let mut next = self.index.clone();
        next["entries"][index]["state"] = "retired".into();
        self.persist(next)?;
        // Keep physical bytes charged and any existing readers alive. Existing
        // maintenance/Close owns unlinking and truthful partial-failure reports.
        Ok(true)
    }
}

mod exact_cleanup;
