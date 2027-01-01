use crate::*;
use player_cache::{Cache, PartialReport, Ticket};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

struct Work {
    id: JobId,
    request: Arc<JobRequest>,
    epoch: u64,
    factory: Box<dyn ProducerFactory>,
    producer: Option<Box<dyn Producer>>,
    ticket: Option<Ticket>,
    written: u64,
    cleanup: Option<CleanupReport>,
}
impl Work {
    fn result(&mut self, outcome: TerminalOutcome) -> TerminalResult {
        TerminalResult {
            id: self.id,
            correlation: self.request.correlation,
            epoch: self.epoch,
            outcome,
            cleanup: self.cleanup.take(),
        }
    }
}

pub(crate) fn entry(
    shared: Arc<Shared>,
    options: CacheOptions,
    open_cache: CacheOpener,
    expected: Option<player_cache::RootAttestation>,
    verification: Option<VerifiedMigrationCopy>,
) {
    // Cache and every worker product leave scope before the exit acknowledgement is published.
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        run(&shared, options, open_cache, expected, verification)
    }));
    let mut state = shared.lock();
    if outcome.is_err() {
        state
            .status
            .failure
            .get_or_insert_with(|| "background owner panicked; clean drain unproven".into());
        state.scheduler.close();
    }
    state.status.state = ServiceState::Exited;
    drop(state);
    shared.wake.notify_all();
}

fn snapshot_with_ready_charge(cache: &Cache) -> (Arc<player_cache::Snapshot>, u64) {
    let snapshot = cache.snapshot();
    let ready_charged_bytes = snapshot
        .entries
        .iter()
        .filter(|entry| entry.state == player_cache::EntryState::Ready)
        .map(|entry| entry.charged_bytes)
        .sum();
    (Arc::new(snapshot), ready_charged_bytes)
}

fn publish(shared: &Shared, cache: &Cache) {
    let (snapshot, ready_charged_bytes) = snapshot_with_ready_charge(cache);
    let old = {
        let mut state = shared.lock();
        state.ready_charged_bytes = ready_charged_bytes;
        state.status.cache.replace(snapshot)
    };
    // Potentially large catalog destruction never happens under the command gate.
    drop(old);
}

enum FairControl {
    Asset(asset_control::Work),
    RetiringSource,
    Maintenance(usize, Arc<AtomicBool>),
    Prune(player_cache::PruneRequest, Arc<AtomicBool>),
    Capacity(player_cache::Limits, Arc<player_cache::Snapshot>),
    Expiry(player_cache::ExpiryRequest, Arc<AtomicBool>),
}

impl State {
    fn take_fair_control(&mut self) -> Option<FairControl> {
        if let Some(work) = asset_control::take(self) {
            return Some(FairControl::Asset(work));
        }
        if migration_copy::retirement::pending(self) {
            return Some(FairControl::RetiringSource);
        }
        if let Some(slot) = &mut self.maintenance
            && let Some(limit) = slot.max_entries.take()
        {
            return Some(FairControl::Maintenance(limit, slot.cancelled.clone()));
        }
        if let Some(slot) = &mut self.prune
            && let Some(request) = slot.request.take()
        {
            return Some(FairControl::Prune(request, slot.cancelled.clone()));
        }
        if let Some(slot) = &mut self.expiry
            && let Some(request) = slot.request.take()
        {
            return Some(FairControl::Expiry(request, slot.cancelled.clone()));
        }
        let limits = self.capacity.as_mut()?.requested.take()?;
        let snapshot = self
            .status
            .cache
            .as_ref()
            .expect("ready cache owner")
            .clone();
        Some(FairControl::Capacity(limits, snapshot))
    }
}

fn run(
    shared: &Shared,
    options: CacheOptions,
    open_cache: CacheOpener,
    expected: Option<player_cache::RootAttestation>,
    verification: Option<VerifiedMigrationCopy>,
) {
    let opened = match expected {
        Some(expected) if verification.is_some() => {
            Cache::open_authenticated_with_admission_limits(options, &expected)
        }
        Some(expected) => Cache::open_authenticated(options, &expected),
        None => open_cache(options),
    };
    let mut cache = match opened {
        Ok(cache) => cache,
        Err(error) => {
            shared.lock().status.failure = Some(bounded(error.to_string()));
            return;
        }
    };

    // Keep the non-Clone origin authority on this owner through its lifetime.
    let mut verified_migration = verification;
    if let Some(proof) = &verified_migration
        && let Err(failure) = migration_copy::verify_successor(&mut cache, proof, shared)
    {
        // This startup has admitted no work. Dropping the owner preserves failed
        // Ready rows and bytes; ordinary Close cleanup would be destructive here.
        shared.lock().status.failure = Some(failure.into());
        return;
    }
    let root_attestation = cache.root_attestation().ok().map(Arc::new);
    let (snapshot, ready_charged_bytes) = snapshot_with_ready_charge(&cache);
    {
        let mut state = shared.lock();
        state.ready_charged_bytes = ready_charged_bytes;
        state.status.cache = Some(snapshot);
        state.root_attestation = root_attestation;
        state.origin_unsettled = verified_migration.is_some();
        state.epoch = cache.epoch();
        state.scheduler =
            Scheduler::new(state.limits.clone(), RootEpoch(state.epoch)).expect("validated limits");
        if state.status.state == ServiceState::Closing {
            state.scheduler.close();
        } else {
            state.status.state = ServiceState::Ready;
        }
    }
    let mut work: Vec<Work> = Vec::new();
    let mut migration: Option<migration_copy::Work> = None;
    let mut retiring_source: Option<migration_copy::retirement::Work> = None;
    // Maintenance, prune and capacity share one fairness turn before an eligible job.
    let mut maintenance_since_dispatch = false;
    loop {
        // Prune completed products before pulling more pending factories; <=32 work owners.
        let completed = {
            let state = shared.lock();
            work.iter()
                .filter(|work| {
                    state
                        .slots
                        .iter()
                        .all(|slot| slot.id != work.id || slot.result.is_some())
                })
                .map(|work| work.id)
                .collect::<Vec<_>>()
        };
        work.retain(|work| !completed.contains(&work.id));
        {
            let mut state = shared.lock();
            ingest(&mut state, &mut work);
        }
        reconcile(shared, &mut work);
        let migration_jobs_done = {
            let state = shared.lock();
            migration_copy::pending(&state)
                .then(|| state.slots.iter().all(|slot| slot.result.is_some()))
        };
        if let Some(jobs_done) = migration_jobs_done {
            // Drop terminal factories on the next ordinary loop before snapshotting.
            if jobs_done && !work.is_empty() {
                continue;
            }
            if migration_copy::tick(
                shared,
                &mut cache,
                &mut migration,
                jobs_done && work.is_empty(),
            ) {
                continue;
            }
        }
        let clear = {
            let mut state = shared.lock();
            state.clear.as_mut().and_then(|clear| {
                clear
                    .scope
                    .take()
                    .map(|scope| (scope, clear.cancelled.clone()))
            })
        };
        if let Some((scope, cancelled)) = clear {
            apply_clear(shared, &mut cache, &mut work, scope, &cancelled);
            continue;
        }
        let fair_control = if !maintenance_since_dispatch {
            shared.lock().take_fair_control()
        } else {
            None
        };
        if let Some(control) = fair_control {
            match control {
                FairControl::RetiringSource => {
                    if let Some(proof) = &verified_migration
                        && migration_copy::retirement::apply(
                            shared,
                            &cache,
                            proof,
                            &mut retiring_source,
                        )
                    {
                        verified_migration.take();
                    }
                }
                FairControl::Asset(work) => {
                    asset_control::apply(shared, &mut cache, work);
                    publish(shared, &cache);
                }
                FairControl::Maintenance(limit, cancelled) => {
                    apply_maintenance(shared, &mut cache, limit, &cancelled);
                }
                FairControl::Prune(request, cancelled) => {
                    apply_prune(shared, &mut cache, request, &cancelled);
                }
                FairControl::Capacity(limits, snapshot) => {
                    apply_capacity(shared, &mut cache, limits, snapshot);
                }
                FairControl::Expiry(request, cancelled) => {
                    apply_expiry(shared, &mut cache, request, &cancelled);
                }
            }
            maintenance_since_dispatch = true;
            continue;
        }

        let dispatch = {
            let mut state = shared.lock();
            // Admission and factory transfer are atomic with the scheduler's selection.
            ingest(&mut state, &mut work);
            // Admission may have notified after the earlier migration sample.
            // Recheck before selection/wait without starving an observed drain.
            if migration_jobs_done.is_none() && migration_copy::pending(&state) {
                continue;
            }
            if state.clear_pending()
                || (!maintenance_since_dispatch && state.fair_control_pending())
            {
                continue;
            }
            let now = Instant::now();
            let dispatch = state.scheduler.next(now);
            if let Some(dispatch) = dispatch
                && dispatch.fresh_attempt
                && let Some(slot) = state.slots.iter_mut().find(|slot| slot.id == dispatch.id)
            {
                slot.attempt_started = Some(now);
            }
            if let Some(dispatch) = dispatch {
                maintenance_since_dispatch = false;
                dispatch
            } else {
                if state.fair_control_pending() {
                    // No eligible job needs a fairness turn; service a queued control now.
                    maintenance_since_dispatch = false;
                    continue;
                }
                if state.closing()
                    && !state.clear_pending()
                    && state.slots.iter().all(|slot| slot.result.is_some())
                {
                    break;
                }
                // `next` may have expired a never-started job; publish its acknowledgement
                // and drop its unused factory outside this gate before sleeping.
                let unreported = state.scheduler.snapshot().records.iter().any(|record| {
                    matches!(
                        record.state,
                        JobState::Cancelled | JobState::Superseded | JobState::Failed
                    ) && state
                        .slots
                        .iter()
                        .any(|slot| slot.id == record.id && slot.result.is_none())
                });
                if unreported {
                    continue;
                }

                let timeout = state.scheduler.next_wakeup(Instant::now());
                if timeout == Some(Duration::ZERO) {
                    continue;
                }

                // Selection, predicate and atomic condvar unlock/wait share one gate.
                // Submit/cancel/clear/Close therefore cannot notify into an unchecked gap.
                state = match timeout {
                    Some(duration) => {
                        shared
                            .wake
                            .wait_timeout(state, duration)
                            .unwrap_or_else(|error| error.into_inner())
                            .0
                    }
                    None => shared
                        .wake
                        .wait(state)
                        .unwrap_or_else(|error| error.into_inner()),
                };
                drop(state);
                continue;
            }
        };
        let index=work.iter().position(|work|work.id==dispatch.id).unwrap_or_else(||{
                let state=shared.lock();
                panic!("runtime descriptor absent: selected={:?}, worker_ids={:?}, pending_factory_ids={:?}",dispatch.id,work.iter().map(|work|work.id).collect::<Vec<_>>(),state.slots.iter().filter(|slot|slot.factory.is_some()).map(|slot|slot.id).collect::<Vec<_>>());
            });
        let current = &mut work[index];
        match dispatch.kind {
            DispatchKind::Cleanup => {
                cleanup(&mut cache, current);
                publish(shared, &cache);
                let outcome = shared
                    .lock()
                    .scheduler
                    .finish_stopped(current.id)
                    .expect("cleanup dispatch stop");
                store(shared, current, outcome_result(outcome, None));
            }
            DispatchKind::Step => step(shared, &mut cache, current, dispatch),
        }
    }
    // No producer survives Close; retained result leases intentionally can.
    drop(work);
    let report = cache.close();
    publish(shared, &cache);
    match report {
        Ok(report) => {
            shared.lock().status.cleanup = Some(Arc::new(report));
        }
        Err(error) => {
            let partial = match error.partial.as_deref() {
                Some(PartialReport::Close(report)) => Some(Arc::new(report.clone())),
                _ => None,
            };
            let mut state = shared.lock();
            state
                .status
                .failure
                .get_or_insert_with(|| bounded(error.to_string()));
            state.status.cleanup = partial;
        }
    }
}

fn ingest(state: &mut State, work: &mut Vec<Work>) {
    for slot in &mut state.slots {
        if let Some(factory) = slot.factory.take() {
            work.push(Work {
                id: slot.id,
                request: slot.request.clone(),
                epoch: slot.epoch,
                factory,
                producer: None,
                ticket: None,
                written: 0,
                cleanup: None,
            });
        }
    }
}

fn reconcile(shared: &Shared, work: &mut Vec<Work>) {
    let automatic = {
        let state = shared.lock();
        state
            .scheduler
            .snapshot()
            .records
            .iter()
            .filter_map(|record| {
                if state
                    .slots
                    .iter()
                    .any(|slot| slot.id == record.id && slot.result.is_none())
                {
                    match record.state {
                        JobState::Cancelled => Some((record.id, TerminalOutcome::Cancelled)),
                        JobState::Superseded => Some((record.id, TerminalOutcome::Superseded)),
                        JobState::Failed => Some((
                            record.id,
                            TerminalOutcome::Failed(failure(
                                FailureClass::Deadline,
                                "queued job elapsed budget",
                            )),
                        )),
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    for (id, outcome) in automatic {
        if let Some(index) = work.iter().position(|work| work.id == id) {
            let mut current = work.remove(index);
            let result = current.result(outcome);
            // Automatic terminals were never dispatched and own no partial/producer.
            debug_assert!(current.ticket.is_none() && current.producer.is_none());
            drop(current);
            if let Some(slot) = shared.lock().slots.iter_mut().find(|slot| slot.id == id) {
                slot.result = Some(result);
            }
        }
    }
}

fn stopped(shared: &Shared, id: JobId) -> bool {
    let state = shared.lock();
    state.closing()
        || state.clear_pending()
        || matches!(
            state.scheduler.job_progress(id),
            Some((JobState::CancelRequested, _))
        )
}
fn pause(shared: &Shared, id: JobId) {
    shared
        .lock()
        .scheduler
        .yield_job(id, Instant::now())
        .expect("return outstanding step");
}

fn step(shared: &Shared, cache: &mut Cache, work: &mut Work, dispatch: Dispatch) {
    if dispatch.fresh_attempt {
        work.written = 0;
        let lookup = cache.lookup(&work.request.key);
        publish(shared, cache);
        match lookup {
            Ok(Some(artifact)) => {
                commit(shared, cache, work, Some(artifact));
                return;
            }
            Err(error) => {
                fail(shared, cache, work, cache_failure(&error));
                return;
            }
            Ok(None) => {}
        }
        if stopped(shared, work.id) {
            pause(shared, work.id);
            return;
        }

        match cache.reserve(
            work.request.key.clone(),
            work.request.reservation.temporary_bytes,
        ) {
            Ok(ticket) => {
                work.ticket = Some(ticket);
            }
            Err(error) => {
                publish(shared, cache);
                fail(shared, cache, work, cache_failure(&error));
                return;
            }
        }
        publish(shared, cache);
        if stopped(shared, work.id) {
            pause(shared, work.id);
            return;
        }
        match catch_unwind(AssertUnwindSafe(|| work.factory.create(dispatch.attempt))) {
            Ok(Ok(producer)) => work.producer = Some(producer),
            Ok(Err(error)) => {
                fail(shared, cache, work, error);
                return;
            }
            Err(_) => {
                fail(
                    shared,
                    cache,
                    work,
                    failure(FailureClass::Permanent, "producer factory panicked"),
                );
                return;
            }
        }
    }
    if stopped(shared, work.id) {
        pause(shared, work.id);
        return;
    }
    let mut context = JobContext {
        shared,
        id: work.id,
        cache,
        ticket: work.ticket.as_ref().expect("active production ticket"),
        maximum: work.request.reservation.temporary_bytes,
        working_maximum: work.request.reservation.working_bytes,
        written: &mut work.written,
        step_bytes: 0,
        error: None,
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        work.producer
            .as_mut()
            .expect("active producer")
            .step(&mut context)
    }));
    let checkpoint = context.checkpoint();
    let error = context.error.take();
    if stopped(shared, work.id) {
        pause(shared, work.id);
        return;
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(_) => StepOutcome::Fail(failure(FailureClass::Permanent, "producer step panicked")),
    };
    if let Some(error) = error.or_else(|| checkpoint.err()) {
        fail(shared, cache, work, error);
        return;
    }
    match outcome {
        StepOutcome::Yield => pause(shared, work.id),
        StepOutcome::Wait(duration) => {
            let now = Instant::now();
            let due = now
                .checked_add(duration)
                .filter(|_| !duration.is_zero() && duration <= Duration::from_millis(250));
            match due {
                Some(due) => shared
                    .lock()
                    .scheduler
                    .yield_until(work.id, now, due)
                    .expect("return outstanding deferred step"),
                None => fail(
                    shared,
                    cache,
                    work,
                    failure(FailureClass::Permanent, "invalid producer wait duration"),
                ),
            }
        }
        StepOutcome::Fail(error) => fail(shared, cache, work, error),
        StepOutcome::Complete => commit(shared, cache, work, None),
    }
}

fn commit(shared: &Shared, cache: &mut Cache, work: &mut Work, reused: Option<ReadLease>) {
    let gate = {
        let mut state = shared.lock();
        if state.clear_pending()
            || state.closing()
            || state.epoch != work.epoch
            || cache.epoch() != work.epoch
            || !state.slots.iter().any(|slot| {
                slot.id == work.id
                    && slot.epoch == work.epoch
                    && slot.request.correlation == work.request.correlation
                    && Arc::ptr_eq(&slot.request, &work.request)
            })
        {
            false
        } else {
            state
                .scheduler
                .begin_commit(work.id, Instant::now())
                .is_ok()
        }
    };
    if !gate {
        drop(reused);
        pause(shared, work.id);
        return;
    }

    if let Some(producer) = work.producer.take()
        && catch_unwind(AssertUnwindSafe(|| drop(producer))).is_err()
    {
        drop(reused);
        fail(
            shared,
            cache,
            work,
            failure(FailureClass::Permanent, "producer destructor panicked"),
        );
        return;
    }
    let was_reused = reused.is_some();
    let result = match reused {
        Some(artifact) => Ok(artifact),
        None => cache.commit(work.ticket.as_ref().expect("commit ticket")),
    };
    match result {
        Ok(artifact) => {
            work.ticket.take();
            publish(shared, cache);
            let result = work.result(TerminalOutcome::Succeeded {
                artifact,
                reused: was_reused,
            });
            let mut state = shared.lock();
            state
                .scheduler
                .finish_success(work.id, 1024)
                .expect("actual committed success");
            state
                .slots
                .iter_mut()
                .find(|slot| slot.id == work.id)
                .expect("success slot")
                .result = Some(result);
        }
        Err(error) => {
            if error.published_artifact.is_some() {
                work.ticket.take();
            }
            publish(shared, cache);
            fail(shared, cache, work, cache_failure(&error));
        }
    }
}

fn merge_cleanup(work: &mut Work, report: &CleanupReport, only: player_cache::ArtifactId) {
    let aggregate = work.cleanup.get_or_insert_with(|| CleanupReport {
        outcomes: Vec::new(),
        cancelled: false,
        remaining_retired_entries: 0,
        remaining_payload_charge_bytes: 0,
        active_read_leases: 0,
    });
    for outcome in report.outcomes.iter().filter(|outcome| outcome.id == only) {
        if let Some(previous) = aggregate
            .outcomes
            .iter_mut()
            .find(|previous| previous.id == only)
        {
            *previous = *outcome;
        } else if aggregate.outcomes.len() < 2 {
            aggregate.outcomes.push(*outcome);
        }
    }
    aggregate.cancelled |= report.cancelled;
    aggregate.remaining_retired_entries = report.remaining_retired_entries;
    aggregate.remaining_payload_charge_bytes = report.remaining_payload_charge_bytes;
    aggregate.active_read_leases = report.active_read_leases;
}
fn cleanup(cache: &mut Cache, work: &mut Work) {
    if let Some(producer) = work.producer.take() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(producer)));
    }
    if let Some(ticket) = work.ticket.take() {
        let id = ticket.id();
        match cache.abort(ticket) {
            Ok(report) => merge_cleanup(work, &report, id),
            Err(error) => {
                if let Some(PartialReport::Cleanup(report)) = error.partial.as_deref() {
                    merge_cleanup(work, report, id);
                } else {
                    let snapshot = cache.snapshot();
                    merge_cleanup(
                        work,
                        &CleanupReport {
                            outcomes: Vec::new(),
                            cancelled: false,
                            remaining_retired_entries: snapshot
                                .entries
                                .iter()
                                .filter(|entry| entry.state == player_cache::EntryState::Retired)
                                .count()
                                as u16,
                            remaining_payload_charge_bytes: snapshot.payload_charged_bytes,
                            active_read_leases: snapshot.active_read_leases,
                        },
                        id,
                    );
                }
            }
        }
    }
}
fn outcome_result(outcome: jobs::TerminalOutcome, error: Option<JobFailure>) -> TerminalOutcome {
    match outcome {
        jobs::TerminalOutcome::Cancelled => TerminalOutcome::Cancelled,
        jobs::TerminalOutcome::Superseded => TerminalOutcome::Superseded,
        jobs::TerminalOutcome::Failed(class) => TerminalOutcome::Failed(match error {
            Some(mut error) => {
                error.class = class;
                error.message = bounded(error.message);
                error
            }
            None => failure(class, "job stopped"),
        }),
        jobs::TerminalOutcome::Succeeded => unreachable!("success requires a real lease"),
    }
}
fn store(shared: &Shared, work: &mut Work, outcome: TerminalOutcome) {
    let result = work.result(outcome);
    shared
        .lock()
        .slots
        .iter_mut()
        .find(|slot| slot.id == work.id)
        .expect("retained terminal slot")
        .result = Some(result);
}
fn fail(shared: &Shared, cache: &mut Cache, work: &mut Work, mut error: JobFailure) {
    error.message = bounded(error.message);
    cleanup(cache, work);
    publish(shared, cache);
    let disposition = shared
        .lock()
        .scheduler
        .finish_failure(work.id, error.class, Instant::now())
        .expect("returned attempt failure");
    if let FailureDisposition::Terminal(outcome) = disposition {
        store(shared, work, outcome_result(outcome, Some(error)));
    }
}

fn apply_clear(
    shared: &Shared,
    cache: &mut Cache,
    work: &mut [Work],
    scope: ClearScope,
    cancelled: &AtomicBool,
) {
    let result = cache.clear(scope, cancelled);
    match result {
        Ok(report) => {
            // Root-wide invalidation transfers all old ticket ownership to Cache cleanup rows.
            for current in work.iter_mut() {
                if let Some(ticket) = current.ticket.take() {
                    merge_cleanup(current, &report.cleanup, ticket.id());
                }
                if let Some(producer) = current.producer.take() {
                    let _ = catch_unwind(AssertUnwindSafe(|| drop(producer)));
                }
            }
            let epoch = report.epoch;
            publish(shared, cache);
            let mut state = shared.lock();
            state
                .scheduler
                .advance_epoch(RootEpoch(epoch))
                .expect("clear boundary epoch");
            state.epoch = epoch;
            state.clear.as_mut().expect("accepted clear slot").result =
                Some(ClearResult::Finished(report));
        }
        Err(error) => {
            let message = bounded(error.to_string());
            publish(shared, cache);
            let mut state = shared.lock();
            state.scheduler.close();
            state.status.state = ServiceState::Closing;
            state.status.failure.get_or_insert(message);
            state.clear.as_mut().expect("failed clear slot").result =
                Some(ClearResult::Failed(error));
        }
    }
}

fn apply_maintenance(shared: &Shared, cache: &mut Cache, limit: usize, cancelled: &AtomicBool) {
    let result = cache.maintenance(limit, cancelled);
    publish(shared, cache);
    let mut state = shared.lock();
    let result = match result {
        Ok(report) => MaintenanceResult::Finished(report),
        Err(error) => {
            // A failed index publication can poison Cache. Never guess that retries/jobs are safe.
            state.scheduler.close();
            state.status.state = ServiceState::Closing;
            state
                .status
                .failure
                .get_or_insert_with(|| bounded(error.to_string()));
            MaintenanceResult::Failed(error)
        }
    };
    state
        .maintenance
        .as_mut()
        .expect("accepted maintenance slot")
        .result = Some(result);
}

fn apply_prune(
    shared: &Shared,
    cache: &mut Cache,
    request: player_cache::PruneRequest,
    cancelled: &AtomicBool,
) {
    let result = cache.prune_ready(request, cancelled);
    publish(shared, cache);
    let mut state = shared.lock();
    let result = match result {
        Ok(report) => PruneResult::Finished(report),
        Err(error) => {
            // As with maintenance, a failed publication may have poisoned Cache.
            state.scheduler.close();
            state.status.state = ServiceState::Closing;
            state
                .status
                .failure
                .get_or_insert_with(|| bounded(error.to_string()));
            PruneResult::Failed(error)
        }
    };
    state.prune.as_mut().expect("accepted prune slot").result = Some(result);
}

fn apply_expiry(
    shared: &Shared,
    cache: &mut Cache,
    request: player_cache::ExpiryRequest,
    cancelled: &AtomicBool,
) {
    let result = cache.expire_ready(request, cancelled);
    publish(shared, cache);
    let mut state = shared.lock();
    let result = match result {
        Ok(report) => ExpiryResult::Finished(report),
        Err(error) => {
            state.scheduler.close();
            state.status.state = ServiceState::Closing;
            state
                .status
                .failure
                .get_or_insert_with(|| bounded(error.to_string()));
            ExpiryResult::Failed(error)
        }
    };
    state.expiry.as_mut().expect("accepted expiry slot").result = Some(result);
}

fn apply_capacity(
    shared: &Shared,
    cache: &mut Cache,
    limits: player_cache::Limits,
    snapshot: Arc<player_cache::Snapshot>,
) {
    // Only this worker publishes cache snapshots. Copy the existing catalog outside
    // the command gate and only when the limits observed by clients must change.
    let replacement = (snapshot.limits != limits).then(|| {
        let mut updated = (*snapshot).clone();
        updated.limits = limits;
        Arc::new(updated)
    });
    let mut state = shared.lock();
    let cancelled = state.closing()
        || state
            .capacity
            .as_ref()
            .expect("accepted capacity slot")
            .cancelled
            .load(Ordering::Acquire);
    let result = if cancelled {
        CapacityResult::Cancelled
    } else {
        // Scalar validation and assignment only. Cancel, Close, the effective
        // limits and the acknowledgement all linearize on this gate.
        match cache.set_admission_limits(limits) {
            Ok(()) => {
                if let Some(replacement) = replacement {
                    // Only limits changed. The published Ready subtotal still matches these entries.
                    state.status.cache = Some(replacement);
                }
                CapacityResult::Applied(limits)
            }
            Err(error) => CapacityResult::Failed(error),
        }
    };
    state
        .capacity
        .as_mut()
        .expect("accepted capacity slot")
        .result = Some(result);
    drop(state);
    // This extra reference keeps any replaced catalog alive until the gate opens.
    drop(snapshot);
}
