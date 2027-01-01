//! Pathless lifecycle/accounting observations; these values are not RSS or disk-I/O measurements.
//! Client, service and queue samples are approximate and taken separately. Cache
//! and Close values are the last owner publications, including after Exited; a
//! later lease release does not refresh them. Close may be a partial report.
use super::{Client, ClientState};
use player_cache::{
    CategoryUsage, DeferredReason, FileFailure, Limits as CacheLimits, RemovalStatus,
};
use player_core::jobs::{JobState, MAX_ADMITTED_JOBS, Priority, Reservation};
use player_jobs::ServiceState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureAvailability {
    Absent,
    PresentDetailsUnavailable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobStateCounts {
    pub queued: u16,
    pub running: u16,
    pub retrying: u16,
    pub cancel_requested: u16,
    pub committing: u16,
    pub succeeded: u16,
    pub failed: u16,
    pub cancelled: u16,
    pub superseded: u16,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PriorityCounts {
    pub p0_active_user_request: u16,
    pub p1_active_video: u16,
    pub p2_visible_next: u16,
    pub p3_background: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueObservation {
    pub revision: u64,
    pub closing: bool,
    pub capacity: u16,
    pub retained_records: u16,
    pub by_state: JobStateCounts,
    pub by_priority: PriorityCounts,
    pub reserved: Reservation,
}
#[derive(Clone, Debug)]
pub struct CacheObservation {
    pub epoch: u64,
    pub limits: CacheLimits,
    pub categories: [CategoryUsage; 3],
    pub active_productions: u16,
    pub active_read_leases: u16,
    pub payload_actual_bytes: u64,
    pub payload_charged_bytes: u64,
    pub metadata_actual_bytes: u64,
    pub metadata_reserved_bytes: u64,
    pub total_charged_bytes: u64,
    pub unknown_entries_seen: u16,
    pub scan_incomplete: bool,
    pub root_usage_incomplete: bool,
    pub poisoned: bool,
    pub closed: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemovalCounts {
    pub outcomes: u16,
    pub removed: u16,
    pub missing: u16,
    pub deferred_active_lease: u16,
    pub deferred_cancelled: u16,
    pub deferred_work_limit: u16,
    pub failed: u16,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemovalByteTotals {
    pub charged_bytes_before: u64,
    pub physically_removed_bytes: u64,
    pub released_charge_bytes: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloseObservation {
    pub removals: RemovalCounts,
    pub bytes: RemovalByteTotals,
    pub first_removal_failure: Option<FileFailure>,
    pub cancelled: bool,
    pub remaining_retired_entries: u16,
    pub remaining_payload_charge_bytes: u64,
    pub active_read_leases: u16,
    pub root_lock_retained_by_leases: bool,
}
#[derive(Clone, Debug)]
pub struct BackgroundDiagnostics {
    pub client_revision: u64,
    pub client_state: ClientState,
    pub client_failure: FailureAvailability,
    pub service_state: ServiceState,
    pub service_failure: FailureAvailability,
    pub queue: QueueObservation,
    pub cache: Option<CacheObservation>,
    pub close: Option<CloseObservation>,
}

pub(super) fn observe(client: &Client) -> BackgroundDiagnostics {
    // Copy only the client lifecycle scalars. The owner and Background are sampled
    // after releasing this gate; these are deliberately separate observations.
    let (client_revision, mut client_state, client_failure, resources_done) = {
        let gate = client.shared.lock();
        (
            gate.view.revision,
            gate.view.state,
            failure_availability(gate.view.failure.is_some()),
            gate.resources_done,
        )
    };
    if resources_done && client.owner.is_finished() {
        client_state = ClientState::Exited;
    }
    let status = client.background.status();
    let queue = client.background.snapshot();
    BackgroundDiagnostics {
        client_revision,
        client_state,
        client_failure,
        service_state: status.state,
        service_failure: failure_availability(status.failure.is_some()),
        queue: queue_observation(&queue),
        cache: status.cache.as_deref().map(cache_observation),
        close: status.cleanup.as_deref().map(close_observation),
    }
}
fn failure_availability(present: bool) -> FailureAvailability {
    if present {
        FailureAvailability::PresentDetailsUnavailable
    } else {
        FailureAvailability::Absent
    }
}
pub(super) fn queue_observation(snapshot: &player_core::jobs::Snapshot) -> QueueObservation {
    let mut by_state = JobStateCounts::default();
    let mut by_priority = PriorityCounts::default();
    // The scheduler retains at most MAX_ADMITTED_JOBS, including terminal results.
    for record in &snapshot.records {
        let state_count = match record.state {
            JobState::Queued => &mut by_state.queued,
            JobState::Running => &mut by_state.running,
            JobState::Retrying => &mut by_state.retrying,
            JobState::CancelRequested => &mut by_state.cancel_requested,
            JobState::Committing => &mut by_state.committing,
            JobState::Succeeded => &mut by_state.succeeded,
            JobState::Failed => &mut by_state.failed,
            JobState::Cancelled => &mut by_state.cancelled,
            JobState::Superseded => &mut by_state.superseded,
        };
        *state_count += 1;
        let priority_count = match record.spec.priority {
            Priority::P0ActiveUserRequest => &mut by_priority.p0_active_user_request,
            Priority::P1ActiveVideo => &mut by_priority.p1_active_video,
            Priority::P2VisibleNext => &mut by_priority.p2_visible_next,
            Priority::P3Background => &mut by_priority.p3_background,
        };
        *priority_count += 1;
    }
    QueueObservation {
        revision: snapshot.revision,
        closing: snapshot.closing,
        capacity: MAX_ADMITTED_JOBS as u16,
        retained_records: snapshot.records.len() as u16,
        by_state,
        by_priority,
        // The authoritative reservation includes terminal results awaiting consumption.
        reserved: snapshot.reserved,
    }
}
pub(super) fn cache_observation(snapshot: &player_cache::Snapshot) -> CacheObservation {
    // This is the last owner publication, not a fresh filesystem or lease scan.
    CacheObservation {
        epoch: snapshot.epoch,
        limits: snapshot.limits,
        categories: snapshot.categories,
        active_productions: snapshot.active_productions,
        active_read_leases: snapshot.active_read_leases,
        payload_actual_bytes: snapshot.payload_actual_bytes,
        payload_charged_bytes: snapshot.payload_charged_bytes,
        metadata_actual_bytes: snapshot.metadata_actual_bytes,
        metadata_reserved_bytes: snapshot.metadata_reserved_bytes,
        total_charged_bytes: snapshot.total_charged_bytes,
        unknown_entries_seen: snapshot.unknown_entries_seen,
        scan_incomplete: snapshot.scan_incomplete,
        root_usage_incomplete: snapshot.root_usage_incomplete,
        poisoned: snapshot.poisoned,
        closed: snapshot.closed,
    }
}
pub(super) fn close_observation(report: &player_cache::CloseReport) -> CloseObservation {
    let mut removals = RemovalCounts::default();
    let mut bytes = RemovalByteTotals::default();
    let mut first_removal_failure = None;
    // Cache reports are bounded by its 512 indexed entries. Keep all three byte
    // totals independent: a missing file can release charge without removing bytes.
    for outcome in &report.cleanup.outcomes {
        removals.outcomes += 1;
        match outcome.status {
            RemovalStatus::Removed => removals.removed += 1,
            RemovalStatus::Missing => removals.missing += 1,
            RemovalStatus::Deferred(DeferredReason::ActiveLease) => {
                removals.deferred_active_lease += 1
            }
            RemovalStatus::Deferred(DeferredReason::Cancelled) => removals.deferred_cancelled += 1,
            RemovalStatus::Deferred(DeferredReason::WorkLimit) => removals.deferred_work_limit += 1,
            RemovalStatus::Failed(failure) => {
                removals.failed += 1;
                first_removal_failure.get_or_insert(failure);
            }
        }
        bytes.charged_bytes_before += outcome.charged_bytes_before;
        bytes.physically_removed_bytes += outcome.physically_removed_bytes;
        bytes.released_charge_bytes += outcome.released_charge_bytes;
    }
    // Background retains successful or partial Close reports without provenance.
    // Preserve the published values after exit, including deferred lease charges.
    CloseObservation {
        removals,
        bytes,
        first_removal_failure,
        cancelled: report.cleanup.cancelled,
        remaining_retired_entries: report.cleanup.remaining_retired_entries,
        remaining_payload_charge_bytes: report.cleanup.remaining_payload_charge_bytes,
        active_read_leases: report.cleanup.active_read_leases,
        root_lock_retained_by_leases: report.root_lock_retained_by_leases,
    }
}
