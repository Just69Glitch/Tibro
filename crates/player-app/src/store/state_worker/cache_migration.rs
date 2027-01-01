//! Exact bounded destination preparation and durable decision on the Store owner.
use super::{
    CacheLocationSettings, Inbox, PersistenceSubmitError, PersistenceWorker, Request, Shared,
};
use player_cache::{CacheOptions, RootAttestation};
use player_core::jobs::CancelDisposition;
use player_jobs::VerifiedMigrationCopy;
use player_state::{Error, Store};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub(crate) struct CacheMigrationKey {
    owner: Arc<()>,
    ticket: u64,
}
impl PartialEq for CacheMigrationKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner) && self.ticket == other.ticket
    }
}
impl Eq for CacheMigrationKey {}
pub(crate) struct CacheMigrationPlan {
    pub parent: PathBuf,
    pub scratch: PathBuf,
    pub initial_source: Option<PathBuf>,
    pub source: Arc<RootAttestation>,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct CacheMigrationEffects {
    pub preparation_started: bool,
    pub parent_ready_observed: bool,
}
#[derive(Clone)]
pub(crate) enum CacheMigrationPreparationResult {
    Prepared {
        options: CacheOptions,
        desired: CacheLocationSettings,
    },
    Unavailable,
    Cancelled,
}
#[derive(Clone)]
pub(crate) struct CacheMigrationPreparationReceipt {
    pub key: CacheMigrationKey,
    pub result: CacheMigrationPreparationResult,
    pub effects: CacheMigrationEffects,
    pub cancellation_observed: bool,
}
#[derive(Clone)]
pub(crate) enum CacheMigrationDecision {
    Committed {
        ticket: u64,
        settings: Arc<CacheLocationSettings>,
    },
    Pending {
        ticket: u64,
    },
    Rejected {
        ticket: u64,
    },
}
impl CacheMigrationDecision {
    pub(crate) fn ticket(&self) -> u64 {
        match self {
            Self::Committed { ticket, .. }
            | Self::Pending { ticket }
            | Self::Rejected { ticket } => *ticket,
        }
    }
}
#[derive(Clone)]
pub(crate) struct CacheMigrationDecisionReceipt {
    pub key: CacheMigrationKey,
    pub result: CacheMigrationDecision,
    pub cancellation_observed: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheMigrationClaim {
    Ready,
    Busy,
    Cancelled,
    Obsolete,
    Closed,
    AlreadyClaimed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Preparing,
    Prepared,
    CommitQueued,
    Decided,
    Claimed,
}
pub(super) struct Slot {
    key: CacheMigrationKey,
    phase: Phase,
    cancelled: bool,
    prepared: Option<Arc<CacheMigrationPreparationReceipt>>,
    preparation_taken: bool,
    decision: Option<Arc<CacheMigrationDecisionReceipt>>,
    decision_taken: bool,
}
pub(super) enum Command {
    Prepare {
        key: CacheMigrationKey,
        plan: CacheMigrationPlan,
    },
    Commit {
        key: CacheMigrationKey,
        ticket: u64,
    },
}

/// Source-bearing admissions and Close keep revoking through A's async exit.
/// A claimed decision permits starting A Close; B must recheck the same receipt.
pub(super) fn revoke_handoff(inbox: &mut Inbox) {
    if let Some(slot) = &mut inbox.cache_migration {
        slot.cancelled = true;
    }
}

impl PersistenceWorker {
    pub(crate) fn prepare_cache_migration(
        &self,
        ticket: u64,
        plan: CacheMigrationPlan,
    ) -> Result<CacheMigrationKey, PersistenceSubmitError> {
        if ticket == 0
            || !plan.parent.is_absolute()
            || !plan.scratch.is_absolute()
            || plan
                .initial_source
                .as_ref()
                .is_some_and(|p| !p.is_absolute())
            || crate::thumbnail_configuration::validate_path(&plan.parent).is_err()
            || crate::thumbnail_configuration::validate_path(&plan.scratch).is_err()
            || plan
                .initial_source
                .as_ref()
                .is_some_and(|path| crate::thumbnail_configuration::validate_path(path).is_err())
        {
            return Err(PersistenceSubmitError::Invalid);
        }
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closing.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if inbox.queue.len() >= 8 || inbox.cache_migration.is_some() {
            return Err(PersistenceSubmitError::Busy);
        }
        let key = CacheMigrationKey {
            owner: Arc::new(()),
            ticket,
        };
        inbox.cache_migration = Some(Slot {
            key: key.clone(),
            phase: Phase::Queued,
            cancelled: false,
            prepared: None,
            preparation_taken: false,
            decision: None,
            decision_taken: false,
        });
        inbox
            .queue
            .push_back(Request::CacheMigration(Command::Prepare {
                key: key.clone(),
                plan,
            }));
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(key)
    }
    pub(crate) fn take_cache_migration_preparation(
        &self,
        key: &CacheMigrationKey,
    ) -> Option<Arc<CacheMigrationPreparationReceipt>> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let slot = inbox
            .cache_migration
            .as_mut()
            .filter(|slot| slot.key == *key)?;
        if slot.preparation_taken {
            return None;
        }
        let result = slot.prepared.as_ref()?;
        if result.key != *key {
            return None;
        }
        let result = result.clone();
        slot.preparation_taken = true;
        Some(result)
    }
    pub(crate) fn commit_cache_migration(
        &self,
        key: &CacheMigrationKey,
        prepared: &Arc<CacheMigrationPreparationReceipt>,
        ticket: u64,
        proof: &VerifiedMigrationCopy,
    ) -> Result<(), PersistenceSubmitError> {
        if ticket == 0 || ticket <= key.ticket {
            return Err(PersistenceSubmitError::Invalid);
        }
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closing.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if inbox.queue.len() >= 8 {
            return Err(PersistenceSubmitError::Busy);
        }
        let Some(slot) = inbox
            .cache_migration
            .as_mut()
            .filter(|slot| slot.key == *key)
        else {
            return Err(PersistenceSubmitError::Invalid);
        };
        if prepared.key != *key
            || slot.phase != Phase::Prepared
            || slot.cancelled
            || !slot.preparation_taken
            || !slot
                .prepared
                .as_ref()
                .is_some_and(|stored| Arc::ptr_eq(stored, prepared))
        {
            return Err(PersistenceSubmitError::Invalid);
        }
        let CacheMigrationPreparationResult::Prepared { options, .. } = &prepared.result else {
            return Err(PersistenceSubmitError::Invalid);
        };
        if proof.destination().canonical_parent() != options.parent {
            return Err(PersistenceSubmitError::Invalid);
        }
        let status = self.shared.status.lock().unwrap();
        if status.cache_location_settings.settings.is_none()
            || status.cache_location_settings.revision >= ticket
        {
            return Err(PersistenceSubmitError::Invalid);
        }
        drop(status);
        slot.phase = Phase::CommitQueued;
        // This is an accepted location write, but it must not revoke its own
        // migration authority. All later ordinary writes still revoke it.
        super::cache_startup::cancel_unactivated(&mut inbox);

        inbox
            .queue
            .push_back(Request::CacheMigration(Command::Commit {
                key: key.clone(),
                ticket,
            }));
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(())
    }
    pub(crate) fn take_cache_migration_decision(
        &self,
        key: &CacheMigrationKey,
    ) -> Option<Arc<CacheMigrationDecisionReceipt>> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let slot = inbox
            .cache_migration
            .as_mut()
            .filter(|slot| slot.key == *key)?;
        if slot.decision_taken {
            return None;
        }
        let receipt = slot.decision.as_ref()?;
        if receipt.key != *key {
            return None;
        }
        let receipt = receipt.clone();
        slot.decision_taken = true;
        Some(receipt)
    }
    pub(crate) fn cancel_cache_migration(&self, key: &CacheMigrationKey) -> CancelDisposition {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let Some(slot) = inbox
            .cache_migration
            .as_mut()
            .filter(|slot| slot.key == *key)
        else {
            return CancelDisposition::Unknown;
        };
        if slot.cancelled {
            return CancelDisposition::AlreadyRequested;
        }
        if slot.phase == Phase::Decided
            && !matches!(
                slot.decision.as_deref().map(|r| &r.result),
                Some(CacheMigrationDecision::Committed { .. })
            )
        {
            return CancelDisposition::Terminal;
        }
        slot.cancelled = true;
        drop(inbox);
        self.shared.wake.notify_one();
        CancelDisposition::Accepted
    }
    pub(crate) fn try_claim_cache_migration_handoff(
        &self,
        key: &CacheMigrationKey,
        receipt: &Arc<CacheMigrationDecisionReceipt>,
    ) -> CacheMigrationClaim {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let closing = inbox.closing.is_some();
        let Some(slot) = inbox
            .cache_migration
            .as_mut()
            .filter(|slot| slot.key == *key)
        else {
            return CacheMigrationClaim::Obsolete;
        };
        if matches!(
            slot.phase,
            Phase::Queued | Phase::Preparing | Phase::Prepared | Phase::CommitQueued
        ) {
            return if closing {
                CacheMigrationClaim::Closed
            } else {
                CacheMigrationClaim::Busy
            };
        }
        if !slot
            .decision
            .as_ref()
            .is_some_and(|stored| Arc::ptr_eq(stored, receipt))
        {
            return CacheMigrationClaim::Obsolete;
        }
        if receipt.key != *key
            || !slot.decision_taken
            || !matches!(receipt.result, CacheMigrationDecision::Committed { .. })
        {
            return CacheMigrationClaim::Obsolete;
        }
        if closing {
            return CacheMigrationClaim::Closed;
        }
        if slot.cancelled {
            return CacheMigrationClaim::Cancelled;
        }
        if slot.phase == Phase::Claimed {
            return CacheMigrationClaim::AlreadyClaimed;
        }
        slot.phase = Phase::Claimed;
        CacheMigrationClaim::Ready
    }
}

fn revoked(shared: &Shared, key: &CacheMigrationKey) -> bool {
    let inbox = shared.inbox.lock().unwrap();
    inbox.closing.is_some()
        || inbox
            .cache_migration
            .as_ref()
            .is_none_or(|slot| slot.key != *key || slot.cancelled)
}
fn prepare(
    shared: &Shared,
    store: Option<&Store>,
    directory: &Path,
    retained: bool,
    key: &CacheMigrationKey,
    plan: CacheMigrationPlan,
    effects: &mut CacheMigrationEffects,
) -> CacheMigrationPreparationResult {
    use CacheMigrationPreparationResult::{Cancelled, Prepared, Unavailable};
    if revoked(shared, key) {
        return Cancelled;
    }
    let Some(store) = store else {
        return Unavailable;
    };
    if retained {
        return Unavailable;
    }
    let desired = CacheLocationSettings {
        parent_override: plan.parent.to_str().map(str::to_owned),
    };
    if desired.parent_override.is_none() || desired.validate().is_err() {
        return Unavailable;
    }
    let safe = |parent: &Path| {
        store
            .check_cache_destination(parent, plan.initial_source.as_deref())
            .is_ok()
            && store
                .check_cache_destination(parent, Some(&plan.scratch))
                .is_ok()
            && store
                .check_cache_destination(parent, Some(plan.source.owned_root()))
                .is_ok()
    };
    if !safe(&plan.parent) {
        return Unavailable;
    }
    if revoked(shared, key) {
        return Cancelled;
    }
    effects.preparation_started = true;
    let prepared =
        crate::thumbnail_configuration::prepare_cache(&plan.parent, directory, &plan.scratch);
    effects.parent_ready_observed = prepared.is_ok();
    let Ok(mut options) = prepared else {
        return Unavailable;
    };
    if !safe(&options.parent) {
        return Unavailable;
    }
    // Protect A on the actual subsequent Background open as well as here.
    options
        .protected_roots
        .push(plan.source.owned_root().to_owned());
    Prepared { options, desired }
}
pub(super) fn prepare_command(
    shared: &Shared,
    store: Option<&Store>,
    directory: &Path,
    retained: bool,
    key: CacheMigrationKey,
    plan: CacheMigrationPlan,
) {
    {
        let mut inbox = shared.inbox.lock().unwrap();
        let Some(slot) = inbox
            .cache_migration
            .as_mut()
            .filter(|slot| slot.key == key)
        else {
            return;
        };
        slot.phase = Phase::Preparing;
    }
    let mut effects = CacheMigrationEffects::default();
    let result = prepare(shared, store, directory, retained, &key, plan, &mut effects);
    let mut inbox = shared.inbox.lock().unwrap();
    let closing = inbox.closing.is_some();
    if let Some(slot) = inbox
        .cache_migration
        .as_mut()
        .filter(|slot| slot.key == key)
    {
        slot.prepared = Some(Arc::new(CacheMigrationPreparationReceipt {
            key,
            result,
            effects,
            cancellation_observed: closing || slot.cancelled,
        }));
        slot.phase = Phase::Prepared;
    }
}
pub(super) fn commit_command(
    shared: &Shared,
    store: Option<&mut Store>,
    waiting: &mut super::Waiting<Arc<CacheLocationSettings>>,
    key: CacheMigrationKey,
    ticket: u64,
) {
    let value = {
        let inbox = shared.inbox.lock().unwrap();
        let Some(slot) = inbox
            .cache_migration
            .as_ref()
            .filter(|slot| slot.key == key && slot.phase == Phase::CommitQueued)
        else {
            return;
        };
        let CacheMigrationPreparationResult::Prepared { desired, .. } =
            &slot.prepared.as_ref().expect("accepted preparation").result
        else {
            return;
        };
        Arc::new(desired.clone())
    };
    // Admission accepted the desired write. Cancellation revokes handoff only;
    // it cannot silently skip this write or roll back an accepted preference.
    let desired = super::Desired {
        ticket,
        value: value.clone(),
    };
    let result = super::family::save(shared, store, waiting, desired, false);
    let decision = match &result {
        Ok(()) => CacheMigrationDecision::Committed {
            ticket,
            settings: value,
        },
        Err(Error::Io(_)) => CacheMigrationDecision::Pending { ticket },
        Err(_) => CacheMigrationDecision::Rejected { ticket },
    };
    let mut inbox = shared.inbox.lock().unwrap();
    let closing = inbox.closing.is_some();
    if let Some(slot) = inbox
        .cache_migration
        .as_mut()
        .filter(|slot| slot.key == key)
    {
        slot.decision = Some(Arc::new(CacheMigrationDecisionReceipt {
            key,
            result: decision,
            cancellation_observed: closing || slot.cancelled,
        }));
        slot.phase = Phase::Decided;
    }
}

impl PersistenceWorker {
    /// Release only this exact settled lifecycle; pending location writes keep
    /// their original family ownership and are never rolled back here.
    pub(crate) fn release_cache_migration(&self, key: &CacheMigrationKey) -> bool {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let Some(slot) = inbox
            .cache_migration
            .as_ref()
            .filter(|slot| slot.key == *key)
        else {
            return false;
        };
        if matches!(
            slot.phase,
            Phase::Queued | Phase::Preparing | Phase::CommitQueued
        ) || !slot.preparation_taken
            || slot.decision.is_some() && !slot.decision_taken
        {
            return false;
        }
        if slot.phase == Phase::Prepared && !slot.cancelled {
            return false;
        }
        let old = inbox.cache_migration.take();
        drop(inbox);
        drop(old);
        self.shared.wake.notify_one();
        true
    }
}
