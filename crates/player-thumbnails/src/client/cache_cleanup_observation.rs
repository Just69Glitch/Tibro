use super::{Client, ClientState};
use player_jobs::CacheCleanupObservation;

/// Client lifecycle and cache pressure are separate, constant-size owner samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientCacheCleanupObservation {
    pub client_state: ClientState,
    pub client_failed: bool,
    pub live_graphs: u64,
    pub active_work: bool,
    pub background: CacheCleanupObservation,
}

impl Client {
    pub fn cache_cleanup_observation(&self) -> ClientCacheCleanupObservation {
        let (mut client_state, client_failed, live_graphs, active_work, resources_done) = {
            let gate = self.shared.lock();
            (
                gate.view.state,
                gate.view.failure.is_some(),
                gate.view.stats.live_graphs,
                gate.diagnostics.active.is_some(),
                gate.resources_done,
            )
        };
        if resources_done && self.owner.is_finished() {
            client_state = ClientState::Exited;
        }
        ClientCacheCleanupObservation {
            client_state,
            client_failed,
            live_graphs,
            active_work,
            background: self.background.cache_cleanup_observation(),
        }
    }
}
