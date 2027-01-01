//! Fixed request rows on the control owners. Streaming callbacks retain only key-local facts
//! under the already-held presentation lock. Export and validation run outside those paths.
use crate::contracts::{DeliveryKey, RequestId};
use crate::session::SessionId;
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operation {
    pub session: SessionId,
    pub seek: Option<RequestId>,
}
impl Operation {
    pub fn open(session: SessionId) -> Self {
        Self {
            session,
            seek: None,
        }
    }
    pub fn seek(session: SessionId, id: RequestId) -> Self {
        Self {
            session,
            seek: Some(id),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Applied,
    UiCoalesced,
    EngineSuperseded,
    Failed,
    Rejected,
    Cancelled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fence {
    Closed,
    Replaced,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerStage {
    SpawnReturned,
    Discovery,
    EngineAccepted,
    NativeReady,
    AppReady,
    ControlsAssigned,
    SpawnStarted,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum OutputStage {
    NativeVideo,
    VideoSubmitted,
    CaptionsSubmitted,
    PcmCaptured,
    VideoAssigned,
    CaptionsAssigned,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputFact {
    /// Monotonic per-key submission receipt, including repeated or missing PTS.
    pub submission: Option<u64>,
    pub at_ns: u64,
    pub pts_ns: Option<u64>,
    pub stream_ns: Option<u64>,
    pub sequence: Option<u32>,
    pub revision: Option<u64>,
    pub viewport_revision: Option<u64>,
    pub count: Option<u64>,
    pub preroll: Option<bool>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applicability {
    Expected,
    NotApplicable,
    Unavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Modalities {
    pub video: Applicability,
    pub pcm: Applicability,
    pub captions: Applicability,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyFacts {
    pub key: DeliveryKey,
    pub outputs: [Option<OutputFact>; 6],
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyWindow {
    pub rows: [Option<KeyFacts>; 2],
    pub lost: u64,
}
impl KeyWindow {
    pub fn advance(&mut self, key: DeliveryKey) {
        if self.rows[0].is_some_and(|entry| entry.key == key) {
            return;
        }
        if self.rows[1].is_some() {
            self.lost = self.lost.saturating_add(1);
        }
        self.rows[1] = self.rows[0].take();
        self.rows[0] = Some(KeyFacts {
            key,
            outputs: [None; 6],
        });
    }
    pub fn first(
        &mut self,
        key: DeliveryKey,
        stage: OutputStage,
        make: impl FnOnce() -> OutputFact,
    ) {
        if let Some(row) = self.rows[0].as_mut().filter(|row| row.key == key) {
            row.outputs[stage as usize].get_or_insert_with(make);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restoration {
    Defaults,
    Restored,
    FallbackOrPartial,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub operation: Operation,
    pub serial: u64,
    pub revision: u64,
    pub accepted_ns: u64,
    pub target_ns: Option<u64>,
    pub key: Option<DeliveryKey>,
    pub outcome: Outcome,
    pub finished_ns: Option<u64>,
    pub fence: Option<Fence>,
    pub modalities: Option<Modalities>,
    pub owner: [Option<u64>; 7],
    pub restoration: Option<Restoration>,
    pub open_position_ns: Option<u64>,
    pub outputs: [Option<OutputFact>; 6],
    pub busy_count: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub rows: [Option<Row>; 2],
    pub overwritten: u64,
    pub last_lost_serial: Option<u64>,
    pub ui_rejected: u64,
    pub exhausted: bool,
    pub evidence_evictions: u64,
    pub texture: bool,
}
mod record;
pub use record::read_record;

#[derive(Default)]
struct Ledger {
    report: Report,
    routes: crate::route_context::Book,
    next_serial: u64,
    exported: [Option<(u64, u64)>; 2],
}
#[derive(Clone)]
pub struct RequestTiming {
    origin: Instant,
    ledger: Arc<Mutex<Ledger>>,
}
impl Default for RequestTiming {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            ledger: Arc::new(Mutex::new(Ledger {
                next_serial: 1,
                ..Default::default()
            })),
        }
    }
}
impl Row {
    fn changed(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }
    fn still_observing(&self) -> bool {
        self.fence.is_none() && matches!(self.outcome, Outcome::Pending | Outcome::Applied)
    }
}
impl RequestTiming {
    pub fn now(&self) -> u64 {
        self.origin
            .elapsed()
            .as_nanos()
            .try_into()
            .unwrap_or(u64::MAX)
    }
    pub fn clock_origin(&self) -> Instant {
        self.origin
    }
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn change(&self, op: Operation, f: impl FnOnce(&mut Row)) {
        if let Some(row) = self
            .ledger()
            .report
            .rows
            .iter_mut()
            .flatten()
            .find(|row| row.operation == op && row.fence.is_none())
        {
            f(row);
        }
    }
    pub fn accept(&self, operation: Operation, target_ns: Option<u64>) {
        let mut l = self.ledger();
        if l.report.exhausted
            || l.report
                .rows
                .iter()
                .flatten()
                .any(|r| r.operation == operation)
        {
            return;
        }
        let serial = l.next_serial;
        let Some(next) = serial.checked_add(1) else {
            l.report.exhausted = true;
            return;
        };
        l.next_serial = next;
        if operation.seek.is_none() {
            l.routes.open(operation.session);
        }
        if let Some(old) = l.report.rows[1]
            && (old.outcome == Outcome::Pending
                || l.exported[1] != Some((old.serial, old.revision)))
        {
            l.report.overwritten = l.report.overwritten.saturating_add(1);
            l.report.last_lost_serial = Some(old.serial);
        }
        l.exported[1] = l.exported[0].take();
        l.report.rows[1] = l.report.rows[0].take();
        l.report.rows[0] = Some(Row {
            operation,
            serial,
            revision: 1,
            accepted_ns: self.now(),
            target_ns,
            key: None,
            outcome: Outcome::Pending,
            finished_ns: None,
            fence: None,
            modalities: None,
            owner: [None; 7],
            outputs: [None; 6],
            busy_count: 0,
            restoration: None,
            open_position_ns: None,
        });
    }
    pub fn mark(&self, op: Operation, stage: OwnerStage) {
        self.change(op, |r| {
            if r.still_observing() && r.owner[stage as usize].is_none() {
                r.owner[stage as usize] = Some(self.now());
                r.changed();
            }
        });
    }
    pub fn bind(&self, op: Operation, key: DeliveryKey, modalities: Modalities) {
        if key.session != op.session {
            return;
        }
        self.change(op, |r| {
            if r.outcome == Outcome::Pending && r.key.is_none() {
                r.key = Some(key);
                r.modalities = Some(modalities);
                r.changed();
            }
        });
    }
    pub fn restored(&self, session: SessionId, restore: Restoration, position: Option<u64>) {
        self.change(Operation::open(session), |r| {
            if r.outcome == Outcome::Pending && r.restoration.is_none() {
                r.restoration = Some(restore);
                r.open_position_ns = position;
                r.changed();
            }
        });
    }
    pub fn finish(&self, op: Operation, outcome: Outcome) {
        self.change(op, |r| {
            if r.outcome == Outcome::Pending && outcome != Outcome::Pending {
                r.outcome = outcome;
                r.finished_ns = Some(self.now());
                r.changed();
            }
        });
    }
    pub fn busy(&self, op: Operation) {
        self.change(op, |r| {
            if r.outcome == Outcome::Pending {
                r.busy_count = r.busy_count.saturating_add(1);
                r.changed();
            }
        });
    }
    pub fn reject_ui(&self) {
        let mut l = self.ledger();
        l.report.ui_rejected = l.report.ui_rejected.saturating_add(1);
    }
    pub fn texture(&self) {
        self.ledger().report.texture = true;
    }
    pub fn fence(&self, session: SessionId, fence: Fence) {
        use crate::route_context::State;
        let mut ledger = self.ledger();
        ledger.routes.fence(
            session,
            match fence {
                Fence::Closed => State::Closed,
                Fence::Replaced => State::Replaced,
            },
        );
        for r in ledger
            .report
            .rows
            .iter_mut()
            .flatten()
            .filter(|r| r.operation.session == session && r.fence.is_none())
        {
            r.fence = Some(fence);
            if r.outcome == Outcome::Pending {
                r.outcome = Outcome::Cancelled;
                r.finished_ns = Some(self.now());
            }
            r.changed();
        }
    }
    pub fn ingest(&self, facts: &KeyWindow) {
        let mut l = self.ledger();
        l.report.evidence_evictions = l.report.evidence_evictions.max(facts.lost);
        for row in l
            .report
            .rows
            .iter_mut()
            .flatten()
            .filter(|r| r.fence.is_none())
        {
            let Some(f) = facts.rows.iter().flatten().find(|f| Some(f.key) == row.key) else {
                continue;
            };
            let mut changed = false;
            // A failed seek can advance a key and preroll before returning the error.
            // Retain that observation, but never attribute later output to the failure.
            let cutoff = (row.outcome != Outcome::Applied && row.outcome != Outcome::Pending)
                .then_some(row.finished_ns)
                .flatten();
            for (slot, observed) in row.outputs.iter_mut().zip(f.outputs) {
                if slot.is_none()
                    && observed.is_some_and(|v| cutoff.is_none_or(|end| v.at_ns <= end))
                {
                    *slot = observed;
                    changed = true;
                }
            }
            if changed {
                row.changed();
            }
        }
    }
    pub fn observe_key(
        &self,
        key: DeliveryKey,
        stage: OutputStage,
        make: impl FnOnce() -> OutputFact,
    ) {
        let mut l = self.ledger();
        if let Some(row) = l
            .report
            .rows
            .iter_mut()
            .flatten()
            .find(|r| r.key == Some(key) && r.still_observing())
            && row.outputs[stage as usize].is_none()
        {
            row.outputs[stage as usize] = Some(make());
            row.changed();
        }
    }
    pub fn mark_key(&self, key: DeliveryKey, stage: OwnerStage) {
        let mut l = self.ledger();
        if let Some(row) = l
            .report
            .rows
            .iter_mut()
            .flatten()
            .find(|r| r.key == Some(key) && r.outcome == Outcome::Applied && r.fence.is_none())
            && row.owner[stage as usize].is_none()
        {
            row.owner[stage as usize] = Some(self.now());
            row.changed();
        }
    }
    pub fn route_snapshot(&self) -> crate::route_context::RouteView {
        self.ledger().routes.snapshot()
    }
    pub fn snapshot_with_route(&self) -> (Report, crate::route_context::RouteView) {
        let ledger = self.ledger();
        (ledger.report, ledger.routes.snapshot())
    }
    pub(crate) fn advance_route(&self, old: DeliveryKey, new: DeliveryKey) {
        self.ledger().routes.advance(old, new);
    }
    pub(crate) fn route_pending(&self, key: DeliveryKey) -> bool {
        self.ledger().routes.pending(key)
    }
    pub(crate) fn publish_route(&self, route: crate::route_context::RouteContext) {
        self.ledger().routes.publish(route);
    }
    pub fn snapshot(&self) -> Report {
        self.ledger().report
    }
    pub fn exported(&self, report: &Report) {
        let mut l = self.ledger();
        for (i, slot) in l.report.rows.into_iter().enumerate() {
            if let Some(row) = slot
                && let Some(sent) = report
                    .rows
                    .iter()
                    .flatten()
                    .find(|r| r.serial == row.serial && r.revision == row.revision)
            {
                l.exported[i] = Some((sent.serial, sent.revision));
            }
        }
    }
}
