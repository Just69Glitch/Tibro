use super::{Inbox, PersistenceSubmitError, PersistenceWorker, Request, Shared};
use crate::{
    playback_thumbnails::PlaybackThumbnailMode,
    thumbnail_configuration::{
        CacheLocationProvenance, CacheSelectionUnavailable, CacheStartupPlan, prepare_cache,
        resolve_startup_parent,
    },
};
use player_cache::CacheOptions;
use player_core::jobs::CancelDisposition;
use player_state::Store;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct CacheStartupKey {
    owner: Arc<()>,
    ticket: u64,
}
impl PartialEq for CacheStartupKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner) && self.ticket == other.ticket
    }
}
impl Eq for CacheStartupKey {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheStartupEffects {
    pub preparation_started: bool,
    pub parent_ready_observed: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheStartupUnavailable {
    StoreUnavailable,
    StorePending,
    Selection(CacheSelectionUnavailable),
    UnsafeDestination,
    ParentPreparationFailed,
    ObsoleteAuthority,
}
pub(crate) struct PreparedCacheStartup {
    pub options: CacheOptions,
    pub mode: PlaybackThumbnailMode,
    pub provenance: CacheLocationProvenance,
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
    pub settings_revision: Option<u64>,
}
pub(crate) enum CacheStartupResult {
    Prepared(PreparedCacheStartup),
    Unavailable(CacheStartupUnavailable),
    Cancelled,
}
pub(crate) struct CacheStartupReceipt {
    pub key: CacheStartupKey,
    pub result: CacheStartupResult,
    pub effects: CacheStartupEffects,
    pub cancellation_observed: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheStartupClaim {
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
    Running,
    Terminal,
    Activated,
}

pub(super) struct StartupSlot {
    key: CacheStartupKey,
    phase: Phase,
    cancelled: bool,
    receipt: Option<Arc<CacheStartupReceipt>>,
    taken: bool,
}

fn terminal_prepared(slot: &StartupSlot) -> bool {
    slot.phase == Phase::Terminal
        && slot
            .receipt
            .as_ref()
            .is_some_and(|receipt| matches!(&receipt.result, CacheStartupResult::Prepared(_)))
}

/// Called only while holding the same Inbox gate as successful admission/Close.
pub(super) fn cancel_unactivated(inbox: &mut Inbox) {
    if let Some(slot) = &mut inbox.cache_startup
        && (matches!(slot.phase, Phase::Queued | Phase::Running) || terminal_prepared(slot))
    {
        slot.cancelled = true;
    }
}

impl PersistenceWorker {
    pub(crate) fn request_cache_startup(
        &self,
        ticket: u64,
        plan: CacheStartupPlan,
    ) -> Result<CacheStartupKey, PersistenceSubmitError> {
        if ticket == 0 {
            return Err(PersistenceSubmitError::Invalid);
        }
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closing.is_some() {
            return Err(PersistenceSubmitError::Closed);
        }
        if inbox.queue.len() >= 8 {
            return Err(PersistenceSubmitError::Busy);
        }
        if inbox.cache_startup.is_some() {
            return Err(PersistenceSubmitError::Invalid);
        }
        let key = CacheStartupKey {
            owner: Arc::new(()),
            ticket,
        };
        inbox.cache_startup = Some(StartupSlot {
            key: key.clone(),
            phase: Phase::Queued,
            cancelled: false,
            receipt: None,
            taken: false,
        });
        inbox.queue.push_back(Request::CacheStartup {
            key: key.clone(),
            plan,
        });
        self.shared.wake.notify_one();
        Ok(key)
    }

    pub(crate) fn cancel_cache_startup(&self, key: &CacheStartupKey) -> CancelDisposition {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let Some(slot) = inbox.cache_startup.as_mut().filter(|slot| slot.key == *key) else {
            return CancelDisposition::Unknown;
        };
        if slot.phase == Phase::Activated {
            return CancelDisposition::TooLate;
        }
        if slot.phase == Phase::Terminal && !terminal_prepared(slot) {
            return CancelDisposition::Terminal;
        }
        if slot.cancelled {
            return CancelDisposition::AlreadyRequested;
        }
        slot.cancelled = true;
        self.shared.wake.notify_one();
        CancelDisposition::Accepted
    }

    pub(crate) fn take_cache_startup_result(
        &self,
        key: &CacheStartupKey,
    ) -> Option<Arc<CacheStartupReceipt>> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let slot = inbox
            .cache_startup
            .as_mut()
            .filter(|slot| slot.key == *key)?;
        if slot.taken {
            return None;
        }
        let receipt = slot.receipt.as_ref()?.clone();
        slot.taken = true;
        Some(receipt)
    }

    pub(crate) fn try_claim_cache_startup_activation(
        &self,
        key: &CacheStartupKey,
        receipt: &Arc<CacheStartupReceipt>,
    ) -> CacheStartupClaim {
        let mut inbox = self.shared.inbox.lock().unwrap();
        let closing = inbox.closing.is_some();
        let Some(slot) = inbox.cache_startup.as_mut().filter(|slot| slot.key == *key) else {
            return CacheStartupClaim::Obsolete;
        };
        if matches!(slot.phase, Phase::Queued | Phase::Running) {
            return if closing {
                CacheStartupClaim::Closed
            } else {
                CacheStartupClaim::Busy
            };
        }
        if !slot
            .receipt
            .as_ref()
            .is_some_and(|stored| Arc::ptr_eq(stored, receipt))
        {
            return CacheStartupClaim::Obsolete;
        }
        if slot.phase == Phase::Activated {
            return CacheStartupClaim::AlreadyClaimed;
        }
        if !terminal_prepared(slot) {
            return CacheStartupClaim::Obsolete;
        }
        if closing {
            return CacheStartupClaim::Closed;
        }
        if slot.cancelled {
            return CacheStartupClaim::Cancelled;
        }
        slot.phase = Phase::Activated;
        CacheStartupClaim::Ready
    }
}

fn revoked(shared: &Shared, key: &CacheStartupKey) -> bool {
    let inbox = shared.inbox.lock().unwrap();
    inbox.closing.is_some()
        || inbox
            .cache_startup
            .as_ref()
            .is_none_or(|slot| slot.key != *key || slot.cancelled)
}

fn finish(
    shared: &Shared,
    key: CacheStartupKey,
    result: CacheStartupResult,
    effects: CacheStartupEffects,
) {
    let mut inbox = shared.inbox.lock().unwrap();
    let closing = inbox.closing.is_some();
    if let Some(slot) = inbox.cache_startup.as_mut().filter(|slot| slot.key == key) {
        let cancellation_observed = closing || slot.cancelled;
        slot.receipt = Some(Arc::new(CacheStartupReceipt {
            key,
            result,
            effects,
            cancellation_observed,
        }));
        slot.phase = Phase::Terminal;
    }
}

pub(super) fn run_command(
    shared: &Shared,
    store: Option<&Store>,
    directory: &Path,
    retained: bool,
    key: CacheStartupKey,
    plan: CacheStartupPlan,
) {
    {
        let mut inbox = shared.inbox.lock().unwrap();
        if let Some(slot) = inbox.cache_startup.as_mut().filter(|slot| slot.key == key) {
            slot.phase = Phase::Running;
        }
    }
    let mut effects = CacheStartupEffects::default();
    let result = prepare(shared, store, directory, retained, &key, plan, &mut effects);
    finish(shared, key, result, effects);
}

fn prepare(
    shared: &Shared,
    store: Option<&Store>,
    directory: &Path,
    retained: bool,
    key: &CacheStartupKey,
    plan: CacheStartupPlan,
    effects: &mut CacheStartupEffects,
) -> CacheStartupResult {
    use CacheStartupResult::{Cancelled, Prepared, Unavailable};
    use CacheStartupUnavailable::{
        ObsoleteAuthority, ParentPreparationFailed, StorePending, StoreUnavailable,
        UnsafeDestination,
    };
    if revoked(shared, key) {
        return Cancelled;
    }
    let Some(store) = store else {
        return Unavailable(StoreUnavailable);
    };
    if retained {
        return Unavailable(StorePending);
    }
    let (saved, revision) = {
        let status = shared.status.lock().unwrap();
        (
            status.cache_location_settings.settings.clone(),
            status.cache_location_settings.revision,
        )
    };
    let selected = match resolve_startup_parent(
        &plan,
        saved.as_deref().map(|settings| (revision, settings)),
    ) {
        Ok(selected) => selected,
        Err(error) => return Unavailable(CacheStartupUnavailable::Selection(error)),
    };
    // Bind saved/default selection to the exact current committed authority.
    // An explicit selection remains independent of an unavailable sidecar.
    if selected.settings_revision.is_some()
        && store
            .load_cache_location_settings()
            .map_or(true, |loaded| saved.as_deref() != Some(&loaded.settings))
    {
        return Unavailable(ObsoleteAuthority);
    }
    if revoked(shared, key) {
        return Cancelled;
    }
    if store
        .check_cache_destination(&selected.parent, plan.initial_source.as_deref())
        .is_err()
        || store
            .check_cache_destination(&selected.parent, Some(&plan.scratch))
            .is_err()
    {
        return Unavailable(UnsafeDestination);
    }
    if revoked(shared, key) {
        return Cancelled;
    }
    effects.preparation_started = true;
    let prepared = prepare_cache(&selected.parent, directory, &plan.scratch);
    effects.parent_ready_observed = prepared.is_ok();

    // The helper's actual outcome survives cancellation during the OS call.
    let options = match prepared {
        Ok(options) => options,
        Err(_) => return Unavailable(ParentPreparationFailed),
    };
    let _cancellation_after_prepare = revoked(shared, key);
    if store
        .check_cache_destination(&options.parent, plan.initial_source.as_deref())
        .is_err()
        || store
            .check_cache_destination(&options.parent, Some(&plan.scratch))
            .is_err()
    {
        return Unavailable(UnsafeDestination);
    }
    if selected.settings_revision.is_some()
        && store
            .load_cache_location_settings()
            .map_or(true, |loaded| saved.as_deref() != Some(&loaded.settings))
    {
        return Unavailable(ObsoleteAuthority);
    }
    Prepared(PreparedCacheStartup {
        options,
        mode: plan.mode,
        provenance: selected.provenance,
        settings_revision: selected.settings_revision,
    })
}
