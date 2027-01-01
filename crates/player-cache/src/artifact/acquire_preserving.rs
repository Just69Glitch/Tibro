//! Exact owned Ready acquisition without ordinary lookup's recovery mutations.
use super::*;

impl Cache {
    /// Acquire only the indexed Ready key/id at the current root epoch.
    /// Invalid/missing payloads return unavailable/error without retiring rows,
    /// persisting metadata or unlinking bytes. Successful reads add only the
    /// existing bounded immutable lease accounting.
    pub fn acquire_exact_preserving(
        &mut self,
        key: &CacheKey,
        expected_id: ArtifactId,
        expected_epoch: u64,
    ) -> Result<Option<ReadLease>, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Lookup));
        }
        if self.poisoned {
            return Err(err(ErrorCode::Corrupt, Stage::Lookup));
        }
        if self.epoch() != expected_epoch {
            return Err(err(ErrorCode::StaleTicket, Stage::Lookup));
        }
        let Some(index) = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .position(|row| {
                row["state"] == "ready" && id(row) == expected_id.0 && row_key(row, key)
            })
        else {
            return Ok(None);
        };
        // A foreign key never causes a source/path probe. All checks below are
        // for the exact existing indexed product and use the established reader.
        freshness(key, Stage::Lookup)?;
        self.validate_source_path(key)?;
        self.recheck()?;
        self.reader(index, Stage::Lookup).map(Some)
    }
}
