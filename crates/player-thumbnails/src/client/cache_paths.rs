//! On-demand projection of the existing cache owner publication.
use super::{Client, ClientState};
use player_jobs::{ServiceState, ServiceStatus};
use std::path::PathBuf;

/// The attached owner's last published paths, for the explicit caller only.
///
/// This is not a filesystem existence guarantee or permission to remove files.
/// Deliberately has no formatting or serialization implementation.
pub struct PublishedCachePaths {
    pub selected_parent: PathBuf,
    pub owned_root: PathBuf,
    pub cache_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePathsUnavailable {
    NoOwner,
    Starting,
    Transition,
    ClosingOrClosed,
    Failed,
    NoPublication,
}

impl Client {
    /// Inspect one existing owner publication without starting work or reading files.
    pub fn inspect_cache_paths(&self) -> Result<PublishedCachePaths, CachePathsUnavailable> {
        let before = path_stamp(self);
        // Never hold the Client gate while sampling Background. The second sample
        // rejects a Clear or lifecycle change across this owner publication.
        let service = self.background.status();
        let after = path_stamp(self);
        project_paths(before, &service, after)
    }
}

#[derive(Clone, Copy)]
struct ClientPathStamp {
    state: ClientState,
    failed: bool,
    closing: bool,
    cache_fence: u64,
}

fn path_stamp(client: &Client) -> ClientPathStamp {
    let gate = client.shared.lock();
    ClientPathStamp {
        state: gate.view.state,
        failed: gate.view.failure.is_some(),
        closing: gate.close_requested || gate.resources_done,
        cache_fence: gate.fences.cache,
    }
}

fn project_paths(
    before: ClientPathStamp,
    service: &ServiceStatus,
    after: ClientPathStamp,
) -> Result<PublishedCachePaths, CachePathsUnavailable> {
    use CachePathsUnavailable as Unavailable;
    let cache = service.cache.as_deref();
    // Failure sets close_requested as part of the normal Client drain. Preserve
    // its typed cause even when the failed owner's publication is already gone.
    if before.failed
        || after.failed
        || before.state == ClientState::Failed
        || after.state == ClientState::Failed
        || service.failure.is_some()
        || cache.is_some_and(|snapshot| snapshot.poisoned)
    {
        return Err(Unavailable::Failed);
    }
    if before.closing
        || after.closing
        || matches!(before.state, ClientState::Closing | ClientState::Exited)
        || matches!(after.state, ClientState::Closing | ClientState::Exited)
        || matches!(service.state, ServiceState::Closing | ServiceState::Exited)
        || cache.is_some_and(|snapshot| snapshot.closed)
    {
        return Err(Unavailable::ClosingOrClosed);
    }
    if before.state == ClientState::Starting
        || after.state == ClientState::Starting
        || service.state == ServiceState::Starting
    {
        return Err(Unavailable::Starting);
    }
    if before.state == ClientState::Clearing
        || after.state == ClientState::Clearing
        || before.cache_fence != after.cache_fence
    {
        return Err(Unavailable::Transition);
    }
    let cache = cache.ok_or(Unavailable::NoPublication)?;
    // Both owned copies and the epoch come from this one Arc, outside both gates.
    Ok(PublishedCachePaths {
        selected_parent: cache.selected_parent.clone(),
        owned_root: cache.owned_root.clone(),
        cache_epoch: cache.epoch,
    })
}
