//! Immutable owner attestation captured once by the existing filesystem owner.
use super::{Background, ServiceState};
use std::sync::Arc;

impl Background {
    pub fn root_attestation(&self) -> Option<Arc<player_cache::RootAttestation>> {
        let state = self.shared.lock();
        if state.status.state != ServiceState::Ready
            || state.status.failure.is_some()
            || state
                .status
                .cache
                .as_ref()
                .is_none_or(|cache| cache.closed || cache.poisoned)
        {
            return None;
        }
        state.root_attestation.clone()
    }
}
