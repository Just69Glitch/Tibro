//! Admission-limit changes on the serialized cache owner.
use crate::*;
use player_cache::Limits as CacheLimits;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityId {
    service: u64,
    sequence: u64,
}

#[derive(Debug)]
pub enum CapacitySubmitError {
    NotReady,
    Busy,
    Closed,
    Invalid,
    IdExhausted,
}

impl std::fmt::Display for CapacitySubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background capacity: {self:?}")
    }
}
impl std::error::Error for CapacitySubmitError {}

#[derive(Debug)]
pub enum CapacityResult {
    Applied(CacheLimits),
    Cancelled,
    Failed(player_cache::CacheError),
}

pub(super) struct CapacitySlot {
    id: CapacityId,
    pub(super) requested: Option<CacheLimits>,
    pub(super) result: Option<CapacityResult>,
    pub(super) cancelled: AtomicBool,
}

impl Background {
    pub fn request_capacity_limits(
        &self,
        limits: CacheLimits,
    ) -> Result<CapacityId, CapacitySubmitError> {
        player_cache::Cache::validate_limits(limits).map_err(|_| CapacitySubmitError::Invalid)?;
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(CapacitySubmitError::Closed);
        }
        if state.status.state != ServiceState::Ready {
            return Err(CapacitySubmitError::NotReady);
        }
        if state.control_slot_occupied() {
            return Err(CapacitySubmitError::Busy);
        }
        let id = CapacityId {
            service: state.service_id,
            sequence: state.next_capacity,
        };
        state.next_capacity = state
            .next_capacity
            .checked_add(1)
            .ok_or(CapacitySubmitError::IdExhausted)?;
        state.capacity = Some(CapacitySlot {
            id,
            requested: Some(limits),
            result: None,
            cancelled: AtomicBool::new(false),
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }

    pub fn cancel_capacity_limits(&self, id: CapacityId) -> CancelDisposition {
        let state = self.shared.lock();
        let Some(slot) = state.capacity.as_ref().filter(|slot| slot.id == id) else {
            return CancelDisposition::Unknown;
        };
        let result = cancel_control(slot.result.is_some(), &slot.cancelled);
        drop(state);
        if result == CancelDisposition::Accepted {
            self.shared.wake.notify_one();
        }
        result
    }

    pub fn capacity_status(&self, id: CapacityId) -> Option<CacheControlStatus> {
        let state = self.shared.lock();
        let slot = state.capacity.as_ref().filter(|slot| slot.id == id)?;
        Some(control_status(
            slot.requested.is_some(),
            slot.result.is_some(),
            &slot.cancelled,
        ))
    }

    pub fn take_capacity_result(&self, id: CapacityId) -> Option<CapacityResult> {
        let mut state = self.shared.lock();
        if !state
            .capacity
            .as_ref()
            .is_some_and(|slot| slot.id == id && slot.result.is_some())
        {
            return None;
        }
        let result = state.capacity.take().and_then(|slot| slot.result);
        drop(state);
        self.shared.wake.notify_one();
        result
    }
}
