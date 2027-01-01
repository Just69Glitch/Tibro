//! Pathless latest Client clear observations; D1 observations remain unchanged.
use super::{BackgroundDiagnostics, Client, RemovalByteTotals, RemovalCounts, Shared};
use player_cache::{
    CleanupReport, ClearReport, DeferredReason, ErrorCode, FileFailure, PartialReport,
    RemovalStatus, Stage,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoFailureCause {
    pub kind: std::io::ErrorKind,
    pub raw_os_error: Option<i32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheFailureCause {
    pub code: ErrorCode,
    pub stage: Stage,
    pub io: Option<IoFailureCause>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CleanupObservation {
    pub removals: RemovalCounts,
    pub bytes: RemovalByteTotals,
    pub first_removal_failure: Option<FileFailure>,
    pub cancelled: bool,
    pub remaining_retired_entries: u16,
    pub remaining_payload_charge_bytes: u64,
    pub active_read_leases: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClearReportObservation {
    pub epoch: u64,
    pub logically_invalidated: bool,
    pub invalidated_ready_entries: u16,
    pub invalidated_productions: u16,
    pub cancelled: bool,
    pub cleanup: CleanupObservation,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearOutcomeResult {
    Finished(ClearReportObservation),
    Failed {
        cause: CacheFailureCause,
        report: Option<ClearReportObservation>,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClearOutcome {
    pub cache_fence: u64,
    pub result: ClearOutcomeResult,
}
#[derive(Clone, Debug)]
pub struct CacheControlDiagnostics {
    pub background: BackgroundDiagnostics,
    pub cache_fence: u64,
    pub clear_pending: bool,
    pub latest_clear: Option<ClearOutcome>,
}
pub(super) fn observe(client: &Client) -> CacheControlDiagnostics {
    let (cache_fence, clear_pending, latest_clear) = {
        let gate = client.shared.lock();
        (gate.fences.cache, gate.clear_pending, gate.latest_clear)
    };
    // The wrapper metadata is one gate sample. D1's lifecycle/cache samples are
    // deliberately separate and never nest this gate with an owner lock.
    CacheControlDiagnostics {
        background: client.background_diagnostics(),
        cache_fence,
        clear_pending,
        latest_clear,
    }
}
pub(super) fn outcome_observation(fence: u64, result: &player_jobs::ClearResult) -> ClearOutcome {
    let result = match result {
        player_jobs::ClearResult::Finished(report) => {
            ClearOutcomeResult::Finished(clear_report(report))
        }
        player_jobs::ClearResult::Failed(error) => ClearOutcomeResult::Failed {
            cause: CacheFailureCause {
                code: error.code,
                stage: error.stage,
                io: error.io_error.as_ref().map(|error| IoFailureCause {
                    kind: error.kind(),
                    raw_os_error: error.raw_os_error(),
                }),
            },
            report: match error.partial.as_deref() {
                Some(PartialReport::Clear(report)) => Some(clear_report(report)),
                _ => None,
            },
        },
    };
    ClearOutcome {
        cache_fence: fence,
        result,
    }
}
pub(super) fn retain_clear_outcome(shared: &Shared, fence: u64, result: &player_jobs::ClearResult) {
    // Reduce the bounded owned report before acquiring the public gate. The
    // retained scalar is historical and must not acknowledge or revive intent.
    let outcome = outcome_observation(fence, result);
    let mut gate = shared.lock();
    if gate
        .latest_clear
        .is_none_or(|previous| previous.cache_fence < fence)
    {
        gate.latest_clear = Some(outcome);
    }
}

fn clear_report(report: &ClearReport) -> ClearReportObservation {
    ClearReportObservation {
        epoch: report.epoch,
        logically_invalidated: report.logically_invalidated,
        invalidated_ready_entries: report.invalidated_ready_entries,
        invalidated_productions: report.invalidated_productions,
        cancelled: report.cancelled,
        cleanup: cleanup_report(&report.cleanup),
    }
}

fn cleanup_report(report: &CleanupReport) -> CleanupObservation {
    let mut removals = RemovalCounts::default();
    let mut bytes = RemovalByteTotals::default();
    let mut first_removal_failure = None;
    for outcome in &report.outcomes {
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
    CleanupObservation {
        removals,
        bytes,
        first_removal_failure,
        cancelled: report.cancelled,
        remaining_retired_entries: report.remaining_retired_entries,
        remaining_payload_charge_bytes: report.remaining_payload_charge_bytes,
        active_read_leases: report.active_read_leases,
    }
}
