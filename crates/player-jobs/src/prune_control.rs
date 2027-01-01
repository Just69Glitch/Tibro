//! One explicit bounded prune on the existing serialized Cache owner.
use crate::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneId {
    service: u64,
    sequence: u64,
}

#[derive(Debug)]
pub enum PruneSubmitError {
    NotReady,
    Busy,
    Closed,
    Invalid,
    IdExhausted,
}
impl std::fmt::Display for PruneSubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background prune: {self:?}")
    }
}
impl std::error::Error for PruneSubmitError {}

pub enum PruneResult {
    Finished(player_cache::PruneReport),
    Failed(player_cache::PruneError),
}

pub(super) struct PruneSlot {
    pub(super) id: PruneId,
    pub(super) request: Option<player_cache::PruneRequest>,
    pub(super) result: Option<PruneResult>,
    pub(super) cancelled: Arc<AtomicBool>,
}

impl Background {
    pub fn request_prune(
        &self,
        request: player_cache::PruneRequest,
    ) -> Result<PruneId, PruneSubmitError> {
        if !(1..=player_cache::MAX_PRUNE_VICTIMS).contains(&request.max_victims)
            || request.work_time < std::time::Duration::from_millis(1)
            || request.work_time > player_cache::MAX_PRUNE_WORK_TIME
        {
            return Err(PruneSubmitError::Invalid);
        }
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(PruneSubmitError::Closed);
        }
        if state.status.state != ServiceState::Ready {
            return Err(PruneSubmitError::NotReady);
        }
        if state.control_slot_occupied() {
            return Err(PruneSubmitError::Busy);
        }
        let id = PruneId {
            service: state.service_id,
            sequence: state.next_prune,
        };
        state.next_prune = state
            .next_prune
            .checked_add(1)
            .ok_or(PruneSubmitError::IdExhausted)?;
        state.prune = Some(PruneSlot {
            id,
            request: Some(request),
            result: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }
    pub fn cancel_prune(&self, id: PruneId) -> CancelDisposition {
        let state = self.shared.lock();
        let result = match state.prune.as_ref().filter(|slot| slot.id == id) {
            Some(slot) => cancel_control(slot.result.is_some(), &slot.cancelled),
            None => CancelDisposition::Unknown,
        };
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    pub fn prune_status(&self, id: PruneId) -> Option<CacheControlStatus> {
        let state = self.shared.lock();
        let slot = state.prune.as_ref().filter(|slot| slot.id == id)?;
        Some(control_status(
            slot.request.is_some(),
            slot.result.is_some(),
            &slot.cancelled,
        ))
    }
    pub fn take_prune_result(&self, id: PruneId) -> Option<PruneResult> {
        let mut state = self.shared.lock();
        if !state
            .prune
            .as_ref()
            .is_some_and(|slot| slot.id == id && slot.result.is_some())
        {
            return None;
        }
        let result = state.prune.take().and_then(|slot| slot.result);
        drop(state);
        self.shared.wake.notify_one();
        result
    }
}
