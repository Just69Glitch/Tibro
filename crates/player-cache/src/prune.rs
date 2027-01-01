//! Explicit bounded Ready-artifact pruning; no automatic retention policy.
use crate::{
    ArtifactId, Cache, CacheError, CleanupReport, DeferredReason, ErrorCode, PartialReport,
    RemovalOutcome, RemovalStatus, Stage,
};
use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub const MAX_PRUNE_VICTIMS: usize = 32;
/// The cache holds 512 files whatever their size, and refuses the next one. Clearing up leaves
/// room for some more.
pub const FULL_ENTRIES: usize = crate::MAX_ENTRIES - 64;
pub const MAX_PRUNE_WORK_TIME: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneRequest {
    pub target_payload_charge_bytes: u64,
    pub max_victims: usize,
    pub work_time: Duration,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PruneStop {
    TargetMet,
    VictimLimit,
    TimeBudget,
    Cancelled,
    NoEligibleVictims,
    Failed,
}
#[derive(Clone, Debug)]
pub struct PruneReport {
    pub request: PruneRequest,
    pub epoch: u64,
    pub payload_charge_before: u64,
    pub payload_charge_after: u64,
    pub target_met: bool,
    pub logically_retired_ready_entries: u16,
    pub stop: PruneStop,
    pub cleanup: CleanupReport,
}
#[derive(Debug)]
pub struct PruneError {
    pub error: CacheError,
    pub report: Box<PruneReport>,
}
impl fmt::Display for PruneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "prune: {}", self.error)
    }
}
impl std::error::Error for PruneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl Cache {
    pub fn prune_ready(
        &mut self,
        request: PruneRequest,
        cancelled: &AtomicBool,
    ) -> Result<PruneReport, PruneError> {
        self.prune_ready_inner(request, cancelled)
    }
    fn prune_ready_inner(
        &mut self,
        request: PruneRequest,
        cancelled: &AtomicBool,
    ) -> Result<PruneReport, PruneError> {
        let clock = PruneClock::real();
        self.prune_ready_with_clock(request, cancelled, &clock)
    }
    fn prune_ready_with_clock(
        &mut self,
        request: PruneRequest,
        cancelled: &AtomicBool,
        clock: &PruneClock,
    ) -> Result<PruneReport, PruneError> {
        let before = self.prune_payload_charge();
        let mut logical = 0;
        let mut outcomes = Vec::new();
        let invalid = request.max_victims == 0
            || request.max_victims > MAX_PRUNE_VICTIMS
            || request.work_time < Duration::from_millis(1)
            || request.work_time > MAX_PRUNE_WORK_TIME;
        let initial_error = if invalid {
            Some(crate::invalid(ErrorCode::Invalid))
        } else if self.closed {
            Some(crate::artifact::err(ErrorCode::Closed, Stage::Maintenance))
        } else if self.poisoned {
            Some(crate::artifact::err(ErrorCode::Corrupt, Stage::Maintenance))
        } else {
            None
        };
        if let Some(error) = initial_error {
            return Err(PruneError {
                error,
                report: Box::new(self.prune_report(
                    request,
                    before,
                    logical,
                    PruneStop::Failed,
                    outcomes,
                )),
            });
        }

        // This is the validated index's allocation sequence, independent of commit
        // order or filesystem enumeration. No source capture or root scan is needed.
        let mut ids: Vec<u64> = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["state"] == "ready")
            .map(crate::artifact::id)
            .collect();
        ids.sort_unstable();
        let mut candidates = ids.into_iter();
        loop {
            if let Some(stop) = self.prune_boundary(request, logical, clock, cancelled) {
                return Ok(self.prune_report(request, before, logical, stop, outcomes));
            }
            let Some(n) = candidates.next() else {
                return Ok(self.prune_report(
                    request,
                    before,
                    logical,
                    PruneStop::NoEligibleVictims,
                    outcomes,
                ));
            };
            if self.prune_ready_row(n).is_none() {
                continue;
            }

            // A cooperative boundary is also checked after the authorization seam;
            // no mutation may start after already observed cancellation/exhaustion.
            if let Some(stop) = self.prune_boundary(request, logical, clock, cancelled) {
                return Ok(self.prune_report(request, before, logical, stop, outcomes));
            }
            let Some(i) = self.prune_ready_row(n) else {
                continue;
            };
            let charge = self.index["entries"][i]["charge"].as_u64().unwrap();
            let mut next = self.index.clone();
            next["entries"][i]["state"] = "retired".into();
            if let Err(error) = self.persist(next) {
                return Err(PruneError {
                    error,
                    report: Box::new(self.prune_report(
                        request,
                        before,
                        logical,
                        PruneStop::Failed,
                        outcomes,
                    )),
                });
            }
            logical += 1;

            // Once retired, a victim remains charged until indexed cleanup commits.
            // The victim limit does not suppress cleanup of that last admitted row.
            let deferred = if cancelled.load(Ordering::Acquire) {
                Some((PruneStop::Cancelled, DeferredReason::Cancelled))
            } else if clock.elapsed() >= request.work_time {
                Some((PruneStop::TimeBudget, DeferredReason::WorkLimit))
            } else {
                None
            };
            if let Some((stop, reason)) = deferred {
                outcomes.push(prune_deferred(n, charge, reason));
                return Ok(self.prune_report(request, before, logical, stop, outcomes));
            }
            match self.cleanup(1, cancelled, Some(n)) {
                Ok(cleanup) => {
                    outcomes.extend(cleanup.outcomes);
                    if cleanup.cancelled {
                        // Cancellation can race the call's first boundary. The
                        // selected retired row is still this request's victim.
                        outcomes.push(prune_deferred(n, charge, DeferredReason::Cancelled));
                        return Ok(self.prune_report(
                            request,
                            before,
                            logical,
                            PruneStop::Cancelled,
                            outcomes,
                        ));
                    }
                }
                Err(error) => {
                    // Preserve the underlying partial report, including a real
                    // unlink whose row-removal publication failed. Only the new
                    // request-wide report aggregates earlier victims as well.
                    if let Some(PartialReport::Cleanup(cleanup)) = error.partial.as_deref() {
                        outcomes.extend(cleanup.outcomes.iter().copied());
                    }
                    return Err(PruneError {
                        error,
                        report: Box::new(self.prune_report(
                            request,
                            before,
                            logical,
                            PruneStop::Failed,
                            outcomes,
                        )),
                    });
                }
            }
        }
    }

    fn prune_payload_charge(&self) -> u64 {
        self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["charge"].as_u64().unwrap())
            .sum()
    }

    fn prune_target_met(&self, request: PruneRequest) -> bool {
        self.prune_payload_charge() <= request.target_payload_charge_bytes
            && self.index["entries"].as_array().unwrap().len() <= FULL_ENTRIES
    }

    fn prune_ready_row(&self, n: u64) -> Option<usize> {
        if self
            .leases
            .get(&n)
            .is_some_and(|leases| leases.load(Ordering::Acquire) > 0)
        {
            return None;
        }
        self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .position(|row| crate::artifact::id(row) == n && row["state"] == "ready")
    }

    fn prune_boundary(
        &self,
        request: PruneRequest,
        logical: u16,
        clock: &PruneClock,
        cancelled: &AtomicBool,
    ) -> Option<PruneStop> {
        if cancelled.load(Ordering::Acquire) {
            Some(PruneStop::Cancelled)
        } else if self.prune_target_met(request) {
            Some(PruneStop::TargetMet)
        } else if usize::from(logical) >= request.max_victims {
            Some(PruneStop::VictimLimit)
        } else if clock.elapsed() >= request.work_time {
            Some(PruneStop::TimeBudget)
        } else {
            None
        }
    }

    fn prune_report(
        &self,
        request: PruneRequest,
        before: u64,
        logical: u16,
        stop: PruneStop,
        outcomes: Vec<RemovalOutcome>,
    ) -> PruneReport {
        let cleanup = self.cleanup_report(outcomes, stop == PruneStop::Cancelled);
        let after = cleanup.remaining_payload_charge_bytes;
        PruneReport {
            request,
            epoch: self.epoch(),
            payload_charge_before: before,
            payload_charge_after: after,
            target_met: self.prune_target_met(request),
            logically_retired_ready_entries: logical,
            stop,
            cleanup,
        }
    }
}

// Production and the default test entry always use the actual operation clock.
// Only this module's explicitly controlled count oracle can select a test clock.
struct PruneClock {
    started: Instant,
}
impl PruneClock {
    fn real() -> Self {
        Self {
            started: Instant::now(),
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

fn prune_deferred(n: u64, charge: u64, reason: DeferredReason) -> RemovalOutcome {
    RemovalOutcome {
        id: ArtifactId(n),
        status: RemovalStatus::Deferred(reason),
        charged_bytes_before: charge,
        physically_removed_bytes: 0,
        released_charge_bytes: 0,
    }
}
