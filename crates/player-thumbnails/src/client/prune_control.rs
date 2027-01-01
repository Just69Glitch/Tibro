//! Explicit prune coordination on the existing Client and Background owners.
use super::{Background, Client, ClientState, Shared};
use player_cache::PruneRequest;
use player_core::jobs::CancelDisposition;
use player_jobs::{
    CacheControlPhase, CacheControlStatus, PruneId, PruneResult, PruneSubmitError, ServiceState,
};

#[derive(Default)]
pub(super) struct Control {
    pub(super) admitting: bool,
    pub(super) slot: Option<Slot>,
}

pub(super) struct Slot {
    pub(super) id: PruneId,
    pub(super) result: Option<PruneResult>,
    pub(super) cancellation_requested: bool,
}

impl Client {
    /// Explicit bounded disk-artifact work on the existing Background owner.
    pub fn request_prune(&self, request: PruneRequest) -> Result<PruneId, PruneSubmitError> {
        if !(1..=player_cache::MAX_PRUNE_VICTIMS).contains(&request.max_victims)
            || request.work_time < std::time::Duration::from_millis(1)
            || request.work_time > player_cache::MAX_PRUNE_WORK_TIME
        {
            return Err(PruneSubmitError::Invalid);
        }
        {
            let mut gate = self.shared.lock();
            if gate.close_requested {
                return Err(PruneSubmitError::Closed);
            }
            if gate.view.state == ClientState::Starting {
                return Err(PruneSubmitError::NotReady);
            }
            if gate.clear_pending || gate.prune.admitting || gate.prune.slot.is_some() {
                return Err(PruneSubmitError::Busy);
            }
            if super::expiry_control::cancel_for_priority(&mut gate, &self.background) {
                return Err(PruneSubmitError::Busy);
            }
            // Clear/Close must see the reservation even while admission calls
            // Background outside the Client gate. Only this request owns it.
            gate.prune.admitting = true;
        }

        let admitted = self.background.request_prune(request);
        let cancel = {
            let mut gate = self.shared.lock();
            gate.prune.admitting = false;
            if let Ok(id) = &admitted {
                gate.prune.slot = Some(Slot {
                    id: *id,
                    result: None,
                    cancellation_requested: false,
                });
            }
            gate.clear_pending || gate.close_requested
        };
        // An accepted ID remains accepted even if a foreground boundary raced
        // admission. Cancel it cooperatively, and let the owner drain its result.
        if let Ok(id) = &admitted
            && cancel
        {
            self.cancel_prune(*id);
        }
        self.shared.wake.notify_one();
        admitted
    }

    pub fn cancel_prune(&self, id: PruneId) -> CancelDisposition {
        {
            let gate = self.shared.lock();
            let Some(slot) = gate.prune.slot.as_ref().filter(|slot| slot.id == id) else {
                return CancelDisposition::Unknown;
            };
            if slot.result.is_some() {
                return CancelDisposition::Terminal;
            }
        }
        cancel_id(&self.shared, &self.background, id)
    }

    /// Finished means this Client has retained a result available for take.
    /// A service-terminal result being handed to the Client remains Running.
    pub fn prune_status(&self, id: PruneId) -> Option<CacheControlStatus> {
        {
            let gate = self.shared.lock();
            let slot = gate.prune.slot.as_ref().filter(|slot| slot.id == id)?;
            if slot.result.is_some() {
                return Some(terminal_status(slot));
            }
        }
        let sampled = self.background.prune_status(id);
        let gate = self.shared.lock();
        let slot = gate.prune.slot.as_ref().filter(|slot| slot.id == id)?;
        if slot.result.is_some() {
            return Some(terminal_status(slot));
        }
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

    pub fn take_prune_result(&self, id: PruneId) -> Option<PruneResult> {
        let slot = {
            let mut gate = self.shared.lock();
            if !gate
                .prune
                .slot
                .as_ref()
                .is_some_and(|slot| slot.id == id && slot.result.is_some())
            {
                return None;
            }
            gate.prune.slot.take()
        };
        self.shared.wake.notify_one();
        slot.and_then(|slot| slot.result)
    }
}

fn terminal_status(slot: &Slot) -> CacheControlStatus {
    CacheControlStatus {
        phase: CacheControlPhase::Finished,
        cancellation_requested: slot.cancellation_requested,
    }
}

fn cancel_id(shared: &Shared, background: &Background, id: PruneId) -> CancelDisposition {
    let result = background.cancel_prune(id);
    let observed = {
        let mut gate = shared.lock();
        if let Some(slot) = gate.prune.slot.as_mut().filter(|slot| slot.id == id) {
            if matches!(
                result,
                CancelDisposition::Accepted | CancelDisposition::AlreadyRequested
            ) {
                slot.cancellation_requested = true;
            }
            // This exact Client-owned ID remains known while its real service
            // result is handed from Background into the Client slot. Only the
            // owner can consume that Background control; it is already terminal
            // even before the local report is stored.
            if result == CancelDisposition::Unknown {
                CancelDisposition::Terminal
            } else {
                result
            }
        } else {
            result
        }
    };
    shared.wake.notify_one();
    observed
}

pub(super) fn cancel_boundary(shared: &Shared, background: &Background) {
    let id = {
        let gate = shared.lock();
        if !gate.clear_pending && !gate.close_requested {
            return;
        }
        gate.prune
            .slot
            .as_ref()
            .filter(|slot| slot.result.is_none())
            .map(|slot| slot.id)
    };
    if let Some(id) = id {
        cancel_id(shared, background, id);
    }
}

pub(super) fn owner_step(shared: &Shared, background: &Background) {
    let pending = {
        let gate = shared.lock();
        gate.prune
            .slot
            .as_ref()
            .filter(|slot| slot.result.is_none())
            .map(|slot| {
                (
                    slot.id,
                    (gate.clear_pending || gate.close_requested) && !slot.cancellation_requested,
                )
            })
    };
    let Some((id, cancel)) = pending else {
        return;
    };
    if cancel {
        cancel_id(shared, background, id);
    }
    let sampled = background.prune_status(id);
    let mut result = background.take_prune_result(id);
    // Exit publication follows the service's terminal publication. Recheck
    // after observing Exited so an intervening successful finish is not lost.
    let exited_without_result =
        if result.is_none() && background.status().state == ServiceState::Exited {
            result = background.take_prune_result(id);
            result.is_none()
        } else {
            false
        };
    if let Some(result) = result {
        let failed = matches!(&result, PruneResult::Failed(_));
        let mut gate = shared.lock();
        if let Some(slot) = gate
            .prune
            .slot
            .as_mut()
            .filter(|slot| slot.id == id && slot.result.is_none())
        {
            slot.cancellation_requested |=
                sampled.is_some_and(|status| status.cancellation_requested);
            slot.result = Some(result);
        }
        if failed {
            gate.fail("thumbnail prune failed; admission closed");
        }
        drop(gate);
        if failed {
            background.close();
        }
        shared.wake.notify_all();
    } else if exited_without_result {
        // A panicked service may have no typed terminal result. Release only
        // the abandoned coordination slot; do not invent a PruneError/report or
        // hold normal resource completion forever behind a missing result.
        let abandoned = {
            let mut gate = shared.lock();
            if gate
                .prune
                .slot
                .as_ref()
                .is_some_and(|slot| slot.id == id && slot.result.is_none())
            {
                gate.fail("thumbnail prune result unavailable after service exit");
                gate.prune.slot.take()
            } else {
                None
            }
        };
        drop(abandoned);
        shared.wake.notify_all();
    }
}

pub(super) fn owner_pending(shared: &Shared) -> bool {
    let gate = shared.lock();
    gate.prune.admitting
        || gate
            .prune
            .slot
            .as_ref()
            .is_some_and(|slot| slot.result.is_none())
}
