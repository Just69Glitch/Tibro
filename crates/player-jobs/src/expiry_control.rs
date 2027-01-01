use crate::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiryId {
    service: u64,
    sequence: u64,
}

#[derive(Debug)]
pub enum ExpirySubmitError {
    NotReady,
    Busy,
    Closed,
    IdExhausted,
}

impl std::fmt::Display for ExpirySubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background expiry: {self:?}")
    }
}
impl std::error::Error for ExpirySubmitError {}

#[derive(Debug)]
pub enum ExpiryResult {
    Finished(player_cache::ExpiryReport),
    Failed(player_cache::ExpiryError),
}

pub(super) struct ExpirySlot {
    pub(super) id: ExpiryId,
    pub(super) request: Option<player_cache::ExpiryRequest>,
    pub(super) result: Option<ExpiryResult>,
    pub(super) cancelled: Arc<AtomicBool>,
}

impl Background {
    pub fn request_expiry(
        &self,
        request: player_cache::ExpiryRequest,
    ) -> Result<ExpiryId, ExpirySubmitError> {
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(ExpirySubmitError::Closed);
        }
        if state.status.state != ServiceState::Ready {
            return Err(ExpirySubmitError::NotReady);
        }
        if state.control_slot_occupied() {
            return Err(ExpirySubmitError::Busy);
        }
        let id = ExpiryId {
            service: state.service_id,
            sequence: state.next_expiry,
        };
        state.next_expiry = state
            .next_expiry
            .checked_add(1)
            .ok_or(ExpirySubmitError::IdExhausted)?;
        state.expiry = Some(ExpirySlot {
            id,
            request: Some(request),
            result: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }

    pub fn expiry_status(&self, id: ExpiryId) -> Option<CacheControlStatus> {
        let state = self.shared.lock();
        let slot = state.expiry.as_ref().filter(|slot| slot.id == id)?;
        Some(control_status(
            slot.request.is_some(),
            slot.result.is_some(),
            &slot.cancelled,
        ))
    }

    pub fn cancel_expiry(&self, id: ExpiryId) -> CancelDisposition {
        let state = self.shared.lock();
        let Some(slot) = state.expiry.as_ref().filter(|slot| slot.id == id) else {
            return CancelDisposition::Unknown;
        };
        let result = cancel_control(slot.result.is_some(), &slot.cancelled);
        drop(state);
        if result == CancelDisposition::Accepted {
            self.shared.wake.notify_one();
        }
        result
    }

    pub fn take_expiry_result(&self, id: ExpiryId) -> Option<ExpiryResult> {
        let mut state = self.shared.lock();
        if !state
            .expiry
            .as_ref()
            .is_some_and(|slot| slot.id == id && slot.result.is_some())
        {
            return None;
        }
        let result = state.expiry.take().and_then(|slot| slot.result);
        drop(state);
        self.shared.wake.notify_one();
        result
    }
}
