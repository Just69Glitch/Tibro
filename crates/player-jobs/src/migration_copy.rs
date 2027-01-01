//! Bounded existing-root copy on the current filesystem owner, before cutover.
use crate::{Background, CacheOptions, CancelDisposition, Limits, Shared, StartError, State};
use player_cache::{
    ArtifactId, Cache, CacheKey, CleanupReport, CloseReport, EntrySnapshot, EntryState, ErrorCode,
    PartialReport, ReadLease, RootAttestation, Ticket,
};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationCopyId {
    service: u64,
    sequence: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationCopyPhase {
    Queued,
    Draining,
    Copying,
    AwaitingCommit,
    Finished,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationCopyFailure {
    DestinationUnavailable,
    MissingArtifact,
    InvalidArtifact,
    Conflict,
    ResourceLimit,
    Io,
}
#[derive(Clone, Debug, Default)]
pub struct MigrationCopyReport {
    pub copied: u16,
    pub reused: u16,
    pub visited: u16,
    /// Bytes acknowledged by successful destination write calls; not physical I/O.
    pub written_bytes: u64,
    pub failed_product: Option<ArtifactId>,
    pub failure: Option<MigrationCopyFailure>,
    pub abort_cleanup: Option<CleanupReport>,
    pub destination_close: Option<CloseReport>,
    pub cleanup_failed: bool,
    initialized_root: Option<RootAttestation>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationCopyStatus {
    pub phase: MigrationCopyPhase,
    pub source_frozen: bool,
}
#[derive(Debug)]
pub enum MigrationCopySubmitError {
    NotReady,
    Busy,
    Closed,
    Invalid,
    Stale,
    IdExhausted,
}

pub(super) struct Product {
    key: CacheKey,
    id: ArtifactId,
    destination_id: ArtifactId,
    length: u64,
    sha256: [u8; 32],
}
/// Opaque, non-Clone authority. Later retirement must validate the retained slot.
pub struct VerifiedMigrationCopy {
    service: u64,
    sequence: u64,
    source_epoch: u64,
    source_root: Arc<RootAttestation>,
    source_owner: std::sync::Weak<crate::Shared>,
    destination: RootAttestation,
    destination_epoch: u64,
    products: Vec<Product>,
    authority: Arc<AtomicBool>,
    report: MigrationCopyReport,
}
impl VerifiedMigrationCopy {
    pub fn destination(&self) -> &RootAttestation {
        &self.destination
    }
    pub fn report(&self) -> &MigrationCopyReport {
        &self.report
    }
}
pub enum MigrationCopyResult {
    Verified(VerifiedMigrationCopy),
    Failed(MigrationCopyReport),
    Cancelled(MigrationCopyReport),
}

struct Request {
    destination: CacheOptions,
    expected: Option<RootAttestation>,
}
pub(super) struct Slot {
    id: MigrationCopyId,
    epoch: u64,
    source: Arc<RootAttestation>,
    authority: Arc<AtomicBool>,
    request: Option<Request>,
    owner: std::sync::Weak<crate::Shared>,
    cancelled: Arc<AtomicBool>,
    phase: MigrationCopyPhase,
    frozen: bool,
    taken: bool,
    result: Option<MigrationCopyResult>,
}

pub(super) fn frozen(state: &State) -> bool {
    state.migration.as_ref().is_some_and(|slot| slot.frozen)
}
pub(super) fn pending(state: &State) -> bool {
    state.migration.as_ref().is_some_and(|slot| {
        matches!(
            slot.phase,
            MigrationCopyPhase::Queued | MigrationCopyPhase::Draining | MigrationCopyPhase::Copying
        )
    })
}
pub(super) fn cancel_for_close(state: &mut State) {
    if let Some(slot) = &state.migration {
        slot.cancelled.store(true, Ordering::Release);
    }
}

fn admit(
    service: &Background,
    destination: CacheOptions,
    expected: RootAttestation,
) -> Result<MigrationCopyId, MigrationCopySubmitError> {
    admit_target(service, destination, Some(expected))
}

fn admit_target(
    service: &Background,
    destination: CacheOptions,
    expected: Option<RootAttestation>,
) -> Result<MigrationCopyId, MigrationCopySubmitError> {
    Cache::validate_limits(destination.limits).map_err(|_| MigrationCopySubmitError::Invalid)?;
    if !destination.parent.is_absolute() || destination.protected_roots.len() > 32 {
        return Err(MigrationCopySubmitError::Invalid);
    }
    let mut state = service.shared.lock();
    if state.closing() {
        return Err(MigrationCopySubmitError::Closed);
    }
    if state.status.state != crate::ServiceState::Ready
        || state.status.failure.is_some()
        || state
            .status
            .cache
            .as_ref()
            .is_none_or(|cache| cache.closed || cache.poisoned)
    {
        return Err(MigrationCopySubmitError::NotReady);
    }
    if state.origin_unsettled || state.migration.is_some() || state.control_slot_occupied() {
        return Err(MigrationCopySubmitError::Busy);
    }
    let source = state
        .root_attestation
        .clone()
        .ok_or(MigrationCopySubmitError::NotReady)?;
    if expected
        .as_ref()
        .is_some_and(|expected| roots_overlap(&source, expected))
    {
        return Err(MigrationCopySubmitError::Invalid);
    }
    let sequence = state.next_migration;
    let next = sequence
        .checked_add(1)
        .ok_or(MigrationCopySubmitError::IdExhausted)?;
    let id = MigrationCopyId {
        service: state.service_id,
        sequence,
    };
    let jobs: Vec<_> = state
        .slots
        .iter()
        .filter(|slot| slot.result.is_none())
        .map(|slot| slot.id)
        .collect();
    for job in jobs {
        state.scheduler.cancel(job);
    }
    let epoch = state.epoch;
    state.migration = Some(Slot {
        id,
        epoch,
        source,
        authority: Arc::new(AtomicBool::new(true)),
        request: Some(Request {
            destination,
            expected,
        }),
        owner: Arc::downgrade(&service.shared),
        cancelled: Arc::new(AtomicBool::new(false)),
        phase: MigrationCopyPhase::Queued,
        frozen: true,
        taken: false,
        result: None,
    });
    state.next_migration = next;
    drop(state);
    service.shared.wake.notify_all();
    Ok(id)
}

impl Background {
    pub fn request_migration_copy(
        &self,
        destination: CacheOptions,
        expected: RootAttestation,
    ) -> Result<MigrationCopyId, MigrationCopySubmitError> {
        admit(self, destination, expected)
    }
    pub fn migration_copy_status(&self, id: MigrationCopyId) -> Option<MigrationCopyStatus> {
        let state = self.shared.lock();
        let slot = state.migration.as_ref().filter(|slot| slot.id == id)?;
        Some(MigrationCopyStatus {
            phase: slot.phase,
            source_frozen: slot.frozen,
        })
    }
    pub fn cancel_migration_copy(&self, id: MigrationCopyId) -> CancelDisposition {
        let state = self.shared.lock();
        let Some(slot) = state.migration.as_ref().filter(|slot| slot.id == id) else {
            return CancelDisposition::Unknown;
        };
        let result = crate::cancel_control(
            !matches!(
                slot.phase,
                MigrationCopyPhase::Queued
                    | MigrationCopyPhase::Draining
                    | MigrationCopyPhase::Copying
            ),
            &slot.cancelled,
        );
        drop(state);
        self.shared.wake.notify_all();
        result
    }
    pub fn take_migration_copy_result(&self, id: MigrationCopyId) -> Option<MigrationCopyResult> {
        let mut state = self.shared.lock();
        let slot = state
            .migration
            .as_mut()
            .filter(|slot| slot.id == id && !slot.taken && slot.result.is_some())?;
        let result = slot.result.take();
        slot.taken = true;
        let removed = if slot.frozen {
            None
        } else {
            state.migration.take()
        };
        drop(state);
        drop(removed);
        self.shared.wake.notify_all();
        result
    }
    pub fn resume_after_migration_copy(
        &self,
        id: MigrationCopyId,
    ) -> Result<(), MigrationCopySubmitError> {
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(MigrationCopySubmitError::Closed);
        }
        let slot = state
            .migration
            .as_ref()
            .filter(|slot| slot.id == id)
            .ok_or(MigrationCopySubmitError::Stale)?;
        if slot.phase != MigrationCopyPhase::AwaitingCommit || !slot.taken {
            return Err(MigrationCopySubmitError::Busy);
        }
        slot.authority.store(false, Ordering::Release);
        let removed = state.migration.take();
        drop(state);
        drop(removed);
        self.shared.wake.notify_all();
        Ok(())
    }
    pub fn start_authenticated(
        options: CacheOptions,
        limits: Limits,
        expected: RootAttestation,
    ) -> Result<Self, StartError> {
        Self::start_with_opening(options, limits, Cache::open, Some(expected))
    }
}

enum Mode {
    Write(Option<Ticket>),
    Verify { lease: ReadLease, new: bool },
}
struct Transfer {
    entry: EntrySnapshot,
    source: ReadLease,
    mode: Mode,
    offset: u64,
    modified: SystemTime,
    sha256: Sha256,
}
pub(super) struct Work {
    id: MigrationCopyId,
    epoch: u64,
    source: Arc<RootAttestation>,
    authority: Arc<AtomicBool>,
    destination: Option<Cache>,
    source_owner: std::sync::Weak<crate::Shared>,
    destination_attestation: Option<RootAttestation>,
    destination_epoch: u64,
    entries: VecDeque<EntrySnapshot>,
    transfer: Option<Transfer>,
    products: Vec<Product>,
    final_checked: usize,
    report: MigrationCopyReport,
    cancelled: Arc<AtomicBool>,
}
impl Work {}

fn cache_failure(error: &player_cache::CacheError) -> MigrationCopyFailure {
    match error.code {
        ErrorCode::Bounds | ErrorCode::Busy => MigrationCopyFailure::ResourceLimit,
        ErrorCode::MissingSource => MigrationCopyFailure::MissingArtifact,
        ErrorCode::Io
            if error
                .io_error
                .as_ref()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            MigrationCopyFailure::MissingArtifact
        }
        ErrorCode::Corrupt
        | ErrorCode::StaleSource
        | ErrorCode::StaleTicket
        | ErrorCode::Invalid => MigrationCopyFailure::InvalidArtifact,
        _ => MigrationCopyFailure::Io,
    }
}
fn abort_transfer(work: &mut Work) {
    let Some(transfer) = work.transfer.take() else {
        return;
    };
    let Transfer {
        entry,
        source,
        mode,
        ..
    } = transfer;
    drop(source);
    let ticket = match mode {
        Mode::Write(ticket) => ticket,
        Mode::Verify { lease, new } => {
            if new
                && let Some(destination) = work.destination.as_mut()
                && destination
                    .retire_ready_if_current(&entry.key, lease.id(), destination.epoch())
                    .is_err()
            {
                work.report.cleanup_failed = true;
            }
            drop(lease);
            None
        }
    };
    if let Some(ticket) = ticket
        && let Some(destination) = work.destination.as_mut()
    {
        match destination.abort(ticket) {
            Ok(report) => work.report.abort_cleanup = Some(report),
            Err(error) => {
                work.report.cleanup_failed = true;
                if let Some(PartialReport::Cleanup(report)) = error.partial.as_deref() {
                    work.report.abort_cleanup = Some(report.clone());
                }
            }
        }
    }
}
enum Finish {
    Verified,
    Failed,
    Cancelled,
}
fn finish(shared: &Shared, mut work: Work, mut outcome: Finish) {
    // Captured by this actual initialized B owner; never inferred from a path.
    work.report.initialized_root = work.destination_attestation.clone();
    abort_transfer(&mut work);
    if let Some(mut destination) = work.destination.take() {
        match destination.close() {
            Ok(report) => work.report.destination_close = Some(report),
            Err(error) => {
                work.report.cleanup_failed = true;
                if let Some(PartialReport::Close(report)) = error.partial.as_deref() {
                    work.report.destination_close = Some(report.clone());
                }
                if matches!(outcome, Finish::Verified) {
                    work.report.failure = Some(MigrationCopyFailure::Io);
                    outcome = Finish::Failed;
                }
            }
        }
        drop(destination); // No B File or lease remains before terminal publication.
    }
    let mut state = shared.lock();
    if matches!(outcome, Finish::Verified)
        && (state.closing() || work.cancelled.load(Ordering::Acquire) || state.epoch != work.epoch)
    {
        outcome = Finish::Cancelled;
    }
    let Some(slot) = state.migration.as_mut().filter(|slot| slot.id == work.id) else {
        return;
    };
    let result = match outcome {
        Finish::Verified => {
            slot.phase = MigrationCopyPhase::AwaitingCommit;
            MigrationCopyResult::Verified(VerifiedMigrationCopy {
                service: work.id.service,
                sequence: work.id.sequence,
                source_epoch: work.epoch,
                source_root: work.source,
                source_owner: work.source_owner,
                destination: work.destination_attestation.expect("verified destination"),
                destination_epoch: work.destination_epoch,
                products: work.products,
                authority: work.authority,
                report: work.report,
            })
        }
        Finish::Failed => {
            slot.phase = MigrationCopyPhase::Finished;
            slot.frozen = false;
            MigrationCopyResult::Failed(work.report)
        }
        Finish::Cancelled => {
            slot.phase = MigrationCopyPhase::Finished;
            slot.frozen = false;
            MigrationCopyResult::Cancelled(work.report)
        }
    };
    slot.result = Some(result);
    drop(state);
    shared.wake.notify_all();
}
fn fail(shared: &Shared, mut work: Work, failure: MigrationCopyFailure) {
    work.report.failure = Some(failure);
    work.report.failed_product = work.transfer.as_ref().map(|transfer| transfer.entry.id);
    finish(shared, work, Finish::Failed);
}

/// One cooperative slice, called by the existing owner after ordinary reconciliation.
/// False allows cancelled jobs to drain through their normal scheduler dispatch.
pub(super) fn tick(
    shared: &Shared,
    source: &mut Cache,
    current: &mut Option<Work>,
    drained: bool,
) -> bool {
    if current.is_none() {
        let (request, mut work) = {
            let mut state = shared.lock();
            let Some(slot) = state.migration.as_mut().filter(|slot| {
                matches!(
                    slot.phase,
                    MigrationCopyPhase::Queued | MigrationCopyPhase::Draining
                )
            }) else {
                return false;
            };
            if !drained {
                slot.phase = MigrationCopyPhase::Draining;
                return false;
            }
            slot.phase = MigrationCopyPhase::Copying;
            let request = slot.request.take().expect("one copy request");
            (
                request,
                Work {
                    id: slot.id,
                    epoch: slot.epoch,
                    source: slot.source.clone(),
                    authority: slot.authority.clone(),
                    source_owner: slot.owner.clone(),
                    destination: None,
                    destination_attestation: None,
                    destination_epoch: 0,
                    entries: VecDeque::new(),
                    transfer: None,
                    products: Vec::new(),
                    final_checked: 0,
                    report: Default::default(),
                    cancelled: slot.cancelled.clone(),
                },
            )
        };
        let snapshot = source.snapshot();
        let mut entries: Vec<_> = snapshot
            .entries
            .into_iter()
            .filter(|entry| entry.state == EntryState::Ready)
            .collect();
        entries.sort_by_key(|entry| entry.id);
        work.entries = entries.into();

        if work.cancelled.load(Ordering::Acquire) || shared.lock().closing() {
            finish(shared, work, Finish::Cancelled);
            return true;
        }
        if work.entries.len() > player_cache::MAX_ENTRIES {
            fail(shared, work, MigrationCopyFailure::ResourceLimit);
            return true;
        }
        if request.expected.is_none() {
            // Resolve the prepared parent on this owner before creating files.
            let parent = match fs::canonicalize(&request.destination.parent) {
                Ok(parent) => parent,
                Err(_) => {
                    fail(shared, work, MigrationCopyFailure::DestinationUnavailable);
                    return true;
                }
            };
            let root = parent.join(
                work.source
                    .owned_root()
                    .file_name()
                    .expect("managed root name"),
            );
            if root.starts_with(work.source.owned_root())
                || work.source.owned_root().starts_with(&root)
            {
                fail(shared, work, MigrationCopyFailure::DestinationUnavailable);
                return true;
            }
        }
        let opened = match &request.expected {
            Some(expected) => {
                Cache::open_authenticated_with_admission_limits(request.destination, expected)
            }
            None => Cache::create_new(request.destination),
        };
        match opened {
            Ok(destination) => {
                let attestation = match destination.root_attestation() {
                    Ok(root)
                        if request
                            .expected
                            .as_ref()
                            .is_none_or(|expected| *expected == root)
                            && !roots_overlap(&work.source, &root) =>
                    {
                        root
                    }
                    _ => {
                        work.destination = Some(destination);
                        fail(shared, work, MigrationCopyFailure::DestinationUnavailable);
                        return true;
                    }
                };
                work.destination_epoch = destination.epoch();
                work.destination_attestation = Some(attestation);
                work.destination = Some(destination);
            }
            Err(_) => {
                fail(shared, work, MigrationCopyFailure::DestinationUnavailable);
                return true;
            }
        }
        *current = Some(work);
        return true;
    }
    let mut work = current.take().expect("active copy");
    if work.cancelled.load(Ordering::Acquire)
        || shared.lock().closing()
        || source.epoch() != work.epoch
    {
        finish(shared, work, Finish::Cancelled);
        return true;
    }
    if work.transfer.is_none() {
        if let Some(entry) = work.entries.pop_front() {
            work.report.visited += 1;
            work.report.failed_product = Some(entry.id);
            let lease = match source.acquire_exact_preserving(&entry.key, entry.id, work.epoch) {
                Ok(Some(lease)) if lease.id() == entry.id && lease.len() == entry.length => lease,
                Ok(_) => {
                    work.report.failure = Some(MigrationCopyFailure::InvalidArtifact);
                    finish(shared, work, Finish::Failed);
                    return true;
                }
                Err(error) => {
                    let failure = cache_failure(&error);
                    work.report.failure = Some(failure);
                    finish(shared, work, Finish::Failed);
                    return true;
                }
            };
            let modified = match fs::metadata(lease.path()).and_then(|m| m.modified()) {
                Ok(time) => time,
                Err(_) => {
                    work.report.failure = Some(MigrationCopyFailure::Io);
                    finish(shared, work, Finish::Failed);
                    return true;
                }
            };
            let destination = work.destination.as_mut().expect("opened B");
            let mode = match destination.lookup(&entry.key) {
                Ok(Some(existing)) if existing.len() == lease.len() => Mode::Verify {
                    lease: existing,
                    new: false,
                },
                Ok(Some(existing)) => {
                    drop(existing);
                    work.report.failure = Some(MigrationCopyFailure::Conflict);
                    finish(shared, work, Finish::Failed);
                    return true;
                }
                Ok(None) => match destination.reserve(entry.key.clone(), lease.len().max(1)) {
                    Ok(ticket) => Mode::Write(Some(ticket)),
                    Err(error) => {
                        work.report.failure = Some(cache_failure(&error));
                        finish(shared, work, Finish::Failed);
                        return true;
                    }
                },
                Err(error) => {
                    work.report.failure = Some(cache_failure(&error));
                    finish(shared, work, Finish::Failed);
                    return true;
                }
            };
            work.transfer = Some(Transfer {
                entry,
                source: lease,
                mode,
                offset: 0,
                modified,
                sha256: Sha256::new(),
            });
            *current = Some(work);
            return true;
        }
        if work.final_checked < work.products.len() {
            if work.products[work.final_checked]
                .key
                .source()
                .check_fresh()
                .is_err()
            {
                fail(shared, work, MigrationCopyFailure::InvalidArtifact);
                return true;
            }
            work.final_checked += 1;
            *current = Some(work);
            return true;
        }
        work.report.failed_product = None;
        finish(shared, work, Finish::Verified);
        return true;
    }
    let mut transfer = work.transfer.take().expect("current product");

    let destination = work.destination.as_mut().expect("opened B");
    let mut error = None;
    let mut completed = None;
    match &mut transfer.mode {
        Mode::Write(ticket) if transfer.offset < transfer.source.len() => {
            let amount = (transfer.source.len() - transfer.offset).min(65_536) as usize;
            let mut buffer = [0_u8; 65_536];
            if transfer.source.read_exact(&mut buffer[..amount]).is_err() {
                error = Some(MigrationCopyFailure::Io);
            } else if let Err(write_error) =
                destination.write(ticket.as_ref().expect("write ticket"), &buffer[..amount])
            {
                error = Some(cache_failure(&write_error));
            } else {
                transfer.offset += amount as u64;
                work.report.written_bytes += amount as u64;
            }
        }
        Mode::Write(ticket) => match destination.commit(ticket.as_ref().expect("commit ticket")) {
            Ok(lease) => {
                ticket.take();
                let path = lease.path().to_owned();
                let id = lease.id();
                drop(lease);
                let age_set = fs::File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|file| {
                        file.set_modified(transfer.modified)?;
                        let m = file.metadata()?;
                        if m.len() != transfer.source.len() || m.modified()? != transfer.modified {
                            return Err(std::io::Error::other("copied metadata mismatch"));
                        }
                        Ok(())
                    });
                if age_set.is_err() {
                    if destination
                        .retire_ready_if_current(&transfer.entry.key, id, destination.epoch())
                        .is_err()
                    {
                        work.report.cleanup_failed = true;
                    }
                    error = Some(MigrationCopyFailure::Io);
                } else {
                    match destination.lookup(&transfer.entry.key) {
                        Ok(Some(lease)) => {
                            if transfer.source.seek(SeekFrom::Start(0)).is_err() {
                                error = Some(MigrationCopyFailure::Io);
                            }
                            transfer.mode = Mode::Verify { lease, new: true };
                            transfer.offset = 0;
                        }
                        _ => {
                            if destination
                                .retire_ready_if_current(
                                    &transfer.entry.key,
                                    id,
                                    destination.epoch(),
                                )
                                .is_err()
                            {
                                work.report.cleanup_failed = true;
                            }
                            error = Some(MigrationCopyFailure::InvalidArtifact);
                        }
                    }
                }
            }
            Err(commit_error) => {
                if let Some(id) = commit_error.published_artifact {
                    ticket.take();
                    if destination
                        .retire_ready_if_current(&transfer.entry.key, id, destination.epoch())
                        .is_err()
                    {
                        work.report.cleanup_failed = true;
                    }
                }
                error = Some(cache_failure(&commit_error));
            }
        },
        Mode::Verify { lease, new } if transfer.offset < transfer.source.len() => {
            let amount = (transfer.source.len() - transfer.offset).min(65_536) as usize;
            let mut a = [0_u8; 65_536];
            let mut b = [0_u8; 65_536];
            if transfer.source.read_exact(&mut a[..amount]).is_err()
                || lease.read_exact(&mut b[..amount]).is_err()
            {
                error = Some(MigrationCopyFailure::Io);
            } else if a[..amount] != b[..amount] {
                error = Some(if *new {
                    MigrationCopyFailure::InvalidArtifact
                } else {
                    MigrationCopyFailure::Conflict
                });
            } else {
                // Bind the proof to actual verified destination readback.
                transfer.sha256.update(&b[..amount]);
                transfer.offset += amount as u64;
            }
        }
        Mode::Verify { lease, new } => {
            completed = Some((lease.id(), *new));
        }
    }
    if let Some(failure) = error {
        work.transfer = Some(transfer);
        fail(shared, work, failure);
        return true;
    }
    if let Some((destination_id, new)) = completed {
        let source_id = transfer.entry.id;
        work.products.push(Product {
            key: transfer.entry.key,
            id: source_id,
            destination_id,
            length: transfer.source.len(),
            sha256: transfer.sha256.finalize().into(),
        });
        drop(transfer.source);
        drop(transfer.mode);
        if new {
            work.report.copied += 1;
        } else {
            work.report.reused += 1;
        }
    } else {
        work.transfer = Some(transfer);
    }
    *current = Some(work);
    true
}

fn roots_overlap(a: &RootAttestation, b: &RootAttestation) -> bool {
    a.owner_lock_identity() == b.owner_lock_identity()
        || a.owned_root().starts_with(b.owned_root())
        || b.owned_root().starts_with(a.owned_root())
}

mod fresh;
mod successor;
pub(super) use successor::verify_successor;

mod destination;
pub(crate) mod retirement;
pub use retirement::{
    MigrationRetirementId, MigrationRetirementOutcome, MigrationRetirementReport,
};
