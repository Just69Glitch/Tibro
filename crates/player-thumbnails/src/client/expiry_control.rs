use super::{Client, ClientState, Gate, Shared};
use player_cache::ExpiryRequest;
use player_core::jobs::CancelDisposition;
use player_jobs::{
    Background, CacheControlPhase, CacheControlStatus, ExpiryId, ExpiryResult, ExpirySubmitError,
    ServiceState,
};

pub(super) struct Slot {
    id: ExpiryId,
    result: Option<ExpiryResult>,
    cancellation_requested: bool,
}

impl Client {
    pub fn request_expiry(&self, request: ExpiryRequest) -> Result<ExpiryId, ExpirySubmitError> {
        let mut gate = self.shared.lock();
        if gate.close_requested {
            return Err(ExpirySubmitError::Closed);
        }
        if gate.view.state == ClientState::Starting {
            return Err(ExpirySubmitError::NotReady);
        }
        if gate.clear_pending
            || gate.expiry.is_some()
            || gate.prune.admitting
            || gate.prune.slot.is_some()
            || gate.capacity.is_some()
        {
            return Err(ExpirySubmitError::Busy);
        }
        // Both gates protect only scalar admission. Disk work stays on Cache's owner.
        let id = self.background.request_expiry(request)?;
        gate.expiry = Some(Slot {
            id,
            result: None,
            cancellation_requested: false,
        });
        drop(gate);
        self.shared.wake.notify_one();
        Ok(id)
    }

    pub fn expiry_status(&self, id: ExpiryId) -> Option<CacheControlStatus> {
        let gate = self.shared.lock();
        let slot = gate.expiry.as_ref().filter(|slot| slot.id == id)?;
        if slot.result.is_some() {
            return Some(CacheControlStatus {
                phase: CacheControlPhase::Finished,
                cancellation_requested: slot.cancellation_requested,
            });
        }
        let sampled = self.background.expiry_status(id);
        Some(CacheControlStatus {
            phase: if sampled.is_some_and(|status| status.phase == CacheControlPhase::Queued) {
                CacheControlPhase::Queued
            } else {
                CacheControlPhase::Running
            },
            cancellation_requested: slot.cancellation_requested
                || sampled.is_some_and(|status| status.cancellation_requested),
        })
    }

    pub fn cancel_expiry(&self, id: ExpiryId) -> CancelDisposition {
        let result = {
            let mut gate = self.shared.lock();
            if !gate.expiry.as_ref().is_some_and(|slot| slot.id == id) {
                return CancelDisposition::Unknown;
            }
            cancel_current(&mut gate, &self.background)
        };
        self.shared.wake.notify_one();
        result
    }

    pub fn take_expiry_result(&self, id: ExpiryId) -> Option<ExpiryResult> {
        let slot = {
            let mut gate = self.shared.lock();
            if !gate
                .expiry
                .as_ref()
                .is_some_and(|slot| slot.id == id && slot.result.is_some())
            {
                return None;
            }
            gate.expiry.take()
        };
        self.shared.wake.notify_one();
        slot.and_then(|slot| slot.result)
    }
}

/// The accepted boundary and the precise ID it revokes share the Client gate.
pub(super) fn cancel_current(gate: &mut Gate, background: &Background) -> CancelDisposition {
    let Some(slot) = gate.expiry.as_mut() else {
        return CancelDisposition::Unknown;
    };
    if slot.result.is_some() {
        return CancelDisposition::Terminal;
    }
    let result = background.cancel_expiry(slot.id);
    if matches!(
        result,
        CancelDisposition::Accepted | CancelDisposition::AlreadyRequested
    ) {
        slot.cancellation_requested = true;
    }
    result
}

pub(super) fn cancel_for_priority(gate: &mut Gate, background: &Background) -> bool {
    if gate
        .expiry
        .as_ref()
        .is_some_and(|slot| slot.result.is_none())
    {
        cancel_current(gate, background);
        true
    } else {
        false
    }
}

pub(super) fn owner_pending(shared: &Shared) -> bool {
    shared
        .lock()
        .expiry
        .as_ref()
        .is_some_and(|slot| slot.result.is_none())
}

pub(super) fn owner_step(shared: &Shared, background: &Background) {
    let mut gate = shared.lock();
    if gate.close_requested || gate.clear_pending {
        cancel_current(&mut gate, background);
    }
    let Some(slot) = gate.expiry.as_ref().filter(|slot| slot.result.is_none()) else {
        return;
    };
    let id = slot.id;
    let sampled = background.expiry_status(id);
    let mut result = background.take_expiry_result(id);
    let missing = if result.is_none() && background.status().state == ServiceState::Exited {
        result = background.take_expiry_result(id);
        result.is_none()
    } else {
        false
    };
    let failed = matches!(&result, Some(ExpiryResult::Failed(_)));
    if let Some(result) = result {
        let slot = gate.expiry.as_mut().expect("same gated expiry slot");
        slot.cancellation_requested |= sampled.is_some_and(|status| status.cancellation_requested);
        slot.result = Some(result);
        if failed {
            gate.fail("thumbnail expiry failed; admission closed");
        }
    } else if missing {
        gate.expiry = None;
        gate.fail("thumbnail expiry result unavailable after service exit");
    }
    drop(gate);
    if failed || missing {
        background.close();
    }
    shared.wake.notify_all();
}
