//! Bounded, portable cooperative job scheduling. Callers own producer cleanup and time.
use std::time::{Duration, Instant};
pub const MAX_ADMITTED_JOBS: usize = 32;
pub const WORKER_COUNT: usize = 1;
pub const MAX_STEP_WRITE_BYTES: usize = 65_536;
pub const HIGH_PRIORITY_BURST: u8 = 4;
pub const MAX_ATTEMPTS: u8 = 2;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceKey(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootEpoch(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Correlation {
    pub consumer: u64,
    pub request_generation: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    P0ActiveUserRequest,
    P1ActiveVideo,
    P2VisibleNext,
    P3Background,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Reservation {
    pub working_bytes: u64,
    pub temporary_bytes: u64,
    pub result_bytes: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_working_bytes: u64,
    pub max_temporary_bytes: u64,
    pub max_result_bytes: u64,
    pub max_attempt_elapsed: Duration,
    pub max_job_elapsed: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_working_bytes: 134_217_728,
            max_temporary_bytes: 134_217_728,
            max_result_bytes: 32_768,
            max_attempt_elapsed: Duration::from_secs(30),
            max_job_elapsed: Duration::from_secs(60),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSpec {
    pub source: SourceKey,
    pub priority: Priority,
    pub correlation: Correlation,
    pub epoch: RootEpoch,
    pub reservation: Reservation,
    pub max_attempts: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Retrying,
    CancelRequested,
    Committing,
    Succeeded,
    Failed,
    Cancelled,
    Superseded,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Indeterminate,
    Units { done: u64, total: u64 },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    Transient,
    Permanent,
    ResourceLimit,
    SourceChanged,
    Deadline,
    Cleanup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalOutcome {
    Succeeded,
    Failed(FailureClass),
    Cancelled,
    Superseded,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelDisposition {
    Accepted,
    AlreadyRequested,
    TooLate,
    Terminal,
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionError {
    Busy,
    Closed,
    Invalid,
    StaleEpoch,
    OverBudget,
    IdExhausted,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionError {
    Unknown,
    WrongState,
    CancelPending,
    Deadline,
    OverBudget,
    Invalid,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchKind {
    Step,
    Cleanup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dispatch {
    pub id: JobId,
    pub kind: DispatchKind,
    pub attempt: u8,
    pub fresh_attempt: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureDisposition {
    RetryQueued,
    Terminal(TerminalOutcome),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobRecord {
    pub id: JobId,
    pub spec: JobSpec,
    pub state: JobState,
    pub progress: Progress,
    pub attempts: u8,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalRecord {
    pub job: JobRecord,
    pub outcome: TerminalOutcome,
    pub result_bytes: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: u64,
    pub records: Vec<JobRecord>,
    pub reserved: Reservation,
    pub closing: bool,
}

use std::sync::atomic::{AtomicU64, Ordering};
static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

struct Entry {
    job: JobRecord,
    admitted: Instant,
    attempt_started: Option<Instant>,
    not_before: Option<Instant>,
    turn: u64,
    held: bool,
    stop: Option<TerminalOutcome>,
    terminal: Option<TerminalOutcome>,
    result_charge: u64,
}

/// Policy only. Finishing a dispatch asserts the caller has dropped its producer
/// and cleaned up or transferred partial ownership. No filesystem proof lives here.
pub struct Scheduler {
    limits: Limits,
    epoch: RootEpoch,
    entries: Vec<Entry>,
    sources: [Vec<SourceKey>; 4],
    outstanding: Option<Dispatch>,
    next_turn: u64,
    burst: u8,
    revision: u64,
    closing: bool,
}
impl Scheduler {
    pub fn new(limits: Limits, epoch: RootEpoch) -> Result<Self, AdmissionError> {
        if limits.max_working_bytes == 0
            || limits.max_temporary_bytes == 0
            || limits.max_result_bytes == 0
            || limits.max_attempt_elapsed.is_zero()
            || limits.max_job_elapsed.is_zero()
            || limits.max_attempt_elapsed > limits.max_job_elapsed
        {
            return Err(AdmissionError::Invalid);
        }
        Ok(Self {
            limits,
            epoch,
            entries: Vec::with_capacity(MAX_ADMITTED_JOBS),
            sources: std::array::from_fn(|_| Vec::new()),
            outstanding: None,
            next_turn: 0,
            burst: 0,
            revision: 0,
            closing: false,
        })
    }
    pub fn admit(&mut self, spec: JobSpec, now: Instant) -> Result<JobId, AdmissionError> {
        if self.closing {
            return Err(AdmissionError::Closed);
        }
        if spec.epoch != self.epoch {
            return Err(AdmissionError::StaleEpoch);
        }
        let r = spec.reservation;
        if r.working_bytes == 0
            || r.result_bytes == 0
            || !(1..=MAX_ATTEMPTS).contains(&spec.max_attempts)
        {
            return Err(AdmissionError::Invalid);
        }
        if self.entries.len() == MAX_ADMITTED_JOBS {
            return Err(AdmissionError::Busy);
        }
        if r.working_bytes > self.limits.max_working_bytes
            || r.temporary_bytes > self.limits.max_temporary_bytes
            || self
                .reserved()
                .result_bytes
                .checked_add(r.result_bytes)
                .is_none_or(|n| n > self.limits.max_result_bytes)
        {
            return Err(AdmissionError::OverBudget);
        }
        if self.revision == u64::MAX {
            return Err(AdmissionError::IdExhausted);
        }
        let id = allocate_id(&NEXT_JOB_ID)?;
        let turn = self.turn();
        let source_list = &mut self.sources[rank(spec.priority)];
        if !source_list.contains(&spec.source) {
            source_list.push(spec.source);
        }
        self.entries.push(Entry {
            result_charge: r.result_bytes,
            job: JobRecord {
                id,
                spec,
                state: JobState::Queued,
                progress: Progress::Indeterminate,
                attempts: 0,
            },
            admitted: now,
            attempt_started: None,
            not_before: None,
            turn,
            held: false,
            stop: None,
            terminal: None,
        });
        self.bump();
        Ok(id)
    }
    pub fn next(&mut self, now: Instant) -> Option<Dispatch> {
        if self.outstanding.is_some() {
            return None;
        }
        for i in 0..self.entries.len() {
            self.expire(i, now);
        }
        // Cleanup cannot consume or reset the normal dispatch burst.
        if let Some(i) = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.terminal.is_none() && e.stop.is_some())
            .min_by_key(|(_, e)| (e.turn, e.job.id.0))
            .map(|(i, _)| i)
        {
            let d = Dispatch {
                id: self.entries[i].job.id,
                kind: DispatchKind::Cleanup,
                attempt: self.entries[i].job.attempts,
                fresh_attempt: false,
            };
            self.outstanding = Some(d);
            self.bump();
            return Some(d);
        }
        let eligible: Vec<usize> = (0..self.entries.len())
            .filter(|&i| self.eligible(i, now))
            .collect();
        let best = eligible
            .iter()
            .map(|&i| rank(self.entries[i].job.spec.priority))
            .min()?;
        let lower = eligible
            .iter()
            .copied()
            .filter(|&i| rank(self.entries[i].job.spec.priority) > best)
            .min_by_key(|&i| (self.entries[i].turn, self.entries[i].job.id.0));
        let forced = self.burst >= HIGH_PRIORITY_BURST && lower.is_some();
        let i = if forced {
            lower?
        } else {
            let source = self.sources[best].iter().copied().find(|source| {
                eligible.iter().any(|&i| {
                    rank(self.entries[i].job.spec.priority) == best
                        && self.entries[i].job.spec.source == *source
                })
            })?;
            let i = eligible
                .iter()
                .copied()
                .filter(|&i| {
                    rank(self.entries[i].job.spec.priority) == best
                        && self.entries[i].job.spec.source == source
                })
                .min_by_key(|&i| (self.entries[i].turn, self.entries[i].job.id.0))?;
            let list = &mut self.sources[best];
            let pos = list.iter().position(|s| *s == source)?;
            list.remove(pos);
            list.push(source);
            i
        };
        if forced || lower.is_none() {
            self.burst = 0;
        } else {
            self.burst += 1;
        }
        let e = &mut self.entries[i];
        e.not_before = None;
        let fresh_attempt = e.attempt_started.is_none();
        if fresh_attempt {
            e.job.attempts += 1;
            e.attempt_started = Some(now);
            e.held = true;
        }
        e.job.state = JobState::Running;
        let d = Dispatch {
            id: e.job.id,
            kind: DispatchKind::Step,
            attempt: e.job.attempts,
            fresh_attempt,
        };
        self.outstanding = Some(d);
        self.bump();
        Some(d)
    }
    pub fn yield_job(&mut self, id: JobId, now: Instant) -> Result<(), TransitionError> {
        self.yield_until(id, now, now)
    }
    /// Return the current step, retaining resources and original elapsed clocks.
    /// Stops and deadlines are never delayed by this normal-work eligibility time.
    pub fn yield_until(
        &mut self,
        id: JobId,
        now: Instant,
        not_before: Instant,
    ) -> Result<(), TransitionError> {
        let i = self.index(id)?;
        self.require_step(i)?;
        if !matches!(
            self.entries[i].job.state,
            JobState::Running | JobState::CancelRequested
        ) {
            return Err(TransitionError::WrongState);
        }
        self.outstanding = None;
        self.expire(i, now);
        let turn = self.turn();
        self.entries[i].turn = turn;
        self.entries[i].not_before =
            (not_before > now && self.entries[i].stop.is_none()).then_some(not_before);
        self.bump();
        Ok(())
    }
    /// Earliest useful re-evaluation, for a caller with no outstanding dispatch.
    /// A blocked queued job contributes its deadline, not a zero eligibility wake.
    pub fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        if self.outstanding.is_some() {
            return None;
        }
        let mut wake = None;
        for (i, e) in self.entries.iter().enumerate() {
            if e.terminal.is_some() {
                continue;
            }
            if e.stop.is_some() || self.expired(i, now) || self.eligible(i, now) {
                return Some(Duration::ZERO);
            }
            let job = self
                .limits
                .max_job_elapsed
                .saturating_sub(now.saturating_duration_since(e.admitted));
            let attempt = e
                .attempt_started
                .map(|start| {
                    self.limits
                        .max_attempt_elapsed
                        .saturating_sub(now.saturating_duration_since(start))
                })
                .unwrap_or(job);
            let mut remaining = job.min(attempt);
            if self.resources_fit(i)
                && let Some(due) = e.not_before
            {
                remaining = remaining.min(due.saturating_duration_since(now));
            }
            wake = Some(wake.map_or(remaining, |previous: Duration| previous.min(remaining)));
        }
        wake
    }
    pub fn progress(&mut self, id: JobId, value: Progress) -> Result<(), TransitionError> {
        let i = self.index(id)?;
        if self.entries[i].stop.is_some() && self.entries[i].terminal.is_none() {
            return Err(TransitionError::CancelPending);
        }
        if self.entries[i].job.state != JobState::Running {
            return Err(TransitionError::WrongState);
        }
        if let Progress::Units { done, total } = value
            && (total == 0 || done >= total)
        {
            return Err(TransitionError::Invalid);
        }
        self.entries[i].job.progress = value;
        self.bump();
        Ok(())
    }
    pub fn cancel(&mut self, id: JobId) -> CancelDisposition {
        let Ok(i) = self.index(id) else {
            return CancelDisposition::Unknown;
        };
        let e = &self.entries[i];
        if e.terminal.is_some() {
            return CancelDisposition::Terminal;
        }
        if e.job.state == JobState::Committing {
            return CancelDisposition::TooLate;
        }
        if e.stop.is_some() {
            return CancelDisposition::AlreadyRequested;
        }
        self.request_stop(i, TerminalOutcome::Cancelled);
        CancelDisposition::Accepted
    }
    pub fn begin_commit(&mut self, id: JobId, now: Instant) -> Result<(), TransitionError> {
        let i = self.index(id)?;
        self.require_step(i)?;
        if self.entries[i].stop.is_some() {
            return Err(TransitionError::CancelPending);
        }
        if self.entries[i].job.state != JobState::Running {
            return Err(TransitionError::WrongState);
        }
        if self.expired(i, now) {
            self.expire(i, now);
            return Err(TransitionError::Deadline);
        }
        if self.entries[i].job.spec.epoch != self.epoch {
            return Err(TransitionError::Invalid);
        }
        self.entries[i].job.state = JobState::Committing;
        self.bump();
        Ok(())
    }
    /// Caller guarantees the actual artifact has been verified and committed.
    pub fn finish_success(&mut self, id: JobId, result_bytes: u64) -> Result<(), TransitionError> {
        let i = self.index(id)?;
        self.require_step(i)?;
        if self.entries[i].job.state != JobState::Committing {
            return Err(TransitionError::WrongState);
        }
        if result_bytes > self.entries[i].job.spec.reservation.result_bytes {
            return Err(TransitionError::OverBudget);
        }
        if let Progress::Units { total, .. } = self.entries[i].job.progress {
            self.entries[i].job.progress = Progress::Units { done: total, total };
        }
        self.settle(i, TerminalOutcome::Succeeded, result_bytes);
        Ok(())
    }
    /// Producer drop and partial cleanup/ownership transfer must precede this call.
    pub fn finish_failure(
        &mut self,
        id: JobId,
        error: FailureClass,
        now: Instant,
    ) -> Result<FailureDisposition, TransitionError> {
        let i = self.index(id)?;
        if self.outstanding.is_none_or(|d| d.id != id) {
            return Err(TransitionError::WrongState);
        }
        if !matches!(
            self.entries[i].job.state,
            JobState::Running | JobState::CancelRequested | JobState::Committing
        ) {
            return Err(TransitionError::WrongState);
        }
        // A commit is already linearized; stop requests cannot retroactively win.
        // Its error can still be Deadline, and must not retry an expired job.
        if self.entries[i].job.state != JobState::Committing {
            self.expire(i, now);
        }
        if let Some(outcome) = self.entries[i].stop {
            let charge = self.entries[i].result_charge;
            self.settle(i, outcome, charge);
            return Ok(FailureDisposition::Terminal(outcome));
        }
        let expired = self.expired(i, now);
        let e = &self.entries[i];
        if error == FailureClass::Transient
            && !expired
            && !self.closing
            && e.job.spec.epoch == self.epoch
            && e.job.attempts < e.job.spec.max_attempts
        {
            self.outstanding = None;
            let turn = self.turn();
            let e = &mut self.entries[i];
            e.held = false;
            e.attempt_started = None;
            e.not_before = None;
            e.turn = turn;
            e.job.state = JobState::Retrying;
            e.job.progress = Progress::Indeterminate;
            self.bump();
            return Ok(FailureDisposition::RetryQueued);
        }
        let outcome = TerminalOutcome::Failed(if expired {
            FailureClass::Deadline
        } else {
            error
        });
        let charge = self.entries[i].result_charge;
        self.settle(i, outcome, charge);
        Ok(FailureDisposition::Terminal(outcome))
    }
    /// Producer drop and partial cleanup/ownership transfer must precede this call.
    pub fn finish_stopped(&mut self, id: JobId) -> Result<TerminalOutcome, TransitionError> {
        let i = self.index(id)?;
        if self.outstanding.is_none_or(|d| d.id != id) {
            return Err(TransitionError::WrongState);
        }
        let outcome = self.entries[i].stop.ok_or(TransitionError::WrongState)?;
        let charge = self.entries[i].result_charge;
        self.settle(i, outcome, charge);
        Ok(outcome)
    }
    pub fn advance_epoch(&mut self, epoch: RootEpoch) -> Result<(), TransitionError> {
        if epoch.0 <= self.epoch.0 {
            return Err(TransitionError::Invalid);
        }
        if self.outstanding.is_some() {
            return Err(TransitionError::WrongState);
        }
        self.epoch = epoch;
        for i in 0..self.entries.len() {
            if self.entries[i].terminal.is_none() && self.entries[i].job.spec.epoch != epoch {
                self.request_stop(i, TerminalOutcome::Superseded);
            }
        }
        self.bump();
        Ok(())
    }
    pub fn close(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        for i in 0..self.entries.len() {
            if self.entries[i].terminal.is_none()
                && self.entries[i].job.state != JobState::Committing
            {
                self.request_stop(i, TerminalOutcome::Cancelled);
            }
        }
        self.bump();
    }
    pub fn take_terminal(&mut self, id: JobId) -> Option<TerminalRecord> {
        let i = self.index(id).ok()?;
        let outcome = self.entries[i].terminal?;
        let e = self.entries.remove(i);
        self.bump();
        Some(TerminalRecord {
            job: e.job,
            outcome,
            result_bytes: e.result_charge,
        })
    }
    /// Read one job without allocating a scheduler snapshot.
    pub fn job_progress(&self, id: JobId) -> Option<(JobState, Progress)> {
        let job = &self.entries[self.index(id).ok()?].job;
        Some((job.state, job.progress))
    }
    /// Whether accepted P0/P1 jobs remain nonterminal, independently of retained results.
    pub fn foreground_jobs_pending(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry.terminal.is_none()
                && matches!(
                    entry.job.spec.priority,
                    Priority::P0ActiveUserRequest | Priority::P1ActiveVideo
                )
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            revision: self.revision,
            records: self.entries.iter().map(|e| e.job.clone()).collect(),
            reserved: self.reserved(),
            closing: self.closing,
        }
    }
    fn index(&self, id: JobId) -> Result<usize, TransitionError> {
        self.entries
            .iter()
            .position(|e| e.job.id == id)
            .ok_or(TransitionError::Unknown)
    }
    fn require_step(&self, i: usize) -> Result<(), TransitionError> {
        if self
            .outstanding
            .is_some_and(|d| d.id == self.entries[i].job.id && d.kind == DispatchKind::Step)
        {
            Ok(())
        } else {
            Err(TransitionError::WrongState)
        }
    }
    fn expired(&self, i: usize, now: Instant) -> bool {
        let e = &self.entries[i];
        now.saturating_duration_since(e.admitted) >= self.limits.max_job_elapsed
            || e.attempt_started.is_some_and(|t| {
                now.saturating_duration_since(t) >= self.limits.max_attempt_elapsed
            })
    }
    fn expire(&mut self, i: usize, now: Instant) {
        let e = &self.entries[i];
        if e.terminal.is_none()
            && e.stop.is_none()
            && e.job.state != JobState::Committing
            && self.expired(i, now)
        {
            self.request_stop(i, TerminalOutcome::Failed(FailureClass::Deadline));
        }
    }
    fn request_stop(&mut self, i: usize, outcome: TerminalOutcome) {
        let e = &mut self.entries[i];
        if e.stop.is_some() || e.terminal.is_some() {
            return;
        }
        if e.job.attempts == 0 {
            let charge = e.result_charge;
            self.settle(i, outcome, charge);
        } else {
            e.stop = Some(outcome);
            e.not_before = None;
            e.job.state = JobState::CancelRequested;
            self.bump();
        }
    }
    fn eligible(&self, i: usize, now: Instant) -> bool {
        let e = &self.entries[i];
        if e.terminal.is_some() || e.stop.is_some() || e.not_before.is_some_and(|due| due > now) {
            return false;
        }
        self.resources_fit(i)
    }
    fn resources_fit(&self, i: usize) -> bool {
        let e = &self.entries[i];
        if e.held {
            return true;
        }
        let used = self.reserved();
        let r = e.job.spec.reservation;
        used.working_bytes
            .checked_add(r.working_bytes)
            .is_some_and(|n| n <= self.limits.max_working_bytes)
            && used
                .temporary_bytes
                .checked_add(r.temporary_bytes)
                .is_some_and(|n| n <= self.limits.max_temporary_bytes)
    }
    fn reserved(&self) -> Reservation {
        self.entries
            .iter()
            .fold(Reservation::default(), |mut r, e| {
                r.result_bytes += e.result_charge;
                if e.held {
                    r.working_bytes += e.job.spec.reservation.working_bytes;
                    r.temporary_bytes += e.job.spec.reservation.temporary_bytes;
                }
                r
            })
    }
    fn settle(&mut self, i: usize, outcome: TerminalOutcome, result_charge: u64) {
        let e = &mut self.entries[i];
        e.job.state = match outcome {
            TerminalOutcome::Succeeded => JobState::Succeeded,
            TerminalOutcome::Failed(_) => JobState::Failed,
            TerminalOutcome::Cancelled => JobState::Cancelled,
            TerminalOutcome::Superseded => JobState::Superseded,
        };
        e.terminal = Some(outcome);
        e.result_charge = result_charge;
        e.held = false;
        e.attempt_started = None;
        e.not_before = None;
        if self.outstanding.is_some_and(|d| d.id == e.job.id) {
            self.outstanding = None;
        }
        // Source rotation contains only sources of live nonterminal jobs.
        for (priority, list) in self.sources.iter_mut().enumerate() {
            list.retain(|source| {
                self.entries.iter().any(|e| {
                    e.terminal.is_none()
                        && rank(e.job.spec.priority) == priority
                        && e.job.spec.source == *source
                })
            });
        }
        self.bump();
    }
    fn turn(&mut self) -> u64 {
        if self.next_turn == u64::MAX {
            let mut indices: Vec<usize> = (0..self.entries.len()).collect();
            indices.sort_by_key(|&i| (self.entries[i].turn, self.entries[i].job.id.0));
            for (turn, i) in indices.into_iter().enumerate() {
                self.entries[i].turn = turn as u64;
            }
            self.next_turn = self.entries.len() as u64;
        }
        let turn = self.next_turn;
        self.next_turn += 1;
        turn
    }
    fn bump(&mut self) {
        // At exhaustion, retain readable state and permit cleanup/take. New
        // admissions fail explicitly; the revision never wraps to an old value.
        self.revision = self.revision.saturating_add(1);
    }
}
fn rank(priority: Priority) -> usize {
    match priority {
        Priority::P0ActiveUserRequest => 0,
        Priority::P1ActiveVideo => 1,
        Priority::P2VisibleNext => 2,
        Priority::P3Background => 3,
    }
}

fn allocate_id(sequence: &AtomicU64) -> Result<JobId, AdmissionError> {
    sequence
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map(JobId)
        .map_err(|_| AdmissionError::IdExhausted)
}
