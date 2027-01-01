use crate::artifact::{err, id, key_from_row};
use crate::*;
use std::{
    fs, io,
    sync::atomic::{AtomicBool, Ordering},
};
impl Cache {
    pub(crate) fn cleanup_report(
        &self,
        outcomes: Vec<RemovalOutcome>,
        cancelled: bool,
    ) -> CleanupReport {
        let rows = self.index["entries"].as_array().unwrap();
        CleanupReport {
            outcomes,
            cancelled,
            remaining_retired_entries: rows.iter().filter(|r| r["state"] == "retired").count()
                as u16,
            remaining_payload_charge_bytes: rows
                .iter()
                .map(|r| r["charge"].as_u64().unwrap())
                .sum(),
            active_read_leases: self.lease_total.load(Ordering::Acquire) as u16,
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut categories = [
            CategoryUsage {
                category: Category::Preparation,
                entries: 0,
                ready: 0,
                staging: 0,
                retired: 0,
                actual_bytes: 0,
                charged_bytes: 0,
            },
            CategoryUsage {
                category: Category::Thumbnail,
                entries: 0,
                ready: 0,
                staging: 0,
                retired: 0,
                actual_bytes: 0,
                charged_bytes: 0,
            },
            CategoryUsage {
                category: Category::Font,
                entries: 0,
                ready: 0,
                staging: 0,
                retired: 0,
                actual_bytes: 0,
                charged_bytes: 0,
            },
        ];
        let entries = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let n = id(r);
                let key = key_from_row(r);
                let state = match r["state"].as_str().unwrap() {
                    "ready" => EntryState::Ready,
                    "staging" => EntryState::Staging,
                    _ => EntryState::Retired,
                };
                let length = r["length"].as_u64().unwrap();
                let charge = r["charge"].as_u64().unwrap();
                let idx = match key.category() {
                    Category::Preparation => 0,
                    Category::Thumbnail => 1,
                    Category::Font => 2,
                };
                let usage = &mut categories[idx];
                usage.entries += 1;
                match state {
                    EntryState::Ready => usage.ready += 1,
                    EntryState::Staging => usage.staging += 1,
                    EntryState::Retired => usage.retired += 1,
                };
                usage.actual_bytes += length;
                usage.charged_bytes += charge;
                EntrySnapshot {
                    id: ArtifactId(n),
                    key,
                    state,
                    length,
                    charged_bytes: charge,
                    active_leases: self
                        .leases
                        .get(&n)
                        .map_or(0, |v| v.load(Ordering::Acquire) as u16),
                }
            })
            .collect();
        let actual = categories.iter().map(|c| c.actual_bytes).sum();
        let charged: u64 = categories.iter().map(|c| c.charged_bytes).sum();
        Snapshot {
            selected_parent: self.parent.clone(),
            owned_root: self.root.clone(),
            epoch: self.epoch(),
            limits: self.limits,
            entries,
            categories,
            active_productions: self.productions.len() as u16,
            active_read_leases: self.lease_total.load(Ordering::Acquire) as u16,
            payload_actual_bytes: actual,
            payload_charged_bytes: charged,
            metadata_actual_bytes: self.metadata_actual,
            metadata_reserved_bytes: METADATA_RESERVATION,
            total_charged_bytes: METADATA_RESERVATION + charged,
            unknown_entries_seen: self.unknown,
            scan_incomplete: self.scan_incomplete,
            root_usage_incomplete: self.scan_incomplete || self.unknown > 0,
            poisoned: self.poisoned,
            closed: self.closed,
        }
    }
    pub fn maintenance(
        &mut self,
        max_entries: usize,
        cancelled: &AtomicBool,
    ) -> Result<CleanupReport, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Maintenance));
        }
        self.scan_root();
        self.cleanup(max_entries, cancelled, None)
    }
    pub(crate) fn cleanup(
        &mut self,
        max_entries: usize,
        cancelled: &AtomicBool,
        only: Option<u64>,
    ) -> Result<CleanupReport, CacheError> {
        if self.poisoned {
            let mut error = err(ErrorCode::Corrupt, Stage::Maintenance);
            error.partial = Some(Box::new(PartialReport::Cleanup(
                self.cleanup_report(Vec::new(), false),
            )));
            return Err(error);
        }
        let ids: Vec<u64> = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["state"] == "retired" && only.is_none_or(|n| id(r) == n))
            .take(max_entries.min(512))
            .map(id)
            .collect();
        let mut outcomes = Vec::new();
        for n in ids {
            if cancelled.load(Ordering::Acquire) {
                return Ok(self.cleanup_report(outcomes, true));
            }
            let i = self.index["entries"]
                .as_array()
                .unwrap()
                .iter()
                .position(|r| id(r) == n)
                .unwrap();
            let charge = self.index["entries"][i]["charge"].as_u64().unwrap();
            let mut outcome = RemovalOutcome {
                id: ArtifactId(n),
                status: RemovalStatus::Missing,
                charged_bytes_before: charge,
                physically_removed_bytes: 0,
                released_charge_bytes: 0,
            };
            if self
                .leases
                .get(&n)
                .is_some_and(|v| v.load(Ordering::Acquire) > 0)
            {
                outcome.status = RemovalStatus::Deferred(DeferredReason::ActiveLease);
                outcomes.push(outcome);
                continue;
            }
            if let Err(mut e) = self.recheck() {
                e.partial = Some(Box::new(PartialReport::Cleanup(
                    self.cleanup_report(outcomes, false),
                )));
                return Err(e);
            }
            let mut present = Vec::new();
            let mut failure = None;
            let extensions: &[&str] = match self.index["entries"][i]["file"].as_str().unwrap() {
                "unallocated" => &[],
                "blob" => &["blob"],
                "part" => &["part"],
                _ => &["part", "blob"],
            };
            for ext in extensions {
                let path = self.root.join(format!("{n:016x}.{ext}"));
                match fs::symlink_metadata(&path) {
                    Ok(m) => {
                        if let Err(e) = crate::ownership::checked(&path, false) {
                            failure = Some(FileFailure {
                                stage: Stage::Maintenance,
                                kind: e
                                    .io_error
                                    .as_ref()
                                    .map_or(io::ErrorKind::InvalidData, io::Error::kind),
                                raw_os_error: e.io_error.and_then(|e| e.raw_os_error()),
                            });
                            break;
                        }
                        present.push((path, m.len()));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => {
                        failure = Some(FileFailure {
                            stage: Stage::Maintenance,
                            kind: e.kind(),
                            raw_os_error: e.raw_os_error(),
                        });
                        break;
                    }
                }
            }
            if present.len() > 1 {
                failure = Some(FileFailure {
                    stage: Stage::Maintenance,
                    kind: io::ErrorKind::InvalidData,
                    raw_os_error: None,
                });
            }
            if let Some(f) = failure {
                outcome.status = RemovalStatus::Failed(f);
                outcomes.push(outcome);
                continue;
            }
            if let Some((path, len)) = present.pop() {
                match fs::remove_file(path) {
                    Ok(()) => {
                        outcome.status = RemovalStatus::Removed;
                        outcome.physically_removed_bytes = len;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => {
                        outcome.status = RemovalStatus::Failed(FileFailure {
                            stage: Stage::Maintenance,
                            kind: e.kind(),
                            raw_os_error: e.raw_os_error(),
                        });
                        outcomes.push(outcome);
                        continue;
                    }
                }
            }
            let mut next = self.index.clone();
            next["entries"].as_array_mut().unwrap().remove(i);
            if let Err(mut e) = self.persist(next) {
                outcomes.push(outcome);
                e.partial = Some(Box::new(PartialReport::Cleanup(
                    self.cleanup_report(outcomes, false),
                )));
                return Err(e);
            }
            outcome.released_charge_bytes = charge;
            self.outstanding.remove(&n);
            self.leases.remove(&n);
            outcomes.push(outcome);
        }
        Ok(self.cleanup_report(outcomes, false))
    }
    pub fn clear(
        &mut self,
        scope: ClearScope,
        cancelled: &AtomicBool,
    ) -> Result<ClearReport, CacheError> {
        self.clear_inner(scope, cancelled)
    }
    fn clear_inner(
        &mut self,
        scope: ClearScope,
        cancelled: &AtomicBool,
    ) -> Result<ClearReport, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Clear));
        }
        let mut report = ClearReport {
            epoch: self.epoch(),
            logically_invalidated: false,
            invalidated_ready_entries: 0,
            invalidated_productions: 0,
            cancelled: false,
            cleanup: self.cleanup_report(Vec::new(), false),
        };
        let Some(epoch) = self.epoch().checked_add(1) else {
            let mut e = err(ErrorCode::Bounds, Stage::Clear);
            e.partial = Some(Box::new(PartialReport::Clear(report)));
            return Err(e);
        };
        let mut next = self.index.clone();
        next["epoch"] = epoch.into();
        for row in next["entries"].as_array_mut().unwrap() {
            let state = row["state"].as_str().unwrap();
            let matching = match &scope {
                ClearScope::All => true,
                ClearScope::Category(c) => key_from_row(row).category() == *c,
                ClearScope::Media(s) => key_from_row(row).source() == s,
                ClearScope::Sources(all) => all.contains(key_from_row(row).source()),
            };
            if state == "staging" {
                report.invalidated_productions += 1;
                row["state"] = "retired".into();
            } else if state == "ready" && matching {
                report.invalidated_ready_entries += 1;
                row["state"] = "retired".into();
            }
        }
        if let Err(mut e) = self.persist(next) {
            report.invalidated_ready_entries = 0;
            report.invalidated_productions = 0;
            e.partial = Some(Box::new(PartialReport::Clear(report)));
            return Err(e);
        }
        report.epoch = epoch;
        report.logically_invalidated = true;
        self.productions.clear();

        match self.cleanup(512, cancelled, None) {
            Ok(cleanup) => {
                report.cancelled = cleanup.cancelled;
                report.cleanup = cleanup;
                Ok(report)
            }
            Err(mut e) => {
                if let Some(partial) = e.partial.take()
                    && let PartialReport::Cleanup(c) = *partial
                {
                    report.cancelled = c.cancelled;
                    report.cleanup = c;
                }
                e.partial = Some(Box::new(PartialReport::Clear(report)));
                Err(e)
            }
        }
    }
    pub fn abort(&mut self, ticket: Ticket) -> Result<CleanupReport, CacheError> {
        if self.closed {
            return Err(err(ErrorCode::Closed, Stage::Abort));
        }
        let n = ticket.id().0;
        if ticket.incarnation != self.incarnation || !self.outstanding.contains(&n) {
            return Err(err(ErrorCode::StaleTicket, Stage::Abort));
        }
        let Some(i) = self.index["entries"]
            .as_array()
            .unwrap()
            .iter()
            .position(|r| id(r) == n && (r["state"] == "staging" || r["state"] == "retired"))
        else {
            return Err(err(ErrorCode::StaleTicket, Stage::Abort));
        };
        if self.index["entries"][i]["state"] == "staging" {
            let mut next = self.index.clone();
            next["entries"][i]["state"] = "retired".into();
            if let Err(mut error) = self.persist(next) {
                error.partial = Some(Box::new(PartialReport::Cleanup(
                    self.cleanup_report(Vec::new(), false),
                )));
                return Err(error);
            }
        }
        self.productions.remove(&n);
        self.cleanup(1, &AtomicBool::new(false), Some(n))
    }
    pub fn close(&mut self) -> Result<CloseReport, CacheError> {
        if let Some(mut report) = self.cached_close.clone() {
            report.cleanup.active_read_leases = self.lease_total.load(Ordering::Acquire) as u16;
            report.root_lock_retained_by_leases = report.cleanup.active_read_leases > 0;
            return Ok(report);
        }
        self.closed = true;
        let mut next = self.index.clone();
        let mut changed = false;
        for row in next["entries"].as_array_mut().unwrap() {
            if row["state"] == "staging" {
                row["state"] = "retired".into();
                changed = true;
            }
        }
        let empty = self.cleanup_report(Vec::new(), false);
        if changed && let Err(mut e) = self.persist(next) {
            e.partial = Some(Box::new(PartialReport::Close(CloseReport {
                cleanup: empty,
                root_lock_retained_by_leases: self.lease_total.load(Ordering::Acquire) > 0,
            })));
            return Err(e);
        }
        self.productions.clear();
        match self.cleanup(512, &AtomicBool::new(false), None) {
            Ok(cleanup) => {
                let report = CloseReport {
                    root_lock_retained_by_leases: cleanup.active_read_leases > 0,
                    cleanup,
                };
                self.cached_close = Some(report.clone());
                Ok(report)
            }
            Err(mut e) => {
                let cleanup = match e.partial.take().map(|p| *p) {
                    Some(PartialReport::Cleanup(c)) => c,
                    _ => self.cleanup_report(Vec::new(), false),
                };
                e.partial = Some(Box::new(PartialReport::Close(CloseReport {
                    root_lock_retained_by_leases: cleanup.active_read_leases > 0,
                    cleanup,
                })));
                Err(e)
            }
        }
    }
}
