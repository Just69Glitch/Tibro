//! Cooperative artifacts on one filesystem owner thread. Declared reservations are not RSS caps.
use player_cache::{
    CacheKey, CacheOptions, CleanupReport, ClearReport, ClearScope, CloseReport, ReadLease,
};
use player_core::jobs::{self, *};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;
mod asset_control;

mod cache_history;
mod migration_copy;
pub use asset_control::{AssetId, AssetReceipt, AssetResult, AssetSubmitError};
pub use migration_copy::{
    MigrationCopyFailure, MigrationCopyId, MigrationCopyPhase, MigrationCopyReport,
    MigrationCopyResult, MigrationCopyStatus, MigrationCopySubmitError, MigrationRetirementId,
    MigrationRetirementOutcome, MigrationRetirementReport, VerifiedMigrationCopy,
};
mod capacity_control;
mod context;
mod expiry_control;
mod pattern;
mod prune_control;
mod worker;
pub use capacity_control::{CapacityId, CapacityResult, CapacitySubmitError};
pub use expiry_control::{ExpiryId, ExpiryResult, ExpirySubmitError};
pub use prune_control::{PruneId, PruneResult, PruneSubmitError};

pub use context::JobContext;
pub use pattern::PatternFactory;
#[derive(Debug)]
pub enum StartError {
    Invalid(AdmissionError),
    Spawn(std::io::Error),
}
#[derive(Debug)]
pub enum SubmitError {
    Core(AdmissionError),
    NotReady,
    ClearPending,
    Invalid,
}
#[derive(Debug)]
pub enum ClearSubmitError {
    NotReady,
    Busy,
    Closed,
    Invalid,
    IdExhausted,
}
impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background start: {self:?}")
    }
}
impl std::error::Error for StartError {}
impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background submit: {self:?}")
    }
}
impl std::error::Error for SubmitError {}
impl std::fmt::Display for ClearSubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background clear: {self:?}")
    }
}
impl std::error::Error for ClearSubmitError {}
pub struct JobRequest {
    pub key: CacheKey,
    pub priority: Priority,
    pub correlation: Correlation,
    pub reservation: Reservation,
    pub attempts: u8,
}
pub trait ProducerFactory: Send + 'static {
    fn create(&mut self, attempt: u8) -> Result<Box<dyn Producer>, JobFailure>;
}
pub trait Producer: Send + 'static {
    fn step(&mut self, context: &mut JobContext<'_>) -> StepOutcome;
}
pub enum StepOutcome {
    /// Productive work may run again immediately, subject to ordinary fairness.
    Yield,
    /// Pause normal eligibility without releasing resources or resetting deadlines.
    /// A zero delay or a delay above 250 ms is a permanent producer-contract failure.
    /// Accepted cancellation, clear and Close remain authoritative.
    Wait(std::time::Duration),
    Complete,
    Fail(JobFailure),
}
#[derive(Debug, Clone)]
pub struct JobFailure {
    pub class: FailureClass,
    pub message: String,
}
pub struct TerminalResult {
    pub id: JobId,
    pub correlation: Correlation,
    pub epoch: u64,
    pub outcome: TerminalOutcome,
    pub cleanup: Option<CleanupReport>,
}
pub enum TerminalOutcome {
    Succeeded { artifact: ReadLease, reused: bool },
    Failed(JobFailure),
    Cancelled,
    Superseded,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearId {
    service: u64,
    sequence: u64,
}
pub enum ClearResult {
    Finished(ClearReport),
    Failed(player_cache::CacheError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintenanceId {
    service: u64,
    sequence: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheControlPhase {
    Queued,
    Running,
    Finished,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheControlStatus {
    pub phase: CacheControlPhase,
    pub cancellation_requested: bool,
}
#[derive(Debug)]
pub enum MaintenanceSubmitError {
    NotReady,
    Busy,
    Closed,
    Invalid,
    IdExhausted,
}
impl std::fmt::Display for MaintenanceSubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "background maintenance: {self:?}")
    }
}
impl std::error::Error for MaintenanceSubmitError {}
pub enum MaintenanceResult {
    Finished(CleanupReport),
    Failed(player_cache::CacheError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    Starting,
    Ready,
    Closing,
    Exited,
}
#[derive(Clone)]
pub struct ServiceStatus {
    pub state: ServiceState,
    /// Last observed lifecycle state; per-step progress lives in the core snapshot.
    pub cache: Option<Arc<player_cache::Snapshot>>,
    pub failure: Option<String>,
    pub cleanup: Option<Arc<CloseReport>>,
}

/// Indexed payload charges from the same cache-owner publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheCleanupPressure {
    pub epoch: u64,
    pub payload_charged_bytes: u64,
    pub ready_charged_bytes: u64,
    pub entries: usize,
    pub poisoned: bool,
    pub closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheCleanupObservation {
    pub service_state: ServiceState,
    pub service_failed: bool,
    pub cache: Option<CacheCleanupPressure>,
}
struct Slot {
    id: JobId,
    source: SourceKey,
    request: Arc<JobRequest>,
    factory: Option<Box<dyn ProducerFactory>>,
    result: Option<TerminalResult>,
    admitted: Instant,
    attempt_started: Option<Instant>,
    epoch: u64,
}
struct ClearSlot {
    id: ClearId,
    scope: Option<ClearScope>,
    result: Option<ClearResult>,
    cancelled: Arc<AtomicBool>,
}
struct MaintenanceSlot {
    id: MaintenanceId,
    max_entries: Option<usize>,
    result: Option<MaintenanceResult>,
    cancelled: Arc<AtomicBool>,
}
struct State {
    scheduler: Scheduler,
    limits: Limits,
    slots: Vec<Slot>,
    clear: Option<ClearSlot>,
    maintenance: Option<MaintenanceSlot>,
    prune: Option<prune_control::PruneSlot>,
    capacity: Option<capacity_control::CapacitySlot>,
    expiry: Option<expiry_control::ExpirySlot>,
    asset: Option<asset_control::AssetSlot>,
    migration: Option<migration_copy::Slot>,
    retirement: Option<migration_copy::retirement::Slot>,
    origin_unsettled: bool,
    next_migration: u64,
    status: ServiceStatus,
    root_attestation: Option<Arc<player_cache::RootAttestation>>,
    ready_charged_bytes: u64,
    epoch: u64,
    next_source: u64,
    next_clear: u64,
    next_maintenance: u64,
    next_prune: u64,
    next_capacity: u64,
    next_expiry: u64,
    next_asset: u64,
    service_id: u64,
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}
impl State {
    fn control_slot_occupied(&self) -> bool {
        self.retirement.is_some() || self.control_slot_occupied_except_retirement()
    }
    fn control_slot_occupied_except_retirement(&self) -> bool {
        self.clear.is_some()
            || self.maintenance.is_some()
            || self.prune.is_some()
            || self.capacity.is_some()
            || self.expiry.is_some()
            || self.asset.is_some()
            || migration_copy::frozen(self)
    }

    fn clear_pending(&self) -> bool {
        self.clear
            .as_ref()
            .is_some_and(|clear| clear.result.is_none())
    }
    fn fair_control_pending(&self) -> bool {
        migration_copy::retirement::pending(self)
            || asset_control::pending(self)
            || self
                .maintenance
                .as_ref()
                .is_some_and(|slot| slot.result.is_none())
            || self
                .prune
                .as_ref()
                .is_some_and(|slot| slot.result.is_none())
            || self
                .capacity
                .as_ref()
                .is_some_and(|slot| slot.result.is_none())
            || self
                .expiry
                .as_ref()
                .is_some_and(|slot| slot.result.is_none())
    }
    fn closing(&self) -> bool {
        matches!(
            self.status.state,
            ServiceState::Closing | ServiceState::Exited
        )
    }
}
/// Non-Clone command handle. Drop signals Close; commands never join or open files.
pub struct Background {
    shared: Arc<Shared>,
    _worker: std::thread::JoinHandle<()>,
}
type CacheOpener = fn(CacheOptions) -> Result<player_cache::Cache, player_cache::CacheError>;

impl Background {
    pub fn start(options: CacheOptions, limits: Limits) -> Result<Self, StartError> {
        Self::start_with_opener(options, limits, player_cache::Cache::open)
    }

    pub fn start_with_admission_limits(
        options: CacheOptions,
        limits: Limits,
    ) -> Result<Self, StartError> {
        Self::start_with_opener(
            options,
            limits,
            player_cache::Cache::open_with_admission_limits,
        )
    }

    fn start_with_opener(
        options: CacheOptions,
        limits: Limits,
        open_cache: CacheOpener,
    ) -> Result<Self, StartError> {
        Self::start_with_opening(options, limits, open_cache, None)
    }

    fn start_with_opening(
        options: CacheOptions,
        limits: Limits,
        open_cache: CacheOpener,
        expected: Option<player_cache::RootAttestation>,
    ) -> Result<Self, StartError> {
        Self::start_with_verification(options, limits, open_cache, expected, None)
    }

    fn start_with_verification(
        options: CacheOptions,
        limits: Limits,
        open_cache: CacheOpener,
        expected: Option<player_cache::RootAttestation>,
        verification: Option<VerifiedMigrationCopy>,
    ) -> Result<Self, StartError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_SERVICE: AtomicU64 = AtomicU64::new(1);
        let scheduler =
            Scheduler::new(limits.clone(), RootEpoch(1)).map_err(StartError::Invalid)?;
        let service_id = NEXT_SERVICE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| StartError::Invalid(AdmissionError::IdExhausted))?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                scheduler,
                limits,
                slots: Vec::new(),
                clear: None,
                maintenance: None,
                prune: None,
                capacity: None,
                expiry: None,
                asset: None,
                migration: None,
                retirement: None,
                origin_unsettled: false,
                next_migration: 1,
                status: ServiceStatus {
                    state: ServiceState::Starting,
                    cache: None,
                    failure: None,
                    cleanup: None,
                },
                root_attestation: None,
                ready_charged_bytes: 0,
                epoch: 1,
                next_source: 1,
                next_clear: 1,
                next_maintenance: 1,
                next_prune: 1,
                next_capacity: 1,
                next_expiry: 1,
                next_asset: 1,
                service_id,
            }),
            wake: Condvar::new(),
        });
        let owner = shared.clone();
        let worker = std::thread::Builder::new()
            .name("tibro-background".into())
            .spawn(move || worker::entry(owner, options, open_cache, expected, verification))
            .map_err(StartError::Spawn)?;
        Ok(Self {
            shared,
            _worker: worker,
        })
    }
    pub fn submit(
        &self,
        request: JobRequest,
        factory: Box<dyn ProducerFactory>,
    ) -> Result<JobId, SubmitError> {
        if request.reservation.result_bytes != 1024
            || request.reservation.temporary_bytes == 0
            || CacheKey::new(
                request.key.source().clone(),
                request.key.category(),
                request.key.operation().clone(),
            )
            .is_err()
        {
            return Err(SubmitError::Invalid);
        }
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(SubmitError::Core(AdmissionError::Closed));
        }
        if state.status.state != ServiceState::Ready || migration_copy::frozen(&state) {
            return Err(SubmitError::NotReady);
        }
        if state.clear_pending() {
            return Err(SubmitError::ClearPending);
        }
        let existing = state
            .slots
            .iter()
            .find(|slot| slot.request.key.source() == request.key.source())
            .map(|slot| slot.source);
        let source = match existing {
            Some(source) => source,
            None => {
                let source = SourceKey(state.next_source);
                state.next_source = state
                    .next_source
                    .checked_add(1)
                    .ok_or(SubmitError::Core(AdmissionError::IdExhausted))?;
                source
            }
        };
        let now = Instant::now();
        let spec = JobSpec {
            source,
            priority: request.priority,
            correlation: request.correlation,
            epoch: RootEpoch(state.epoch),
            reservation: request.reservation,
            max_attempts: request.attempts,
        };
        let id = state
            .scheduler
            .admit(spec, now)
            .map_err(SubmitError::Core)?;
        let epoch = state.epoch;
        state.slots.push(Slot {
            id,
            source,
            request: Arc::new(request),
            factory: Some(factory),
            result: None,
            admitted: now,
            attempt_started: None,
            epoch,
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }
    pub fn cancel(&self, id: JobId) -> CancelDisposition {
        let result = self.shared.lock().scheduler.cancel(id);
        self.shared.wake.notify_one();
        result
    }
    pub fn job_progress(&self, id: JobId) -> Option<(JobState, Progress)> {
        self.shared.lock().scheduler.job_progress(id)
    }
    pub fn snapshot(&self) -> jobs::Snapshot {
        self.shared.lock().scheduler.snapshot()
    }
    pub fn take_terminal(&self, id: JobId) -> Option<TerminalResult> {
        let mut state = self.shared.lock();
        let index = state
            .slots
            .iter()
            .position(|slot| slot.id == id && slot.result.is_some())?;
        state.scheduler.take_terminal(id)?;
        let mut slot = state.slots.remove(index);
        let result = slot.result.take();
        drop(state);
        drop(slot);
        self.shared.wake.notify_one();
        result
    }
    pub fn request_clear(&self, scope: ClearScope) -> Result<ClearId, ClearSubmitError> {
        let sources = match &scope {
            ClearScope::Media(source) => std::slice::from_ref(source),
            ClearScope::Sources(sources) => sources,
            ClearScope::Category(_) | ClearScope::All => &[],
        };
        if sources.iter().any(|source| {
            source.canonical_path.is_empty()
                || source.canonical_path.len() > 4096
                || source.canonical_path.contains('\0')
                || !std::path::Path::new(&source.canonical_path).is_absolute()
        }) {
            return Err(ClearSubmitError::Invalid);
        }
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(ClearSubmitError::Closed);
        }
        if state.status.state != ServiceState::Ready {
            return Err(ClearSubmitError::NotReady);
        }
        if state.control_slot_occupied() {
            return Err(ClearSubmitError::Busy);
        }
        let id = ClearId {
            service: state.service_id,
            sequence: state.next_clear,
        };
        state.next_clear = state
            .next_clear
            .checked_add(1)
            .ok_or(ClearSubmitError::IdExhausted)?;
        state.clear = Some(ClearSlot {
            id,
            scope: Some(scope),
            result: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }
    pub fn take_clear_result(&self, id: ClearId) -> Option<ClearResult> {
        let mut state = self.shared.lock();
        if !state
            .clear
            .as_ref()
            .is_some_and(|clear| clear.id == id && clear.result.is_some())
        {
            return None;
        }
        let result = state.clear.take().and_then(|clear| clear.result);
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    /// Requests cooperative physical-cleanup cancellation; logical retirement is not undone.
    pub fn cancel_clear(&self, id: ClearId) -> CancelDisposition {
        let state = self.shared.lock();
        let result = match state.clear.as_ref().filter(|slot| slot.id == id) {
            Some(slot) => cancel_control(slot.result.is_some(), &slot.cancelled),
            None => CancelDisposition::Unknown,
        };
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    pub fn clear_status(&self, id: ClearId) -> Option<CacheControlStatus> {
        let state = self.shared.lock();
        let slot = state.clear.as_ref().filter(|slot| slot.id == id)?;
        Some(control_status(
            slot.scope.is_some(),
            slot.result.is_some(),
            &slot.cancelled,
        ))
    }
    /// Retries at most 1..=512 indexed retired rows without invalidating jobs or changing epoch.
    pub fn request_maintenance(
        &self,
        max_entries: usize,
    ) -> Result<MaintenanceId, MaintenanceSubmitError> {
        if !(1..=player_cache::MAX_ENTRIES).contains(&max_entries) {
            return Err(MaintenanceSubmitError::Invalid);
        }
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(MaintenanceSubmitError::Closed);
        }
        if state.status.state != ServiceState::Ready {
            return Err(MaintenanceSubmitError::NotReady);
        }
        if state.control_slot_occupied() {
            return Err(MaintenanceSubmitError::Busy);
        }
        let id = MaintenanceId {
            service: state.service_id,
            sequence: state.next_maintenance,
        };
        state.next_maintenance = state
            .next_maintenance
            .checked_add(1)
            .ok_or(MaintenanceSubmitError::IdExhausted)?;
        state.maintenance = Some(MaintenanceSlot {
            id,
            max_entries: Some(max_entries),
            result: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        drop(state);
        self.shared.wake.notify_one();
        Ok(id)
    }
    pub fn cancel_maintenance(&self, id: MaintenanceId) -> CancelDisposition {
        let state = self.shared.lock();
        let result = match state.maintenance.as_ref().filter(|slot| slot.id == id) {
            Some(slot) => cancel_control(slot.result.is_some(), &slot.cancelled),
            None => CancelDisposition::Unknown,
        };
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    pub fn maintenance_status(&self, id: MaintenanceId) -> Option<CacheControlStatus> {
        let state = self.shared.lock();
        let slot = state.maintenance.as_ref().filter(|slot| slot.id == id)?;
        Some(control_status(
            slot.max_entries.is_some(),
            slot.result.is_some(),
            &slot.cancelled,
        ))
    }
    pub fn take_maintenance_result(&self, id: MaintenanceId) -> Option<MaintenanceResult> {
        let mut state = self.shared.lock();
        if !state
            .maintenance
            .as_ref()
            .is_some_and(|slot| slot.id == id && slot.result.is_some())
        {
            return None;
        }
        let result = state.maintenance.take().and_then(|slot| slot.result);
        drop(state);
        self.shared.wake.notify_one();
        result
    }
    pub fn status(&self) -> ServiceStatus {
        self.shared.lock().status.clone()
    }
    /// Read foreground job eligibility on this existing owner, without a snapshot.
    pub fn foreground_jobs_pending(&self) -> bool {
        self.shared.lock().scheduler.foreground_jobs_pending()
    }

    pub fn cache_cleanup_observation(&self) -> CacheCleanupObservation {
        let state = self.shared.lock();
        let cache = state
            .status
            .cache
            .as_deref()
            .map(|snapshot| CacheCleanupPressure {
                epoch: snapshot.epoch,
                payload_charged_bytes: snapshot.payload_charged_bytes,
                ready_charged_bytes: state.ready_charged_bytes,
                entries: snapshot.entries.len(),
                poisoned: snapshot.poisoned,
                closed: snapshot.closed,
            });
        CacheCleanupObservation {
            service_state: state.status.state,
            service_failed: state.status.failure.is_some(),
            cache,
        }
    }
    pub fn close(&self) {
        let mut state = self.shared.lock();
        if state.status.state != ServiceState::Exited {
            state.status.state = ServiceState::Closing;
        }
        state.scheduler.close();
        migration_copy::cancel_for_close(&mut state);
        if let Some(expiry) = &state.expiry {
            expiry.cancelled.store(true, Ordering::Release);
        }
        if let Some(prune) = &state.prune {
            prune.cancelled.store(true, Ordering::Release);
        }
        if let Some(capacity) = &state.capacity
            && capacity.result.is_none()
        {
            capacity.cancelled.store(true, Ordering::Release);
        }
        drop(state);
        self.shared.wake.notify_one();
    }
}
impl Drop for Background {
    fn drop(&mut self) {
        self.close();
    }
}
fn cancel_control(terminal: bool, cancelled: &AtomicBool) -> CancelDisposition {
    if terminal {
        CancelDisposition::Terminal
    } else if cancelled.swap(true, Ordering::AcqRel) {
        CancelDisposition::AlreadyRequested
    } else {
        CancelDisposition::Accepted
    }
}
fn control_status(queued: bool, terminal: bool, cancelled: &AtomicBool) -> CacheControlStatus {
    CacheControlStatus {
        phase: if terminal {
            CacheControlPhase::Finished
        } else if queued {
            CacheControlPhase::Queued
        } else {
            CacheControlPhase::Running
        },
        cancellation_requested: cancelled.load(Ordering::Acquire),
    }
}
fn bounded(mut message: String) -> String {
    if message.len() > 256 {
        let mut boundary = 256;
        while !message.is_char_boundary(boundary) {
            boundary -= 1;
        }
        message.truncate(boundary);
    }
    message
}
fn failure(class: FailureClass, message: impl Into<String>) -> JobFailure {
    JobFailure {
        class,
        message: bounded(message.into()),
    }
}
fn cache_failure(error: &player_cache::CacheError) -> JobFailure {
    use player_cache::ErrorCode;
    failure(
        match error.code {
            ErrorCode::MissingSource | ErrorCode::StaleSource => FailureClass::SourceChanged,
            ErrorCode::Bounds | ErrorCode::Busy => FailureClass::ResourceLimit,
            _ => FailureClass::Permanent,
        },
        error.to_string(),
    )
}
