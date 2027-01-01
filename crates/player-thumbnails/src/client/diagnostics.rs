use crate::{
    COST_PHASE_COUNT, CostSnapshot, Metrics, MetricsSnapshot, PhaseTiming, Quality, StageSnapshot,
};
use player_core::jobs::{FailureClass, Priority};
use std::{sync::Arc, time::Instant};
pub const WORK_HISTORY_LIMIT: usize = 16;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkKind {
    Poster,
    Hover,
    Page {
        page: u8,
        quality: Quality,
        cache_only: bool,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkTerminal {
    Succeeded { reused: bool },
    Cancelled,
    Superseded,
    Failed(FailureClass),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadDisposition {
    NotRead,
    Decoded,
    Failed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Acceptance {
    Pending,
    None,
    RejectedStale,
    RejectedSource,
    Posters { occurrences: u8 },
    Hover,
    PageResident,
}
#[derive(Clone, Debug)]
pub struct WorkDiagnostic {
    pub serial: u64,
    pub kind: WorkKind,
    pub priority: Priority,
    pub targets_admitted: u8,
    pub elapsed_ns: u64,
    pub terminal_elapsed_ns: Option<u64>,
    pub terminal: Option<WorkTerminal>,
    pub read: ReadDisposition,
    pub acceptance: Acceptance,
    pub source_metrics: MetricsSnapshot,
    pub native_stage: StageSnapshot,
    pub cost: CostSnapshot,
}
#[derive(Clone, Debug, Default)]
pub struct DiagnosticTotals {
    pub finalized_jobs: u64,
    pub succeeded_jobs: u64,
    pub reused_jobs: u64,
    pub cancelled_jobs: u64,
    pub superseded_jobs: u64,
    pub failed_jobs: u64,
    pub seeks_started: u64,
    pub frames_copied: u64,
    pub atlas_cells_copied: u64,
    pub phases: [PhaseTiming; COST_PHASE_COUNT],
}
#[derive(Clone, Copy, Debug, Default)]
pub struct FirstUsable {
    pub list_generation: u64,
    pub cache_fence: u64,
    pub first_image_ns: Option<u64>,
    pub first_poster_ns: Option<u64>,
    pub first_page_resident_ns: Option<u64>,
    pub hover_generation: u64,
    pub first_hover_ns: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct DiagnosticsSnapshot {
    pub active: Option<WorkDiagnostic>,
    pub completed: Vec<WorkDiagnostic>,
    pub records_evicted: u64,
    pub totals: DiagnosticTotals,
    pub first_usable: FirstUsable,
    pub direct_cost: CostSnapshot,
}
#[derive(Clone)]
pub(super) struct Active {
    pub record: WorkDiagnostic,
    pub metrics: Arc<Metrics>,
    pub started: Instant,
}
impl Active {
    pub fn snapshot(&self) -> WorkDiagnostic {
        let mut r = self.record.clone();
        r.elapsed_ns = ns(self.started);
        r.source_metrics = self.metrics.snapshot();
        r.native_stage = self.metrics.stage_snapshot();
        r.cost = self.metrics.cost_snapshot();
        r
    }
}
pub(super) fn ns(t: Instant) -> u64 {
    t.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

pub(super) struct Diagnostics {
    pub active: Option<Active>,
    pub completed: Vec<WorkDiagnostic>,
    pub records_evicted: u64,
    pub totals: DiagnosticTotals,
    pub first: FirstUsable,
    pub origin: Instant,
    pub hover_origin: Option<Instant>,
    pub direct: Arc<Metrics>,
}
impl Diagnostics {
    pub fn new() -> Self {
        Self {
            active: None,
            completed: Vec::new(),
            records_evicted: 0,
            totals: DiagnosticTotals::default(),
            first: FirstUsable {
                list_generation: 1,
                cache_fence: 1,
                hover_generation: 1,
                ..Default::default()
            },
            origin: Instant::now(),
            hover_origin: None,
            direct: Arc::new(Metrics::default()),
        }
    }
    pub fn reset_list(&mut self, list: u64, cache: u64, hover: u64) {
        self.origin = Instant::now();
        self.hover_origin = None;
        self.first = FirstUsable {
            list_generation: list,
            cache_fence: cache,
            hover_generation: hover,
            ..Default::default()
        };
    }
    pub fn reset_hover(&mut self, hover: u64, enabled: bool) {
        self.first.hover_generation = hover;
        self.first.first_hover_ns = None;
        self.hover_origin = enabled.then(Instant::now);
    }
    pub fn accepted_posters(&mut self, occurrences: u8) {
        if let Some(d) = self.active.as_mut()
            && d.record.kind == WorkKind::Poster
            && matches!(d.record.terminal, Some(WorkTerminal::Succeeded { .. }))
        {
            d.record.acceptance = Acceptance::Posters { occurrences };
        }
        let elapsed = ns(self.origin);
        self.first.first_image_ns.get_or_insert(elapsed);
        self.first.first_poster_ns.get_or_insert(elapsed);
    }
    pub fn accepted_hover(&mut self) {
        if let Some(d) = self.active.as_mut()
            && d.record.kind == WorkKind::Hover
            && matches!(d.record.terminal, Some(WorkTerminal::Succeeded { .. }))
        {
            d.record.acceptance = Acceptance::Hover;
        }
        let elapsed = ns(self.origin);
        self.first.first_image_ns.get_or_insert(elapsed);
        if let Some(origin) = self.hover_origin {
            self.first.first_hover_ns.get_or_insert(ns(origin));
        }
    }
    pub fn finish(&mut self, r: WorkDiagnostic) {
        let t = &mut self.totals;
        t.finalized_jobs = t.finalized_jobs.saturating_add(1);
        match r.terminal {
            Some(WorkTerminal::Succeeded { reused }) => {
                t.succeeded_jobs = t.succeeded_jobs.saturating_add(1);
                if reused {
                    t.reused_jobs = t.reused_jobs.saturating_add(1)
                }
            }
            Some(WorkTerminal::Cancelled) => t.cancelled_jobs = t.cancelled_jobs.saturating_add(1),
            Some(WorkTerminal::Superseded) => {
                t.superseded_jobs = t.superseded_jobs.saturating_add(1)
            }
            Some(WorkTerminal::Failed(_)) => t.failed_jobs = t.failed_jobs.saturating_add(1),
            None => {}
        };
        t.seeks_started = t
            .seeks_started
            .saturating_add(r.source_metrics.seeks_started);
        t.frames_copied = t
            .frames_copied
            .saturating_add(r.source_metrics.frames_copied);
        t.atlas_cells_copied = t
            .atlas_cells_copied
            .saturating_add(r.cost.atlas_cells_copied);
        for (a, b) in t.phases.iter_mut().zip(r.cost.phases) {
            a.started = a.started.saturating_add(b.started);
            a.succeeded = a.succeeded.saturating_add(b.succeeded);
            a.failed = a.failed.saturating_add(b.failed);
            a.abandoned = a.abandoned.saturating_add(b.abandoned);
            a.total_ns = a.total_ns.saturating_add(b.total_ns);
            a.max_ns = a.max_ns.max(b.max_ns);
        }
        if self.completed.len() == WORK_HISTORY_LIMIT {
            self.completed.remove(0);
            self.records_evicted = self.records_evicted.saturating_add(1)
        }
        self.completed.push(r);
    }
}
