//! Bounded delivery of capacity receipts from the existing Background owner.
use super::{Client, ClientState, Shared};
use player_cache::Limits;
use player_core::jobs::CancelDisposition;
use player_jobs::{
    Background, CacheControlPhase, CacheControlStatus, CapacityId, CapacityResult,
    CapacitySubmitError, ServiceState,
};

pub(super) struct Slot {
    id: CapacityId,
    result: Option<CapacityResult>,
    cancelled: bool,
}

impl Client {
    pub fn request_capacity_limits(
        &self,
        limits: Limits,
    ) -> Result<CapacityId, CapacitySubmitError> {
        let mut gate = self.shared.lock();
        if gate.close_requested {
            return Err(CapacitySubmitError::Closed);
        }
        if gate.view.state == ClientState::Starting {
            return Err(CapacitySubmitError::NotReady);
        }
        if gate.clear_pending || gate.prune.admitting || gate.capacity.is_some() {
            return Err(CapacitySubmitError::Busy);
        }
        player_cache::Cache::validate_limits(limits).map_err(|_| CapacitySubmitError::Invalid)?;
        if super::expiry_control::cancel_for_priority(&mut gate, &self.background) {
            return Err(CapacitySubmitError::Busy);
        }
        // Only scalar admission runs here. Cache mutation stays on the Background owner.
        let id = self.background.request_capacity_limits(limits)?;
        gate.capacity = Some(Slot {
            id,
            result: None,
            cancelled: false,
        });
        drop(gate);
        self.shared.wake.notify_one();
        Ok(id)
    }
    pub fn cancel_capacity_limits(&self, id: CapacityId) -> CancelDisposition {
        let mut gate = self.shared.lock();
        let Some(slot) = gate.capacity.as_mut().filter(|slot| slot.id == id) else {
            return CancelDisposition::Unknown;
        };
        if slot.result.is_some() {
            return CancelDisposition::Terminal;
        }
        let result = self.background.cancel_capacity_limits(id);
        if matches!(
            result,
            CancelDisposition::Accepted | CancelDisposition::AlreadyRequested
        ) {
            slot.cancelled = true;
        }
        result
    }
    pub fn capacity_status(&self, id: CapacityId) -> Option<CacheControlStatus> {
        let gate = self.shared.lock();
        let slot = gate.capacity.as_ref().filter(|slot| slot.id == id)?;
        if slot.result.is_some() {
            Some(CacheControlStatus {
                phase: CacheControlPhase::Finished,
                cancellation_requested: slot.cancelled,
            })
        } else {
            self.background.capacity_status(id)
        }
    }
    pub fn take_capacity_result(&self, id: CapacityId) -> Option<CapacityResult> {
        let mut gate = self.shared.lock();
        let slot = gate.capacity.as_mut().filter(|slot| slot.id == id)?;
        let result = slot
            .result
            .take()
            .or_else(|| self.background.take_capacity_result(id))?;
        gate.capacity = None;
        Some(result)
    }
}
pub(super) fn pending(shared: &Shared) -> bool {
    shared
        .lock()
        .capacity
        .as_ref()
        .is_some_and(|slot| slot.result.is_none())
}
pub(super) fn collect(shared: &Shared, background: &Background) {
    let mut gate = shared.lock();
    let Some(slot) = gate.capacity.as_mut().filter(|slot| slot.result.is_none()) else {
        return;
    };
    if let Some(result) = background.take_capacity_result(slot.id) {
        slot.cancelled |= matches!(result, CapacityResult::Cancelled);
        slot.result = Some(result);
    } else if background.status().state == ServiceState::Exited {
        // Exit follows terminal publication. Recheck after observing it, including
        // best-effort owner panic cleanup where no typed result may exist.
        if let Some(result) = background.take_capacity_result(slot.id) {
            slot.cancelled |= matches!(result, CapacityResult::Cancelled);
            slot.result = Some(result);
        } else {
            gate.capacity = None;
        }
    }
}
