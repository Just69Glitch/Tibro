//! Explicit exact-source media clear on the existing Client owner.
use super::{
    Client, ClientError, ClientState, Gate, Hover, Shared, cache_control_diagnostics,
    pending_posters, prune_control, record_cancel,
};
use player_cache::{Category, ClearScope};
use player_core::jobs::CancelDisposition;
use player_jobs::{
    Background, CacheControlPhase, ClearId, ClearResult, ClearSubmitError, ServiceState,
};
use player_state::SourceIdentity;
use std::{path::Path, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaClearSubmitError {
    NotReady,
    Busy,
    Closed,
    Invalid,
    StaleSource,
    IdExhausted,
}
impl std::fmt::Display for MediaClearSubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "media clear: {self:?}")
    }
}
impl std::error::Error for MediaClearSubmitError {}

#[derive(Default)]
pub(super) struct Control {
    active: Option<Boundary>,
    queued_category_fence: Option<u64>,
}
struct Boundary {
    fence: u64,
    scope: ClearScope,
    explicit: bool,
    phase: Phase,
    cancel_requested: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Admitting,
    InFlight(ClearId),
    Settling,
    Acknowledged,
}
impl Boundary {
    fn new(fence: u64, scope: ClearScope) -> Self {
        Self {
            fence,
            explicit: matches!(&scope, ClearScope::Media(_)),
            scope,
            phase: Phase::Waiting,
            cancel_requested: false,
        }
    }
}

impl Client {
    pub fn request_media_clear(
        &self,
        source: SourceIdentity,
    ) -> Result<u64, MediaClearSubmitError> {
        if source.canonical_path.is_empty()
            || source.canonical_path.len() > 4096
            || source.canonical_path.contains('\0')
            || !Path::new(&source.canonical_path).is_absolute()
        {
            return Err(MediaClearSubmitError::Invalid);
        }
        let entries = self.shared.lock().entries.clone();
        let posters = pending_posters(&entries);
        let accepted = {
            let mut gate = self.shared.lock();
            if gate.close_requested {
                return Err(MediaClearSubmitError::Closed);
            }
            if gate.migration.is_some() || gate.migration_retirement.is_some() {
                return Err(MediaClearSubmitError::Busy);
            }
            if gate.clear_pending {
                if gate.media_clear.queued_category_fence.is_none()
                    && let Some(boundary) = &gate.media_clear.active
                    && !boundary.cancel_requested
                    && matches!(&boundary.scope, ClearScope::Media(current) if current == &source)
                {
                    let Some(current) = gate
                        .entries
                        .iter()
                        .find(|entry| Some(entry.id) == gate.view.active_id)
                    else {
                        return Err(MediaClearSubmitError::NotReady);
                    };
                    if current.source != source {
                        return Err(MediaClearSubmitError::StaleSource);
                    }
                    return Ok(boundary.fence);
                }
                return Err(MediaClearSubmitError::Busy);
            }
            if gate.view.state == ClientState::Starting {
                return Err(MediaClearSubmitError::NotReady);
            }
            let Some(current) = gate
                .entries
                .iter()
                .find(|entry| Some(entry.id) == gate.view.active_id)
            else {
                return Err(MediaClearSubmitError::NotReady);
            };
            if current.source != source {
                return Err(MediaClearSubmitError::StaleSource);
            }
            match gate.bump(false, true, true) {
                Err(_) => Err(MediaClearSubmitError::IdExhausted),
                Ok(()) => {
                    let (list, cache, hover) =
                        (gate.fences.list, gate.fences.cache, gate.fences.hover);
                    gate.diagnostics.reset_list(list, cache, hover);
                    gate.media_clear.active = Some(Boundary::new(cache, ClearScope::Media(source)));
                    gate.clear_pending = true;
                    gate.view.state = ClientState::Clearing;
                    let replacement = if Arc::ptr_eq(&entries, &gate.entries) {
                        posters
                    } else {
                        pending_posters(&gate.entries)
                    };
                    let old_posters = std::mem::replace(&mut gate.view.posters, replacement);
                    let old_hover = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
                    super::expiry_control::cancel_current(&mut gate, &self.background);
                    Ok((cache, old_posters, old_hover, gate.cancel(false)))
                }
            }
        };
        match accepted {
            Ok((fence, posters, hover, cancel)) => {
                drop((posters, hover));
                if let Some(id) = cancel {
                    record_cancel(&self.shared, &self.background, id);
                }
                prune_control::cancel_boundary(&self.shared, &self.background);
                self.shared.wake.notify_one();
                Ok(fence)
            }
            Err(error) => {
                self.background.close();
                self.shared.wake.notify_one();
                Err(error)
            }
        }
    }
    pub fn cancel_media_clear(&self, fence: u64) -> CancelDisposition {
        let id = {
            let mut gate = self.shared.lock();
            let Some(boundary) = gate
                .media_clear
                .active
                .as_mut()
                .filter(|b| b.fence == fence && b.explicit)
            else {
                return CancelDisposition::Unknown;
            };
            if matches!(boundary.phase, Phase::Acknowledged | Phase::Settling) {
                return CancelDisposition::Terminal;
            }
            match boundary.phase {
                Phase::InFlight(id) => id,
                _ => {
                    if boundary.cancel_requested {
                        return CancelDisposition::AlreadyRequested;
                    }
                    boundary.cancel_requested = true;
                    self.shared.wake.notify_one();
                    return CancelDisposition::Accepted;
                }
            }
        };
        // A completed exact control (including the owner's result-take handoff)
        // needs no local intent. Check this even for a repeated cancellation.
        if self
            .background
            .clear_status(id)
            .is_none_or(|status| status.phase == CacheControlPhase::Finished)
        {
            return CancelDisposition::Terminal;
        }
        {
            let mut gate = self.shared.lock();
            let Some(boundary) = gate
                .media_clear
                .active
                .as_mut()
                .filter(|b| b.fence == fence && b.explicit && b.phase == Phase::InFlight(id))
            else {
                return CancelDisposition::Terminal;
            };
            if boundary.cancel_requested {
                return CancelDisposition::AlreadyRequested;
            }
            // Linearize a new request against the nonterminal witness above.
            // Publish expected intent BEFORE Background can deliver a cancelled
            // result; never roll back another caller's accepted intent.
            boundary.cancel_requested = true;
        }
        let _ = self.background.cancel_clear(id);
        self.shared.wake.notify_one();
        // Completion may race the witness and Background call. Accepted means
        // the request was made while nonterminal, not that cleanup was stopped.
        CancelDisposition::Accepted
    }
}

/// Explicit category/all admission shares the exact existing boundary machinery.
pub(super) fn request_derived(
    client: &Client,
    scope: ClearScope,
) -> Result<u64, MediaClearSubmitError> {
    debug_assert!(!matches!(&scope, ClearScope::Media(_)));
    let entries = client.shared.lock().entries.clone();
    let posters = pending_posters(&entries);
    let accepted = {
        let mut gate = client.shared.lock();
        if gate.close_requested {
            return Err(MediaClearSubmitError::Closed);
        }
        if gate.capacity_paused || gate.migration.is_some() || gate.migration_retirement.is_some() {
            return Err(MediaClearSubmitError::Busy);
        }
        if gate.clear_pending {
            if gate.media_clear.queued_category_fence.is_none()
                && let Some(boundary) = &gate.media_clear.active
                && boundary.explicit
                && !boundary.cancel_requested
                && boundary.scope == scope
            {
                return Ok(boundary.fence);
            }
            return Err(MediaClearSubmitError::Busy);
        }
        if gate.view.state == ClientState::Starting {
            return Err(MediaClearSubmitError::NotReady);
        }
        if gate.view.state != ClientState::Ready {
            return Err(MediaClearSubmitError::Closed);
        }
        match gate.bump(false, true, true) {
            Err(_) => Err(MediaClearSubmitError::IdExhausted),
            Ok(()) => {
                let (list, cache, hover) = (gate.fences.list, gate.fences.cache, gate.fences.hover);
                gate.diagnostics.reset_list(list, cache, hover);
                let mut boundary = Boundary::new(cache, scope);
                boundary.explicit = true;
                gate.media_clear.active = Some(boundary);
                gate.clear_pending = true;
                gate.view.state = ClientState::Clearing;
                let replacement = if Arc::ptr_eq(&entries, &gate.entries) {
                    posters
                } else {
                    pending_posters(&gate.entries)
                };
                let old_posters = std::mem::replace(&mut gate.view.posters, replacement);
                let old_hover = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
                super::expiry_control::cancel_current(&mut gate, &client.background);
                Ok((cache, old_posters, old_hover, gate.cancel(false)))
            }
        }
    };
    match accepted {
        Ok((fence, posters, hover, cancel)) => {
            drop((posters, hover));
            if let Some(id) = cancel {
                record_cancel(&client.shared, &client.background, id);
            }
            prune_control::cancel_boundary(&client.shared, &client.background);
            client.shared.wake.notify_one();
            Ok(fence)
        }
        Err(error) => {
            client.background.close();
            client.shared.wake.notify_one();
            Err(error)
        }
    }
}

/// Reserve exactly one ordinary successor while an explicit clear still owns its original scope.
/// False means the original category-only idempotent no-op.
pub(super) fn reserve_category(gate: &mut Gate) -> Result<bool, ClientError> {
    if gate.clear_pending {
        if !gate
            .media_clear
            .active
            .as_ref()
            .is_some_and(|boundary| boundary.explicit)
            || gate.media_clear.queued_category_fence.is_some()
        {
            return Ok(false);
        }
        gate.bump(false, true, true)?;
        gate.media_clear.queued_category_fence = Some(gate.fences.cache);
    } else {
        gate.bump(false, true, true)?;
        gate.media_clear.active = Some(Boundary::new(
            gate.fences.cache,
            ClearScope::Category(Category::Thumbnail),
        ));
    }
    Ok(true)
}

pub(super) fn cancel_on_close(shared: &Shared, background: &Background) {
    let id = {
        let mut gate = shared.lock();
        gate.media_clear.active.as_mut().and_then(|boundary| {
            if !boundary.explicit {
                return None;
            }
            boundary.cancel_requested = true;
            if let Phase::InFlight(id) = boundary.phase {
                Some(id)
            } else {
                None
            }
        })
    };
    if let Some(id) = id {
        let _ = background.cancel_clear(id);
    }
}

/// Collect independently of publication and before Closing bypasses. Gate-owned
/// IDs survive owner unwinding; a taken result cannot leave a stale in-flight ID.
pub(super) fn collect(shared: &Shared, background: &Background) {
    let flight = {
        let gate = shared.lock();
        gate.media_clear.active.as_ref().and_then(|b| {
            if let Phase::InFlight(id) = b.phase {
                Some((id, b.fence, b.scope.clone()))
            } else {
                None
            }
        })
    };
    if let Some((id, fence, scope)) = flight {
        let _ = &scope;
        let mut result = background.take_clear_result(id);
        if result.is_none() && background.status().state == ServiceState::Exited {
            result = background.take_clear_result(id);
        }
        if let Some(result) = result {
            {
                let mut gate = shared.lock();
                if let Some(b) = gate
                    .media_clear
                    .active
                    .as_mut()
                    .filter(|b| b.fence == fence && b.phase == Phase::InFlight(id))
                {
                    b.phase = Phase::Settling;
                }
            }
            cache_control_diagnostics::retain_clear_outcome(shared, fence, &result);

            let failed = {
                let mut gate = shared.lock();
                let Some(b) = gate
                    .media_clear
                    .active
                    .as_mut()
                    .filter(|b| b.fence == fence && b.phase == Phase::Settling)
                else {
                    return;
                };
                let applied = match &result {
                    ClearResult::Finished(report) => {
                        report.logically_invalidated
                            && (!report.cancelled || (b.explicit && b.cancel_requested))
                    }
                    ClearResult::Failed(_) => false,
                };
                b.phase = Phase::Acknowledged;
                if !applied {
                    gate.fail("thumbnail clear failed; admission closed");
                }
                !applied
            };
            if failed {
                background.close();
            }
            shared.wake.notify_all();
        }
    }
    if background.status().state == ServiceState::Exited {
        let mut gate = shared.lock();
        if gate
            .media_clear
            .active
            .as_ref()
            .is_some_and(|b| !gate.close_requested || matches!(b.phase, Phase::InFlight(_)))
        {
            gate.fail("thumbnail clear result unavailable after service exit");
        }
        // No Cache result is invented for Waiting/Admitting/settlement lost to
        // panic. Keep clear_pending/fence historical truth through shutdown.
        gate.media_clear.active = None;
        gate.media_clear.queued_category_fence = None;
    }
}

fn promote(gate: &mut Gate) {
    if gate
        .media_clear
        .active
        .as_ref()
        .is_some_and(|b| b.phase == Phase::Acknowledged)
        && let Some(fence) = gate.media_clear.queued_category_fence.take()
    {
        gate.media_clear.active = Some(Boundary::new(
            fence,
            ClearScope::Category(Category::Thumbnail),
        ));
    }
}

pub(super) fn drive(shared: &Shared, background: &Background) {
    {
        let mut gate = shared.lock();
        if gate.close_requested {
            return;
        }
        if let Some(boundary) = gate.media_clear.active.as_mut()
            && boundary.explicit
            && boundary.cancel_requested
            && boundary.phase == Phase::Waiting
        {
            boundary.phase = Phase::Acknowledged;
        }
        promote(&mut gate);
    }
    if super::capacity_control::pending(shared)
        || prune_control::owner_pending(shared)
        || super::expiry_control::owner_pending(shared)
        || background.status().state != ServiceState::Ready
    {
        return;
    }
    let admission = {
        let mut gate = shared.lock();
        if gate.close_requested || !gate.clear_pending {
            return;
        }
        gate.media_clear.active.as_mut().and_then(|boundary| {
            if boundary.phase != Phase::Waiting {
                return None;
            }
            boundary.phase = Phase::Admitting;
            Some((boundary.fence, boundary.scope.clone()))
        })
    };
    let Some((fence, scope)) = admission else {
        return;
    };

    {
        let mut gate = shared.lock();
        let closed = gate.close_requested;
        let Some(b) = gate
            .media_clear
            .active
            .as_mut()
            .filter(|b| b.fence == fence && b.phase == Phase::Admitting)
        else {
            return;
        };
        if closed {
            b.phase = Phase::Waiting;
            return;
        }
        if b.explicit && b.cancel_requested {
            b.phase = Phase::Acknowledged;
            promote(&mut gate);
            return;
        }
    }
    let admitted = background.request_clear(scope.clone());
    let cancel = {
        let mut gate = shared.lock();
        let closed = gate.close_requested;
        match &admitted {
            Ok(id) => {
                let b = gate
                    .media_clear
                    .active
                    .as_mut()
                    .expect("reserved clear boundary");
                debug_assert_eq!(b.fence, fence);
                b.phase = Phase::InFlight(*id);
                closed || (b.explicit && b.cancel_requested)
            }
            // Something accepted just before, such as a lookup, still holds the only slot of the
            // background. The next turn of the owner tries again.
            Err(ClearSubmitError::Busy) => {
                if let Some(b) = gate.media_clear.active.as_mut() {
                    b.phase = Phase::Waiting;
                }
                return;
            }
            Err(_) if closed => {
                if let Some(b) = gate.media_clear.active.as_mut() {
                    b.phase = Phase::Waiting;
                }
                return;
            }
            Err(_) => {
                gate.fail("thumbnail clear could not be admitted");
                drop(gate);
                background.close();
                return;
            }
        }
    };
    if let Ok(id) = admitted {
        if cancel {
            let _ = background.cancel_clear(id);
        }
    }
    collect(shared, background);
    let mut gate = shared.lock();
    if !gate.close_requested {
        promote(&mut gate);
    }
}

pub(super) fn acknowledged(shared: &Shared, fence: u64) -> bool {
    can_publish(&shared.lock(), fence)
}
pub(super) fn can_publish(gate: &Gate, fence: u64) -> bool {
    gate.media_clear.queued_category_fence.is_none()
        && gate
            .media_clear
            .active
            .as_ref()
            .is_some_and(|b| b.fence == fence && b.phase == Phase::Acknowledged)
}

pub(super) fn published(gate: &mut Gate) {
    gate.media_clear.active = None;
}
pub(super) fn owner_pending(shared: &Shared) -> bool {
    shared.lock().media_clear.active.as_ref().is_some_and(|b| {
        matches!(
            b.phase,
            Phase::Admitting | Phase::InFlight(_) | Phase::Settling
        )
    })
}
