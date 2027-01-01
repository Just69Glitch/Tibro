//! Bounded lookup-only / exact-retire operations on the existing cache owner.
use crate::*;
use player_cache::{ArtifactId, Cache};

#[derive(Clone, Debug)]
pub struct AssetReceipt {
    service: u64,
    epoch: u64,
    key: Arc<CacheKey>,
    artifact: ArtifactId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetId {
    service: u64,
    sequence: u64,
}
impl AssetReceipt {
    pub fn same_cache_epoch(&self, other: &Self) -> bool {
        self.service == other.service && self.epoch == other.epoch
    }
}

pub enum AssetResult {
    Read {
        lease: ReadLease,
        receipt: AssetReceipt,
    },
    Missing,
    Retired {
        changed: bool,
    },
    Unavailable,
}

#[derive(Debug)]
pub enum AssetSubmitError {
    NotReady,
    Busy,
    Closed,
    Stale,
    IdExhausted,
}

pub(super) enum Request {
    Lookup(CacheKey),
    Retire(AssetReceipt),
}
pub(super) struct AssetSlot {
    id: AssetId,
    epoch: u64,
    request: Option<Request>,
    result: Option<AssetResult>,
    cancelled: Arc<AtomicBool>,
}

impl Background {
    pub fn lookup_asset(&self, key: CacheKey) -> Result<AssetId, AssetSubmitError> {
        self.asset_request(Request::Lookup(key))
    }
    pub fn retire_asset(&self, receipt: AssetReceipt) -> Result<AssetId, AssetSubmitError> {
        self.asset_request(Request::Retire(receipt))
    }
    fn asset_request(&self, request: Request) -> Result<AssetId, AssetSubmitError> {
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(AssetSubmitError::Closed);
        }
        if state.status.state != ServiceState::Ready {
            return Err(AssetSubmitError::NotReady);
        }
        // A source retirement owns a different authenticated root. Its one-row
        // slices may share the owner with this existing read path only.
        let occupied = match &request {
            Request::Lookup(_) => state.control_slot_occupied_except_retirement(),
            Request::Retire(_) => state.control_slot_occupied(),
        };
        if occupied {
            return Err(AssetSubmitError::Busy);
        }
        if let Request::Retire(receipt) = &request
            && (receipt.service != state.service_id || receipt.epoch != state.epoch)
        {
            return Err(AssetSubmitError::Stale);
        }
        let id = AssetId {
            service: state.service_id,
            sequence: state.next_asset,
        };
        state.next_asset = state
            .next_asset
            .checked_add(1)
            .ok_or(AssetSubmitError::IdExhausted)?;
        let epoch = state.epoch;
        state.asset = Some(AssetSlot {
            id,
            epoch,
            request: Some(request),
            result: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }
    pub fn cancel_asset(&self, id: AssetId) -> CancelDisposition {
        let state = self.shared.lock();
        let Some(slot) = state.asset.as_ref().filter(|slot| slot.id == id) else {
            return CancelDisposition::Unknown;
        };
        let result = cancel_control(slot.result.is_some(), &slot.cancelled);
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    pub fn take_asset_result(&self, id: AssetId) -> Option<AssetResult> {
        let mut state = self.shared.lock();
        if !state
            .asset
            .as_ref()
            .is_some_and(|slot| slot.id == id && slot.result.is_some())
        {
            return None;
        }
        let result = state.asset.take()?.result;
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    /// Receipts are constructed under the same admission/terminal gate, never
    /// from a separately sampled cache snapshot.
    pub fn take_terminal_with_asset_receipt(
        &self,
        id: JobId,
    ) -> Option<(TerminalResult, Option<AssetReceipt>)> {
        let mut state = self.shared.lock();
        let index = state
            .slots
            .iter()
            .position(|slot| slot.id == id && slot.result.is_some())?;
        state.scheduler.take_terminal(id)?;
        let mut slot = state.slots.remove(index);
        let result = slot.result.take()?;
        let receipt = match &result.outcome {
            TerminalOutcome::Succeeded { artifact, .. } => Some(AssetReceipt {
                service: state.service_id,
                epoch: slot.epoch,
                key: Arc::new(slot.request.key.clone()),
                artifact: artifact.id(),
            }),
            _ => None,
        };
        drop(state);
        drop(slot);
        self.shared.wake.notify_one();
        Some((result, receipt))
    }
}

pub(super) struct Work {
    id: AssetId,
    epoch: u64,
    request: Request,
    cancelled: Arc<AtomicBool>,
}
pub(super) fn take(state: &mut State) -> Option<Work> {
    let slot = state.asset.as_mut()?;
    Some(Work {
        id: slot.id,
        epoch: slot.epoch,
        request: slot.request.take()?,
        cancelled: slot.cancelled.clone(),
    })
}
pub(super) fn pending(state: &State) -> bool {
    state
        .asset
        .as_ref()
        .is_some_and(|slot| slot.result.is_none())
}
pub(super) fn apply(shared: &Shared, cache: &mut Cache, work: Work) {
    let available = !work.cancelled.load(Ordering::Acquire)
        && work.epoch == cache.epoch()
        && !shared.lock().closing();
    let mut result = if available {
        match work.request {
            Request::Lookup(key) => match cache.lookup(&key) {
                Ok(Some(lease)) => {
                    let receipt = AssetReceipt {
                        service: work.id.service,
                        epoch: cache.epoch(),
                        key: Arc::new(key),
                        artifact: lease.id(),
                    };
                    AssetResult::Read { lease, receipt }
                }
                Ok(None) => AssetResult::Missing,
                Err(_) => AssetResult::Unavailable,
            },
            Request::Retire(receipt) => {
                match cache.retire_ready_if_current(&receipt.key, receipt.artifact, receipt.epoch) {
                    Ok(changed) => AssetResult::Retired { changed },
                    Err(_) => AssetResult::Unavailable,
                }
            }
        }
    } else {
        AssetResult::Unavailable
    };

    let mut state = shared.lock();
    if work.cancelled.load(Ordering::Acquire) || state.closing() || state.epoch != work.epoch {
        // Lease drop is atomic only; filesystem cleanup stays on this owner.
        result = AssetResult::Unavailable;
    }
    if let Some(slot) = state.asset.as_mut().filter(|slot| slot.id == work.id) {
        slot.result = Some(result);
    }
}
