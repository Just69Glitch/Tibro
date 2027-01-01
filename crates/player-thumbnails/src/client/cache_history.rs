//! No-I/O projection of the exact existing Background owner publication.
use super::{CachePathsUnavailable, Client, ClientState};
use player_jobs::ServiceState;
use std::sync::Arc;

#[derive(Clone, Copy)]
struct Stamp {
    state: ClientState,
    failed: bool,
    closing: bool,
    fence: u64,
}
fn stamp(client: &Client) -> Stamp {
    let gate = client.shared.lock();
    Stamp {
        state: gate.view.state,
        failed: gate.view.failure.is_some(),
        closing: gate.close_requested || gate.resources_done,
        fence: gate.fences.cache,
    }
}

impl Client {
    pub fn inspect_root_attestation(
        &self,
    ) -> Result<Arc<player_cache::RootAttestation>, CachePathsUnavailable> {
        use CachePathsUnavailable as Unavailable;
        let before = stamp(self);
        // The Background owns one immutable root for its whole lifetime. It
        // samples readiness and this exact Arc under its own gate, without I/O.
        let root = self.background.root_attestation();
        let after = stamp(self);
        if before.failed
            || after.failed
            || before.state == ClientState::Failed
            || after.state == ClientState::Failed
        {
            return Err(Unavailable::Failed);
        }
        if before.closing
            || after.closing
            || matches!(before.state, ClientState::Closing | ClientState::Exited)
            || matches!(after.state, ClientState::Closing | ClientState::Exited)
        {
            return Err(Unavailable::ClosingOrClosed);
        }
        if before.state == ClientState::Starting || after.state == ClientState::Starting {
            return Err(Unavailable::Starting);
        }
        if before.state == ClientState::Clearing
            || after.state == ClientState::Clearing
            || before.fence != after.fence
        {
            return Err(Unavailable::Transition);
        }
        if let Some(root) = root {
            return Ok(root);
        }
        // Only an unavailable projection needs a second pathless lifecycle sample.
        let service = self.background.status();
        if service.failure.is_some() || service.cache.as_ref().is_some_and(|cache| cache.poisoned) {
            Err(Unavailable::Failed)
        } else if matches!(service.state, ServiceState::Closing | ServiceState::Exited) {
            Err(Unavailable::ClosingOrClosed)
        } else if service.state == ServiceState::Starting {
            Err(Unavailable::Starting)
        } else {
            Err(Unavailable::NoPublication)
        }
    }
}
