use crate::{
    ArtifactId, Cache, CacheError, CleanupReport, DeferredReason, ErrorCode, PartialReport,
    RemovalOutcome, RemovalStatus, Stage,
};
use std::{
    fmt, fs,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const AGE: Duration = Duration::from_secs(3_888_000);
const MAX_VISITS: u16 = 32;
const MAX_VICTIMS: u16 = 32;
const WORK_TIME: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiryRequest {
    /// The usual 45 days.
    Start,
    /// Files made longer ago than this.
    StartOlder(Duration),
    Resume(ExpiryCursor),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ExpiryCursor {
    incarnation: u64,
    epoch: u64,
    sweep_wall_time: SystemTime,
    high_water_id: u64,
    last_settled_id: u64,
    age: Duration,
}

impl fmt::Debug for ExpiryCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExpiryCursor(..)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiryStop {
    SweepComplete,
    CandidateLimit,
    VictimLimit,
    TimeBudget,
    Cancelled,
    ClockUnavailable,
    ObsoleteCursor,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExpirySkips {
    pub leased: u16,
    pub recent: u16,
    pub metadata_unavailable: u16,
    pub invalid_payload: u16,
    pub invalid_time: u16,
}

#[derive(Clone, Debug)]
pub struct ExpiryReport {
    pub epoch: u64,
    pub visited_ready_entries: u16,
    pub logically_retired_ready_entries: u16,
    pub skipped: ExpirySkips,
    pub payload_charge_before: u64,
    pub payload_charge_after: u64,
    pub stop: ExpiryStop,
    pub next_cursor: Option<ExpiryCursor>,
    pub cleanup: CleanupReport,
}

#[derive(Debug)]
pub struct ExpiryError {
    pub error: CacheError,
    pub report: Box<ExpiryReport>,
}

impl fmt::Display for ExpiryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expiry: {}", self.error)
    }
}
impl std::error::Error for ExpiryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl Cache {
    pub fn expire_ready(
        &mut self,
        request: ExpiryRequest,
        cancelled: &AtomicBool,
    ) -> Result<ExpiryReport, ExpiryError> {
        let started = Instant::now();
        self.expire_ready_inner(request, cancelled, SystemTime::now, || started.elapsed())
    }

    fn expire_ready_inner(
        &mut self,
        request: ExpiryRequest,
        cancelled: &AtomicBool,
        mut wall: impl FnMut() -> SystemTime,
        mut elapsed: impl FnMut() -> Duration,
    ) -> Result<ExpiryReport, ExpiryError> {
        let mut progress = Progress {
            before: self.expiry_charge(),
            visited: 0,
            logical: 0,
            skipped: ExpirySkips::default(),
            cursor: None,
            outcomes: Vec::new(),
        };
        let initial_error = if self.closed {
            Some(crate::artifact::err(ErrorCode::Closed, Stage::Maintenance))
        } else if self.poisoned {
            Some(crate::artifact::err(ErrorCode::Corrupt, Stage::Maintenance))
        } else {
            self.recheck().err()
        };
        if let Some(error) = initial_error {
            return Err(self.expiry_error(progress, error));
        }
        if let ExpiryRequest::Resume(cursor) = request {
            let next_id = self.index["next_id"].as_u64().unwrap();
            if cursor.incarnation != self.incarnation
                || cursor.epoch != self.epoch()
                || cursor.high_water_id >= next_id
                || cursor.last_settled_id > cursor.high_water_id
            {
                return Ok(self.expiry_report(progress, ExpiryStop::ObsoleteCursor));
            }
            progress.cursor = Some(cursor);
        }
        let sample = wall();
        if !self.expiry_observe_wall(sample) {
            return Ok(self.expiry_report(progress, ExpiryStop::ClockUnavailable));
        }
        if progress.cursor.is_none() {
            progress.cursor = Some(ExpiryCursor {
                incarnation: self.incarnation,
                epoch: self.epoch(),
                sweep_wall_time: sample,
                high_water_id: self.index["next_id"].as_u64().unwrap() - 1,
                last_settled_id: 0,
                age: match request {
                    ExpiryRequest::StartOlder(age) => age,
                    ExpiryRequest::Start | ExpiryRequest::Resume(_) => AGE,
                },
            });
        }
        let cursor = progress.cursor.unwrap();
        if sample < cursor.sweep_wall_time {
            return Ok(self.expiry_report(progress, ExpiryStop::ClockUnavailable));
        }
        // The catalog is already validated and bounded to 512 rows. No directory scan.
        let mut ids: Vec<_> = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["state"] == "ready")
            .map(crate::artifact::id)
            .filter(|id| *id > cursor.last_settled_id && *id <= cursor.high_water_id)
            .collect();
        ids.sort_unstable();
        let mut candidates = ids.into_iter().peekable();
        loop {
            if let Some(stop) = expiry_boundary(cancelled, elapsed()) {
                return Ok(self.expiry_report(progress, stop));
            }
            if candidates.peek().is_none() {
                return Ok(self.expiry_report(progress, ExpiryStop::SweepComplete));
            }
            if progress.logical >= MAX_VICTIMS {
                return Ok(self.expiry_report(progress, ExpiryStop::VictimLimit));
            }
            if progress.visited >= MAX_VISITS {
                return Ok(self.expiry_report(progress, ExpiryStop::CandidateLimit));
            }
            let n = candidates.next().unwrap();
            progress.visited += 1;

            if let Some(stop) = expiry_boundary(cancelled, elapsed()) {
                return Ok(self.expiry_report(progress, stop));
            }
            if !self.expiry_observe_wall(wall()) {
                return Ok(self.expiry_report(progress, ExpiryStop::ClockUnavailable));
            }
            let Some(i) = self.index["entries"]
                .as_array()
                .unwrap()
                .iter()
                .position(|row| crate::artifact::id(row) == n && row["state"] == "ready")
            else {
                progress.settle(n);
                continue;
            };
            if self
                .leases
                .get(&n)
                .is_some_and(|lease| lease.load(Ordering::Acquire) > 0)
            {
                progress.skipped.leased += 1;
                progress.settle(n);
                continue;
            }
            if self.index["entries"][i]["file"] != "blob" {
                progress.skipped.invalid_payload += 1;
                progress.settle(n);
                continue;
            }
            if let Err(error) = self.recheck() {
                return Err(self.expiry_error(progress, error));
            }
            let metadata = match fs::symlink_metadata(self.root.join(format!("{n:016x}.blob"))) {
                Ok(metadata) => metadata,
                Err(_) => {
                    if let Err(error) = self.recheck() {
                        return Err(self.expiry_error(progress, error));
                    }
                    progress.skipped.metadata_unavailable += 1;
                    progress.settle(n);
                    continue;
                }
            };
            if crate::ownership::checked_metadata(&metadata, false).is_err()
                || metadata.len() != self.index["entries"][i]["length"].as_u64().unwrap()
            {
                progress.skipped.invalid_payload += 1;
                progress.settle(n);
                continue;
            }
            let modified = match metadata.modified() {
                Ok(modified) => modified,
                Err(_) => {
                    progress.skipped.metadata_unavailable += 1;
                    progress.settle(n);
                    continue;
                }
            };
            let age = cursor.sweep_wall_time.duration_since(modified);
            if modified.duration_since(UNIX_EPOCH).is_err() || age.is_err() {
                progress.skipped.invalid_time += 1;
                progress.settle(n);
                continue;
            }
            if age.unwrap() <= cursor.age {
                progress.skipped.recent += 1;
                progress.settle(n);
                continue;
            }
            // Recheck all cooperative authorities next to publication; a stopped
            // candidate has been visited but has not settled its cursor position.
            if let Some(stop) = expiry_boundary(cancelled, elapsed()) {
                return Ok(self.expiry_report(progress, stop));
            }
            if !self.expiry_observe_wall(wall()) {
                return Ok(self.expiry_report(progress, ExpiryStop::ClockUnavailable));
            }
            let charge = self.index["entries"][i]["charge"].as_u64().unwrap();
            let mut next = self.index.clone();
            next["entries"][i]["state"] = "retired".into();
            if let Err(error) = self.persist(next) {
                return Err(self.expiry_error(progress, error));
            }
            progress.logical += 1;
            progress.settle(n);

            if let Some(stop) = expiry_boundary(cancelled, elapsed()) {
                let reason = if stop == ExpiryStop::Cancelled {
                    DeferredReason::Cancelled
                } else {
                    DeferredReason::WorkLimit
                };
                progress.outcomes.push(RemovalOutcome {
                    id: ArtifactId(n),
                    status: RemovalStatus::Deferred(reason),
                    charged_bytes_before: charge,
                    physically_removed_bytes: 0,
                    released_charge_bytes: 0,
                });
                return Ok(self.expiry_report(progress, stop));
            }
            match self.cleanup(1, cancelled, Some(n)) {
                Ok(cleanup) => {
                    progress.outcomes.extend(cleanup.outcomes);
                    if cleanup.cancelled {
                        progress.outcomes.push(RemovalOutcome {
                            id: ArtifactId(n),
                            status: RemovalStatus::Deferred(DeferredReason::Cancelled),
                            charged_bytes_before: charge,
                            physically_removed_bytes: 0,
                            released_charge_bytes: 0,
                        });
                        return Ok(self.expiry_report(progress, ExpiryStop::Cancelled));
                    }
                }
                Err(error) => {
                    if let Some(PartialReport::Cleanup(cleanup)) = error.partial.as_deref() {
                        progress.outcomes.extend(cleanup.outcomes.iter().copied());
                    }
                    return Err(self.expiry_error(progress, error));
                }
            }
        }
    }

    fn expiry_observe_wall(&mut self, sample: SystemTime) -> bool {
        if !matches!(sample.duration_since(UNIX_EPOCH), Ok(age) if age >= AGE)
            || self
                .expiry_latest_wall
                .is_some_and(|latest| sample < latest)
        {
            return false;
        }
        self.expiry_latest_wall = Some(sample);
        true
    }

    fn expiry_charge(&self) -> u64 {
        self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["charge"].as_u64().unwrap())
            .sum()
    }

    fn expiry_report(&self, progress: Progress, stop: ExpiryStop) -> ExpiryReport {
        let next_cursor = progress.cursor.filter(|cursor| {
            !matches!(stop, ExpiryStop::SweepComplete | ExpiryStop::ObsoleteCursor)
                && self.index["entries"].as_array().unwrap().iter().any(|row| {
                    let id = crate::artifact::id(row);
                    row["state"] == "ready"
                        && id > cursor.last_settled_id
                        && id <= cursor.high_water_id
                })
        });
        let cleanup = self.cleanup_report(progress.outcomes, stop == ExpiryStop::Cancelled);
        ExpiryReport {
            epoch: self.epoch(),
            visited_ready_entries: progress.visited,
            logically_retired_ready_entries: progress.logical,
            skipped: progress.skipped,
            payload_charge_before: progress.before,
            payload_charge_after: cleanup.remaining_payload_charge_bytes,
            stop,
            next_cursor,
            cleanup,
        }
    }

    fn expiry_error(&self, progress: Progress, error: CacheError) -> ExpiryError {
        ExpiryError {
            error,
            report: Box::new(self.expiry_report(progress, ExpiryStop::Failed)),
        }
    }
}

struct Progress {
    before: u64,
    visited: u16,
    logical: u16,
    skipped: ExpirySkips,
    cursor: Option<ExpiryCursor>,
    outcomes: Vec<RemovalOutcome>,
}
impl Progress {
    fn settle(&mut self, id: u64) {
        self.cursor.as_mut().unwrap().last_settled_id = id;
    }
}
fn expiry_boundary(cancelled: &AtomicBool, elapsed: Duration) -> Option<ExpiryStop> {
    if cancelled.load(Ordering::Acquire) {
        Some(ExpiryStop::Cancelled)
    } else if elapsed >= WORK_TIME {
        Some(ExpiryStop::TimeBudget)
    } else {
        None
    }
}
