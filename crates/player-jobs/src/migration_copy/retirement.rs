//! Exact retiring A on verified B's existing I/O owner, never another thread.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationRetirementId {
    service: u64,
    sequence: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationRetirementOutcome {
    Complete,
    Deferred,
    Stale,
    Failed,
    Cancelled,
}
#[derive(Clone, Debug)]
pub struct MigrationRetirementReport {
    pub outcome: MigrationRetirementOutcome,
    pub logically_retired: u16,
    pub source_close: Option<CloseReport>,
    pub source_cleanup: Option<CleanupReport>,
}
pub(crate) struct Slot {
    id: MigrationRetirementId,
    pub(crate) requested: bool,
    result: Option<MigrationRetirementReport>,
}
pub(crate) fn pending(state: &State) -> bool {
    state.retirement.as_ref().is_some_and(|s| s.requested)
}
impl Background {
    /// Check the retained proof on this exact live source owner without I/O.
    pub fn migration_copy_is_current(
        &self,
        id: MigrationCopyId,
        proof: &VerifiedMigrationCopy,
    ) -> bool {
        let state = self.shared.lock();
        !state.closing()
            && state.status.state == crate::ServiceState::Ready
            && state.status.failure.is_none()
            && proof.authority.load(Ordering::Acquire)
            && proof.service == state.service_id
            && proof.sequence == id.sequence
            && id.service == state.service_id
            && proof.source_epoch == state.epoch
            && state
                .root_attestation
                .as_ref()
                .is_some_and(|r| Arc::ptr_eq(r, &proof.source_root))
            && state.migration.as_ref().is_some_and(|s| {
                s.id == id
                    && s.phase == MigrationCopyPhase::AwaitingCommit
                    && s.taken
                    && s.frozen
                    && Arc::ptr_eq(&s.authority, &proof.authority)
            })
    }
    pub fn request_migration_source_retirement(
        &self,
    ) -> Result<MigrationRetirementId, MigrationCopySubmitError> {
        let mut state = self.shared.lock();
        if state.closing() {
            return Err(MigrationCopySubmitError::Closed);
        }
        if state.status.state != crate::ServiceState::Ready || !state.origin_unsettled {
            return Err(MigrationCopySubmitError::NotReady);
        }
        if state.control_slot_occupied() {
            return Err(MigrationCopySubmitError::Busy);
        }
        let sequence = state.next_migration;
        state.next_migration = sequence
            .checked_add(1)
            .ok_or(MigrationCopySubmitError::IdExhausted)?;
        let id = MigrationRetirementId {
            service: state.service_id,
            sequence,
        };
        state.retirement = Some(Slot {
            id,
            requested: true,
            result: None,
        });
        drop(state);
        self.shared.wake.notify_all();
        Ok(id)
    }
    pub fn take_migration_source_retirement(
        &self,
        id: MigrationRetirementId,
    ) -> Option<MigrationRetirementReport> {
        let mut state = self.shared.lock();
        if !state
            .retirement
            .as_ref()
            .is_some_and(|s| s.id == id && s.result.is_some())
        {
            return None;
        }
        let report = state.retirement.take()?.result;
        drop(state);
        self.shared.wake.notify_all();
        report
    }
}

/// Private filesystem state remains on the existing B I/O owner between turns.
/// One captured row per fair-control turn permits eligible B work before the next.
pub(crate) struct Work {
    id: MigrationRetirementId,
    source: Cache,
    initial: Vec<EntrySnapshot>,
    next: usize,
    report: MigrationRetirementReport,
}
fn empty_report() -> MigrationRetirementReport {
    MigrationRetirementReport {
        outcome: MigrationRetirementOutcome::Failed,
        logically_retired: 0,
        source_close: None,
        source_cleanup: None,
    }
}
fn publish(shared: &Shared, id: MigrationRetirementId, report: MigrationRetirementReport) -> bool {
    let settled = matches!(
        report.outcome,
        MigrationRetirementOutcome::Complete | MigrationRetirementOutcome::Stale
    );
    let mut state = shared.lock();
    if settled {
        state.origin_unsettled = false;
    }
    if let Some(slot) = state.retirement.as_mut().filter(|s| s.id == id) {
        slot.result = Some(report);
    }
    drop(state);
    shared.wake.notify_all();
    settled
}
/// Finalization never runs global recovery, maintenance, or Close on A.
fn finish(shared: &Shared, origin: &VerifiedMigrationCopy, work: &mut Option<Work>) -> bool {
    let mut owned = work
        .take()
        .expect("retirement owns its source on the B worker");
    if owned.report.outcome == MigrationRetirementOutcome::Complete
        && owned.source.snapshot().entries.iter().any(|r| {
            origin
                .products
                .iter()
                .any(|p| p.id == r.id && p.key == r.key)
        })
    {
        owned.report.outcome = MigrationRetirementOutcome::Deferred;
    }
    let id = owned.id;
    let report = owned.report;
    drop(owned.source);
    publish(shared, id, report)
}
fn merge_cleanup(report: &mut MigrationRetirementReport, mut next: CleanupReport) {
    if let Some(existing) = report.source_cleanup.as_mut() {
        existing.outcomes.append(&mut next.outcomes);
        existing.cancelled |= next.cancelled;
        existing.remaining_retired_entries = next.remaining_retired_entries;
        existing.remaining_payload_charge_bytes = next.remaining_payload_charge_bytes;
        existing.active_read_leases = next.active_read_leases;
    } else {
        report.source_cleanup = Some(next);
    }
}
pub(crate) fn apply(
    shared: &Shared,
    current: &Cache,
    origin: &VerifiedMigrationCopy,
    work: &mut Option<Work>,
) -> bool {
    let id = {
        let mut state = shared.lock();
        let Some(slot) = state.retirement.as_mut().filter(|s| s.requested) else {
            return false;
        };
        slot.requested = false;
        slot.id
    };
    if shared.lock().closing() {
        if let Some(active) = work.as_mut() {
            active.report.outcome = MigrationRetirementOutcome::Cancelled;
            return finish(shared, origin, work);
        }
        let mut report = empty_report();
        report.outcome = MigrationRetirementOutcome::Cancelled;
        return publish(shared, id, report);
    }
    if work.is_none() {
        let snapshot = current.snapshot();
        let options = CacheOptions {
            parent: origin.source_root.canonical_parent().to_owned(),
            protected_roots: vec![snapshot.owned_root],
            limits: snapshot.limits,
        };
        let mut report = empty_report();
        match Cache::open_authenticated_for_retirement(
            options,
            &origin.source_root,
            origin.source_epoch,
        ) {
            Err(error) => {
                if error.code == ErrorCode::Busy {
                    report.outcome = MigrationRetirementOutcome::Deferred;
                } else if error.code == ErrorCode::StaleTicket {
                    report.outcome = MigrationRetirementOutcome::Stale;
                }
                return publish(shared, id, report);
            }
            Ok(source) => {
                if source.epoch() != origin.source_epoch {
                    report.outcome = MigrationRetirementOutcome::Stale;
                    drop(source);
                    return publish(shared, id, report);
                }
                let initial = source.snapshot().entries;
                *work = Some(Work {
                    id,
                    source,
                    initial,
                    next: 0,
                    report,
                });
            }
        }
    }
    let active = work.as_mut().unwrap();
    debug_assert_eq!(active.id, id);
    let Some(product) = origin.products.get(active.next) else {
        active.report.outcome = MigrationRetirementOutcome::Complete;
        return finish(shared, origin, work);
    };
    let row = active.initial.iter().find(|r| r.id == product.id);
    if row.is_some_and(|r| r.key != product.key) {
        active.report.outcome = MigrationRetirementOutcome::Stale;
        return finish(shared, origin, work);
    }
    match row.map(|r| r.state) {
        Some(EntryState::Ready) => match active.source.retire_ready_if_current(
            &product.key,
            product.id,
            origin.source_epoch,
        ) {
            Ok(true) => {
                active.report.logically_retired += 1;
            }
            _ => return finish(shared, origin, work),
        },
        Some(EntryState::Retired) => {}
        // A previous partial attempt may have already physically removed this
        // captured ID. No missing row grants authority over a replacement ID.
        None => {}
        Some(EntryState::Staging) => {
            active.report.outcome = MigrationRetirementOutcome::Stale;
            return finish(shared, origin, work);
        }
    }
    if row.is_some() {
        let cancelled = AtomicBool::new(shared.lock().closing());
        match active.source.cleanup_retired_exact_if_current(
            &product.key,
            product.id,
            origin.source_epoch,
            &cancelled,
        ) {
            Ok(Some(cleanup)) => {
                let stopped = cleanup.cancelled
                    || cleanup.outcomes.iter().any(|r| {
                        matches!(
                            r.status,
                            player_cache::RemovalStatus::Deferred(_)
                                | player_cache::RemovalStatus::Failed(_)
                        )
                    });
                let failed = cleanup
                    .outcomes
                    .iter()
                    .any(|r| matches!(r.status, player_cache::RemovalStatus::Failed(_)));
                merge_cleanup(&mut active.report, cleanup);
                if stopped {
                    active.report.outcome = if shared.lock().closing() {
                        MigrationRetirementOutcome::Cancelled
                    } else if failed {
                        MigrationRetirementOutcome::Failed
                    } else {
                        MigrationRetirementOutcome::Deferred
                    };
                    return finish(shared, origin, work);
                }
            }
            Ok(None) => {
                active.report.outcome = MigrationRetirementOutcome::Stale;
                return finish(shared, origin, work);
            }
            Err(error) => {
                if let Some(PartialReport::Cleanup(cleanup)) = error.partial.as_deref() {
                    merge_cleanup(&mut active.report, cleanup.clone());
                }
                return finish(shared, origin, work);
            }
        }
    }
    active.next += 1;
    if active.next == origin.products.len() {
        active.report.outcome = MigrationRetirementOutcome::Complete;
        return finish(shared, origin, work);
    }
    // The existing worker's maintenance_since_dispatch flag grants an eligible
    // job its turn before dispatching the next requested retirement slice.
    if let Some(slot) = shared.lock().retirement.as_mut().filter(|s| s.id == id) {
        slot.requested = true;
    }
    false
}
