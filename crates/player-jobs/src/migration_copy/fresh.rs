//! Explicit destination initialization on the existing source I/O owner.
use super::*;

impl Background {
    pub fn request_migration_copy_to_new(
        &self,
        destination: CacheOptions,
    ) -> Result<MigrationCopyId, MigrationCopySubmitError> {
        admit_target(self, destination, None)
    }
}
