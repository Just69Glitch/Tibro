//! The bridge retains its normal policy/ownership path across a cache handoff.
use super::*;
use player_jobs::{
    MigrationCopyId, MigrationCopyResult, MigrationCopySubmitError, MigrationRetirementId,
    MigrationRetirementReport, VerifiedMigrationCopy,
};
impl PlaybackThumbnails {
    pub(crate) fn start_verified_migration(
        options: CacheOptions,
        mode: PlaybackThumbnailMode,
        proof: VerifiedMigrationCopy,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_verification(options, mode, true, Some(proof))
    }
    pub(crate) fn migration_mode(&self) -> PlaybackThumbnailMode {
        self.policy.mode
    }
    pub(crate) fn request_migration_copy(
        &self,
        options: CacheOptions,
        existing: Option<player_cache::RootAttestation>,
    ) -> Result<MigrationCopyId, MigrationCopySubmitError> {
        if self.closing || self.failure.is_some() {
            return Err(MigrationCopySubmitError::Closed);
        }
        self.client.request_migration_copy(options, existing)
    }
    pub(crate) fn take_migration_copy_result(
        &self,
        id: MigrationCopyId,
    ) -> Option<MigrationCopyResult> {
        self.client.take_migration_copy_result(id)
    }
    pub(crate) fn migration_copy_is_current(
        &self,
        id: MigrationCopyId,
        proof: &VerifiedMigrationCopy,
    ) -> bool {
        !self.closing && self.failure.is_none() && self.client.migration_copy_is_current(id, proof)
    }
    pub(crate) fn cancel_migration_copy(&self, id: MigrationCopyId) {
        self.client.cancel_migration_copy(id)
    }
    pub(crate) fn resume_after_migration_copy(
        &self,
        id: MigrationCopyId,
    ) -> Result<(), MigrationCopySubmitError> {
        self.client.resume_after_migration_copy(id)
    }
    pub(crate) fn request_migration_source_retirement(
        &self,
    ) -> Result<MigrationRetirementId, MigrationCopySubmitError> {
        self.client.request_migration_source_retirement()
    }
    pub(crate) fn take_migration_source_retirement(
        &self,
        id: MigrationRetirementId,
    ) -> Option<MigrationRetirementReport> {
        self.client.take_migration_source_retirement(id)
    }
}
