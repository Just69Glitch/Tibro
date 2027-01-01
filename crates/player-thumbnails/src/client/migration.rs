//! Handoff controls stay on this Client's exact existing Background.
use super::*;
use player_cache::RootAttestation;
use player_jobs::{
    MigrationCopyId, MigrationCopyResult, MigrationCopySubmitError, MigrationRetirementId,
    MigrationRetirementReport, VerifiedMigrationCopy,
};

impl Client {
    pub fn request_migration_copy(
        &self,
        options: CacheOptions,
        existing: Option<RootAttestation>,
    ) -> Result<MigrationCopyId, MigrationCopySubmitError> {
        let mut gate = self.shared.lock();
        if gate.close_requested {
            return Err(MigrationCopySubmitError::Closed);
        }
        if gate.view.state != ClientState::Ready
            || gate.clear_pending
            || gate.migration.is_some()
            || gate.migration_retirement.is_some()
        {
            return Err(MigrationCopySubmitError::Busy);
        }
        let id = match existing {
            Some(root) => self.background.request_migration_copy(options, root),
            None => self.background.request_migration_copy_to_new(options),
        }?;
        gate.migration = Some((id, gate.fences.cache));
        drop(gate);
        self.shared.wake.notify_all();
        Ok(id)
    }
    pub fn take_migration_copy_result(&self, id: MigrationCopyId) -> Option<MigrationCopyResult> {
        let mut gate = self.shared.lock();
        if !gate.migration.is_some_and(|s| s.0 == id) {
            return None;
        }
        let result = self.background.take_migration_copy_result(id)?;
        if !matches!(&result, MigrationCopyResult::Verified(_)) {
            gate.migration = None
        }
        drop(gate);
        self.shared.wake.notify_all();
        Some(result)
    }
    pub fn migration_copy_is_current(
        &self,
        id: MigrationCopyId,
        proof: &VerifiedMigrationCopy,
    ) -> bool {
        let gate = self.shared.lock();
        !gate.close_requested
            && !gate.clear_pending
            && gate.view.state == ClientState::Ready
            && gate
                .migration
                .is_some_and(|s| s.0 == id && s.1 == gate.fences.cache)
            && self.background.migration_copy_is_current(id, proof)
    }
    pub fn cancel_migration_copy(&self, id: MigrationCopyId) {
        self.background.cancel_migration_copy(id);
        self.shared.wake.notify_all();
    }
    pub fn resume_after_migration_copy(
        &self,
        id: MigrationCopyId,
    ) -> Result<(), MigrationCopySubmitError> {
        let mut gate = self.shared.lock();
        if !gate.migration.is_some_and(|s| s.0 == id) {
            return Err(MigrationCopySubmitError::Stale);
        }
        self.background.resume_after_migration_copy(id)?;
        gate.migration = None;
        drop(gate);
        self.shared.wake.notify_all();
        Ok(())
    }
    pub fn request_migration_source_retirement(
        &self,
    ) -> Result<MigrationRetirementId, MigrationCopySubmitError> {
        let mut gate = self.shared.lock();
        if gate.close_requested {
            return Err(MigrationCopySubmitError::Closed);
        }
        if gate.clear_pending || gate.migration.is_some() || gate.migration_retirement.is_some() {
            return Err(MigrationCopySubmitError::Busy);
        }
        if gate.view.state != ClientState::Ready {
            return Err(MigrationCopySubmitError::NotReady);
        }
        let id = self.background.request_migration_source_retirement()?;
        // This brackets only conflicting control admission. B producer work and
        // indexed reads retain their ordinary eligibility during source cleanup.
        gate.migration_retirement = Some(id);
        drop(gate);
        self.shared.wake.notify_all();
        Ok(id)
    }
    pub fn take_migration_source_retirement(
        &self,
        id: MigrationRetirementId,
    ) -> Option<MigrationRetirementReport> {
        let mut gate = self.shared.lock();
        if gate.migration_retirement != Some(id) {
            return None;
        }
        let report = self.background.take_migration_source_retirement(id)?;
        gate.migration_retirement = None;
        drop(gate);
        self.shared.wake.notify_all();
        Some(report)
    }
    pub fn start_verified_migration(
        options: CacheOptions,
        entries: Vec<Entry>,
        proof: VerifiedMigrationCopy,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_verification(
            options,
            entries,
            SpeculativePageBudget::Admissions(0),
            true,
            StartupVerification {
                expected: None,
                verification: Some(proof),
            },
        )
    }
}
