//! Other media products share this Client's single cache/background owner.
//! Handles are weak; outstanding tickets are bounded and drained on Close/Drop.
use super::*;
use player_cache::ReadLease;
use player_jobs::{
    AssetId, AssetResult, AssetSubmitError, JobRequest, ProducerFactory, TerminalOutcome,
};
use std::sync::{
    Weak,
    atomic::{AtomicBool, Ordering},
};

const MAX_ASSET_TICKETS: usize = 16;

#[derive(Clone)]
pub struct AssetClient {
    shared: Weak<Shared>,
    background: Weak<Background>,
}
pub struct AssetTicket {
    shared: Weak<Shared>,
    background: Weak<Background>,
    slot: Arc<Slot>,
}
#[derive(Clone, Debug)]
pub struct AssetReceipt(player_jobs::AssetReceipt);
impl AssetReceipt {
    pub fn same_cache_epoch(&self, other: &Self) -> bool {
        self.0.same_cache_epoch(&other.0)
    }
}
#[derive(Debug)]
pub struct AssetAccessError;
impl std::fmt::Display for AssetAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("media asset service unavailable")
    }
}
impl std::error::Error for AssetAccessError {}
pub enum AssetCompletion {
    Read {
        lease: ReadLease,
        receipt: AssetReceipt,
        reused: bool,
    },
    Missing,
    Retired {
        changed: bool,
    },
    Unavailable,
}
pub(super) struct Slot {
    state: Mutex<Work>,
    abandoned: AtomicBool,
    cache_fence: u64,
}
enum Operation {
    Lookup(CacheKey),
    Publish(JobRequest, Box<dyn ProducerFactory>),
    Retire(AssetReceipt),
}
enum Work {
    Pending(Option<Operation>),
    Control(AssetId),
    Job(JobId),
    Done(Option<AssetReport>),
}

impl Client {
    pub fn asset_client(&self) -> AssetClient {
        AssetClient {
            shared: Arc::downgrade(&self.shared),
            background: Arc::downgrade(&self.background),
        }
    }
}
impl AssetClient {
    /// Samples the shared owner's bounded ticket list, including unread results.
    /// This does not reserve a control slot or guarantee subsequent admission.
    pub fn has_outstanding_tickets(&self) -> bool {
        self.shared.upgrade().is_some_and(|shared| pending(&shared))
    }

    pub fn lookup(&self, key: CacheKey) -> Result<AssetTicket, AssetAccessError> {
        self.admit(Operation::Lookup(key))
    }
    pub fn publish(
        &self,
        request: JobRequest,
        factory: Box<dyn ProducerFactory>,
    ) -> Result<AssetTicket, AssetAccessError> {
        self.admit(Operation::Publish(request, factory))
    }
    pub fn retire(&self, receipt: AssetReceipt) -> Result<AssetTicket, AssetAccessError> {
        self.admit(Operation::Retire(receipt))
    }
    fn admit(&self, operation: Operation) -> Result<AssetTicket, AssetAccessError> {
        self.admit_inner(operation)
    }
    fn admit_inner(&self, operation: Operation) -> Result<AssetTicket, AssetAccessError> {
        let shared = self.shared.upgrade().ok_or(AssetAccessError)?;
        if self.background.upgrade().is_none() {
            return Err(AssetAccessError);
        }
        let mut gate = shared.lock();
        if gate.close_requested
            || gate.clear_pending
            || (gate.capacity_paused || gate.migration.is_some())
            || gate.view.state != ClientState::Ready
            || gate.assets.len() >= MAX_ASSET_TICKETS
        {
            return Err(AssetAccessError);
        }
        let slot = Arc::new(Slot {
            state: Mutex::new(Work::Pending(Some(operation))),
            abandoned: AtomicBool::new(false),
            cache_fence: gate.fences.cache,
        });
        gate.assets.push(slot.clone());
        gate.asset_admission_unseen = true;
        drop(gate);
        shared.wake.notify_one();
        Ok(AssetTicket {
            shared: Arc::downgrade(&shared),
            background: self.background.clone(),
            slot,
        })
    }
}
pub struct AssetReport {
    pub completion: AssetCompletion,
    pub failure: Option<player_jobs::JobFailure>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetProgress {
    pub state: player_core::jobs::JobState,
    pub progress: player_core::jobs::Progress,
}
impl AssetTicket {
    /// Current state and units of this exact publication job. Control tickets
    /// and completed, cleared, or closed slots have no running progress.
    pub fn progress(&self) -> Option<AssetProgress> {
        let work = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        let Work::Job(id) = &*work else { return None };
        let shared = self.shared.upgrade()?;
        let gate = shared.lock();
        if gate.close_requested || gate.clear_pending || gate.fences.cache != self.slot.cache_fence
        {
            return None;
        }
        let (state, progress) = self.background.upgrade()?.job_progress(*id)?;
        Some(AssetProgress { state, progress })
    }
    pub fn try_take(&mut self) -> Option<AssetCompletion> {
        self.try_take_detailed().map(|report| report.completion)
    }
    pub fn try_take_detailed(&mut self) -> Option<AssetReport> {
        let mut state = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Work::Done(result) = &mut *state {
            let result = result.take()?;
            // Linearize public delivery at the same Client gate as Clear/Close.
            // Thumbnail list/hover/enable revisions do not affect asset authority.
            // Every path needing both locks uses slot -> Client gate.
            let shared = self.shared.upgrade();
            let accepted = shared.as_ref().is_some_and(|shared| {
                let gate = shared.lock();
                !gate.close_requested
                    && !gate.clear_pending
                    && gate.fences.cache == self.slot.cache_fence
            });
            self.slot.abandoned.store(true, Ordering::Release);
            if let Some(shared) = shared {
                shared.wake.ticket_released();
            }
            Some(if accepted {
                result
            } else {
                AssetReport::plain(AssetCompletion::Unavailable)
            })
        } else {
            None
        }
    }
}
impl Drop for AssetTicket {
    fn drop(&mut self) {
        self.slot.abandoned.store(true, Ordering::Release);
        if let Some(shared) = self.shared.upgrade() {
            shared.wake.ticket_released();
        }
    }
}

impl AssetReport {
    fn plain(completion: AssetCompletion) -> Self {
        Self {
            completion,
            failure: None,
        }
    }
    fn failed(failure: player_jobs::JobFailure) -> Self {
        Self {
            completion: AssetCompletion::Unavailable,
            failure: Some(failure),
        }
    }
}
impl Work {
    fn completed(completion: AssetCompletion) -> Self {
        Self::Done(Some(AssetReport::plain(completion)))
    }
}
pub(super) fn pending(shared: &Shared) -> bool {
    !shared.lock().assets.is_empty()
}
pub(super) fn collect(shared: &Shared, background: &Background) {
    let slots = {
        let mut gate = shared.lock();
        // A new slot arriving after this snapshot must get another collection turn before sleep.
        gate.asset_admission_unseen = false;
        // Acquire any preceding ticket releases before reading the slots.
        // Later releases will force another collection before idle sleep.
        *shared.wake.pending() = false;
        gate.assets.clone()
    };
    for slot in &slots {
        let mut work = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        let abort = slot.abandoned.load(Ordering::Acquire) || {
            let gate = shared.lock();
            gate.close_requested || gate.clear_pending || slot.cache_fence != gate.fences.cache
        };
        match &mut *work {
            Work::Pending(operation) => {
                if abort {
                    *work = Work::completed(AssetCompletion::Unavailable);
                    continue;
                }
                let mut gate = shared.lock();
                if gate.close_requested
                    || gate.clear_pending
                    || (gate.capacity_paused || gate.migration.is_some())
                    || gate.view.state != ClientState::Ready
                    || slot.cache_fence != gate.fences.cache
                {
                    continue;
                }
                let Some(operation_value) = operation.take() else {
                    *work = Work::completed(AssetCompletion::Unavailable);
                    continue;
                };
                // The final Client gate serializes with clear, Close and capacity pause;
                // Background freezes its actual epoch under its own admission gate.
                let next = match operation_value {
                    Operation::Lookup(key) => match background.lookup_asset(key.clone()) {
                        Ok(id) => Work::Control(id),
                        Err(AssetSubmitError::Busy | AssetSubmitError::NotReady) => {
                            Work::Pending(Some(Operation::Lookup(key)))
                        }
                        Err(_) => Work::completed(AssetCompletion::Unavailable),
                    },
                    Operation::Retire(receipt) => {
                        match background.retire_asset(receipt.0.clone()) {
                            Ok(id) => Work::Control(id),
                            Err(AssetSubmitError::Busy | AssetSubmitError::NotReady) => {
                                Work::Pending(Some(Operation::Retire(receipt)))
                            }
                            Err(_) => Work::completed(AssetCompletion::Unavailable),
                        }
                    }
                    Operation::Publish(request, factory) => {
                        match background.submit(request, factory) {
                            Ok(id) => Work::Job(id),
                            Err(player_jobs::SubmitError::Core(
                                player_core::jobs::AdmissionError::OverBudget,
                            )) => Work::Done(Some(AssetReport::failed(player_jobs::JobFailure {
                                class: player_core::jobs::FailureClass::ResourceLimit,
                                message: "asset publication exceeds the service reservation limit"
                                    .into(),
                            }))),
                            Err(_) => Work::completed(AssetCompletion::Unavailable),
                        }
                    }
                };
                // Keep the gate through actual enqueue, then release before destruction.
                gate.view.stats.peak_work_records = gate
                    .view
                    .stats
                    .peak_work_records
                    .max(background.snapshot().records.len() as u64);
                drop(gate);
                *work = next;
            }
            Work::Control(id) => {
                if abort {
                    background.cancel_asset(*id);
                }
                if let Some(result) = background.take_asset_result(*id) {
                    let completion = if abort {
                        AssetCompletion::Unavailable
                    } else {
                        match result {
                            AssetResult::Read { lease, receipt } => AssetCompletion::Read {
                                lease,
                                receipt: AssetReceipt(receipt),
                                reused: true,
                            },
                            AssetResult::Missing => AssetCompletion::Missing,
                            AssetResult::Retired { changed } => {
                                AssetCompletion::Retired { changed }
                            }
                            AssetResult::Unavailable => AssetCompletion::Unavailable,
                        }
                    };
                    *work = Work::completed(completion);
                } else if background.status().state == player_jobs::ServiceState::Exited {
                    *work = Work::completed(AssetCompletion::Unavailable);
                }
            }
            Work::Job(id) => {
                if abort {
                    // This is the original cancellation call; only its Copy return is observed.
                    let disposition = background.cancel(*id);

                    let _ = disposition;
                }
                if let Some((result, receipt)) = background.take_terminal_with_asset_receipt(*id) {
                    let report = if abort {
                        AssetReport::plain(AssetCompletion::Unavailable)
                    } else {
                        match (result.outcome, receipt) {
                            (TerminalOutcome::Succeeded { artifact, reused }, Some(receipt)) => {
                                AssetReport::plain(AssetCompletion::Read {
                                    lease: artifact,
                                    receipt: AssetReceipt(receipt),
                                    reused,
                                })
                            }
                            (TerminalOutcome::Failed(failure), _) => AssetReport::failed(failure),
                            _ => AssetReport::plain(AssetCompletion::Unavailable),
                        }
                    };
                    *work = Work::Done(Some(report));
                } else if background.status().state == player_jobs::ServiceState::Exited {
                    *work = Work::completed(AssetCompletion::Unavailable);
                }
            }
            Work::Done(result) => {
                if slot.abandoned.load(Ordering::Acquire) {
                    *result = None;
                } else if abort {
                    *result = Some(AssetReport::plain(AssetCompletion::Unavailable));
                }
            }
        }

        drop(work);
    }
    // Never take a slot lock while holding the Client gate: try_take and the
    // owner both use slot -> gate. Collect Arc identities outside the gate.
    let removable: Vec<_> = slots
        .iter()
        .filter(|slot| {
            let work = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            matches!(&*work, Work::Done(None))
                || (shared.lock().close_requested && matches!(&*work, Work::Done(_)))
        })
        .cloned()
        .collect();
    shared
        .lock()
        .assets
        .retain(|slot| !removable.iter().any(|removed| Arc::ptr_eq(slot, removed)));
}
