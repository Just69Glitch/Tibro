//! Bounded diagnostic consumers. Public commands perform no file or native operations.
//! Retained snapshots and UI pixel copies belong to callers and are outside internal bounds.
mod assets;
mod authenticated_start;
mod cache_history;

pub use assets::{
    AssetAccessError, AssetClient, AssetCompletion, AssetProgress, AssetReceipt, AssetReport,
    AssetTicket,
};
mod budget;
mod cache_cleanup_observation;
pub use cache_cleanup_observation::ClientCacheCleanupObservation;

mod cache_control_diagnostics;
mod cache_paths;
mod current_media_usage;
pub use cache_paths::{CachePathsUnavailable, PublishedCachePaths};
pub use current_media_usage::{
    CurrentMediaUsage, IndexedMediaUsage, MediaUsageTotals, MediaUsageUnavailable,
};
mod capacity_control;
pub use cache_control_diagnostics::{
    CacheControlDiagnostics, CacheFailureCause, CleanupObservation, ClearOutcome,
    ClearOutcomeResult, ClearReportObservation, IoFailureCause,
};

mod derived_clear;
mod diagnostics;
mod expiry_control;

mod media_clear_control;
mod model;
pub use media_clear_control::MediaClearSubmitError;

mod owner;
mod prune_control;

mod service_diagnostics;
pub use service_diagnostics::{
    BackgroundDiagnostics, CacheObservation, CloseObservation, FailureAvailability, JobStateCounts,
    PriorityCounts, QueueObservation, RemovalByteTotals, RemovalCounts,
};

use crate::{Quality, RgbImage};
use budget::Budget;
pub use budget::SpeculativePageBudget;
use diagnostics::Diagnostics;
pub use diagnostics::{
    Acceptance, DiagnosticTotals, DiagnosticsSnapshot, FirstUsable, ReadDisposition,
    WORK_HISTORY_LIMIT, WorkDiagnostic, WorkKind, WorkTerminal,
};
use model::Fences;
use player_cache::{CacheKey, CacheOptions, Category, OperationKey};
use player_core::jobs::{JobId, Limits};
use player_jobs::Background;
use player_state::SourceIdentity;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub source: SourceIdentity,
    pub duration_ns: u64,
    pub video_ordinal: u32,
    pub label: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientState {
    Starting,
    Ready,
    Clearing,
    Closing,
    Exited,
    Failed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    Pending,
    Ready,
    Unavailable,
}
#[derive(Clone, Debug)]
pub struct Poster {
    pub id: u64,
    pub label: String,
    pub state: SlotState,
    pub image: Option<Arc<RgbImage>>,
}
#[derive(Clone, Debug)]
pub struct Hover {
    pub requested_ns: Option<u64>,
    pub representative_ns: Option<u64>,
    pub quality: Option<Quality>,
    pub state: SlotState,
    pub image: Option<Arc<RgbImage>>,
}
impl Hover {
    fn empty(target: Option<u64>) -> Self {
        Self {
            requested_ns: target,
            representative_ns: None,
            quality: None,
            state: SlotState::Pending,
            image: None,
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub jobs_submitted: u64,
    pub cache_hits: u64,
    pub coalesced_posters: u64,
    pub cancel_requests: u64,
    pub stale_results: u64,
    pub quick_pages: u64,
    pub full_pages: u64,
    pub graph_creations: u64,
    pub peak_graphs: u64,
    pub peak_work_records: u64,
    pub peak_decoded_pages: u64,
    pub retained_rgb_bytes: u64,
    pub live_graphs: u64,
    pub released_graphs: u64,
    pub background_jobs_submitted: u64,
    pub accepted_cancellations: u64,
    pub poster_jobs_submitted: u64,
}
impl Stats {
    fn observe_graphs(&mut self, prior: crate::MetricsSnapshot, current: crate::MetricsSnapshot) {
        self.graph_creations = self.graph_creations.saturating_add(
            current
                .graph_creations
                .saturating_sub(prior.graph_creations),
        );
        self.released_graphs = self.released_graphs.saturating_add(
            current
                .released_graphs
                .saturating_sub(prior.released_graphs),
        );
        self.live_graphs = current.live_graphs;
        self.peak_graphs = self
            .peak_graphs
            .max(current.peak_graphs)
            .max(current.live_graphs);
    }
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub revision: u64,
    pub page_budget: SpeculativePageBudget,
    pub list_generation: u64,
    pub cache_fence: u64,
    pub hover_generation: u64,
    pub state: ClientState,
    pub active_id: Option<u64>,
    pub posters: Vec<Poster>,
    pub hover: Hover,
    pub stats: Stats,
    pub failure: Option<String>,
}
#[derive(Debug)]
pub enum ClientError {
    Invalid(&'static str),
    Closed,
    IdExhausted,
    Start(String),
}
impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "thumbnail client: {self:?}")
    }
}
impl std::error::Error for ClientError {}

#[derive(Clone, Copy)]
struct Control {
    id: JobId,
    background_page: bool,
    cancel_requested: bool,
}

struct Gate {
    entries: Arc<Vec<Entry>>,
    view: Snapshot,
    fences: Fences,
    budget: Budget,
    diagnostics: Diagnostics,
    close_requested: bool,
    clear_pending: bool,
    capacity_paused: bool,
    migration: Option<(player_jobs::MigrationCopyId, u64)>,
    migration_retirement: Option<player_jobs::MigrationRetirementId>,
    preview_enabled: bool,
    preview_ids: Option<Arc<Vec<u64>>>,
    timeline_enabled: bool,
    capacity: Option<capacity_control::Slot>,
    expiry: Option<expiry_control::Slot>,
    media_clear: media_clear_control::Control,
    latest_clear: Option<ClearOutcome>,
    prune: prune_control::Control,
    control: Option<Control>,
    resources_done: bool,
    assets: Vec<Arc<assets::Slot>>,
    asset_admission_unseen: bool,
}
impl Gate {
    fn reset_first_usable(&mut self) {
        self.diagnostics
            .reset_list(self.fences.list, self.fences.cache, self.fences.hover);
    }

    fn bump(&mut self, list: bool, cache: bool, hover: bool) -> Result<(), ClientError> {
        if self.fences.change(list, cache, hover).is_err() {
            self.fail("thumbnail client counters exhausted");
            return Err(ClientError::IdExhausted);
        }
        self.view.revision = self.fences.revision;
        self.view.list_generation = self.fences.list;
        self.view.cache_fence = self.fences.cache;
        self.view.hover_generation = self.fences.hover;
        Ok(())
    }
    fn open(&self) -> Result<(), ClientError> {
        if self.close_requested {
            Err(ClientError::Closed)
        } else {
            Ok(())
        }
    }
    fn fail(&mut self, reason: &str) {
        self.view
            .failure
            .get_or_insert_with(|| reason.chars().take(192).collect());
        self.view.state = ClientState::Failed;
        self.close_requested = true;
    }
    fn cancel(&mut self, pages_only: bool) -> Option<JobId> {
        let work = self.control.as_mut()?;
        if work.cancel_requested || (pages_only && !work.background_page) {
            return None;
        }
        work.cancel_requested = true;
        self.view.stats.cancel_requests = self.view.stats.cancel_requests.saturating_add(1);
        Some(work.id)
    }
}
// A ticket can be dropped by a factory while the client gate is held.
// Keep notifications on a separate lock. Acquire wake last, after any
// client gate or slot lock. No slot access, producer code or I/O while holding wake.
#[derive(Default)]
struct OwnerWake {
    abandoned: Mutex<bool>,
    ready: Condvar,
}
impl OwnerWake {
    fn pending(&self) -> MutexGuard<'_, bool> {
        self.abandoned.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn ticket_released(&self) {
        *self.pending() = true;
        self.ready.notify_one();
    }
    fn notify_one(&self) {
        let _guard = self.pending();
        self.ready.notify_one();
    }
    fn notify_all(&self) {
        let _guard = self.pending();
        self.ready.notify_all();
    }
}
struct Shared {
    gate: Mutex<Gate>,
    wake: OwnerWake,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct StartupVerification {
    expected: Option<player_cache::RootAttestation>,
    verification: Option<player_jobs::VerifiedMigrationCopy>,
}

/// One owner thread plus the existing Background worker. Drop only signals Close.
pub struct Client {
    shared: Arc<Shared>,
    background: Arc<Background>,
    owner: std::thread::JoinHandle<()>,
}
impl Client {
    pub fn start_with_admission_limits(
        options: CacheOptions,
        entries: Vec<Entry>,
        budget: SpeculativePageBudget,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_limits(options, entries, budget, true)
    }

    /// Pause new poster, hover and page admissions without cancelling accepted work.
    pub fn set_capacity_admission_paused(&self, paused: bool) -> Result<(), ClientError> {
        let mut gate = self.shared.lock();
        gate.open()?;
        if gate.capacity_paused != paused {
            gate.capacity_paused = paused;
            drop(gate);
            self.shared.wake.notify_one();
        }
        Ok(())
    }

    /// Approximate observation of this Client's latest collected cache-clear result.
    pub fn cache_control_diagnostics(&self) -> CacheControlDiagnostics {
        cache_control_diagnostics::observe(self)
    }
    /// Approximate pathless observation of separately sampled existing owners.
    /// Its files are still being opened; requests are refused and limits unknown.
    pub fn is_starting(&self) -> bool {
        self.shared.lock().view.state == ClientState::Starting
    }
    pub fn background_diagnostics(&self) -> BackgroundDiagnostics {
        service_diagnostics::observe(self)
    }
    pub fn start(options: CacheOptions, entries: Vec<Entry>) -> Result<Self, ClientError> {
        Self::start_with_page_budget(options, entries, SpeculativePageBudget::Unlimited)
    }
    pub fn start_with_page_budget(
        options: CacheOptions,
        entries: Vec<Entry>,
        budget: SpeculativePageBudget,
    ) -> Result<Self, ClientError> {
        Self::start_owner(options, entries, budget)
    }
    fn start_owner(
        options: CacheOptions,
        entries: Vec<Entry>,
        budget: SpeculativePageBudget,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_limits(options, entries, budget, false)
    }
    fn start_owner_with_limits(
        options: CacheOptions,
        entries: Vec<Entry>,
        budget: SpeculativePageBudget,
        admission_limits: bool,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_opening(options, entries, budget, admission_limits, None)
    }

    fn start_owner_with_opening(
        options: CacheOptions,
        entries: Vec<Entry>,
        budget: SpeculativePageBudget,
        admission_limits: bool,
        expected: Option<player_cache::RootAttestation>,
    ) -> Result<Self, ClientError> {
        Self::start_owner_with_verification(
            options,
            entries,
            budget,
            admission_limits,
            StartupVerification {
                expected,
                verification: None,
            },
        )
    }
    fn start_owner_with_verification(
        options: CacheOptions,
        entries: Vec<Entry>,
        budget: SpeculativePageBudget,
        admission_limits: bool,
        startup: StartupVerification,
    ) -> Result<Self, ClientError> {
        let StartupVerification {
            expected,
            verification,
        } = startup;
        validate(&entries)?;
        let posters = pending_posters(&entries);
        let active_id = entries.first().map(|entry| entry.id);
        let shared = Arc::new(Shared {
            gate: Mutex::new(Gate {
                entries: Arc::new(entries),
                view: Snapshot {
                    revision: 1,
                    page_budget: budget,
                    list_generation: 1,
                    cache_fence: 1,
                    hover_generation: 1,
                    state: ClientState::Starting,
                    active_id,
                    posters,
                    hover: Hover::empty(None),
                    stats: Stats::default(),
                    failure: None,
                },
                fences: Fences::new(),
                budget: Budget::new(budget),
                diagnostics: Diagnostics::new(),
                close_requested: false,
                clear_pending: false,
                capacity_paused: false,
                migration: None,
                migration_retirement: None,
                preview_enabled: true,
                preview_ids: None,
                timeline_enabled: true,
                capacity: None,
                expiry: None,
                media_clear: media_clear_control::Control::default(),
                latest_clear: None,
                prune: prune_control::Control::default(),
                control: None,
                resources_done: false,
                assets: Vec::new(),
                asset_admission_unseen: false,
            }),
            wake: OwnerWake::default(),
        });
        let start = if admission_limits {
            Background::start_with_admission_limits
        } else {
            Background::start
        };
        let started = if let Some(proof) = verification {
            Background::start_verified_migration(options, Limits::default(), proof)
        } else if let Some(expected) = expected {
            Background::start_authenticated(options, Limits::default(), expected)
        } else {
            let started = start(options, Limits::default());
            started
        };
        let background = Arc::new(
            started.map_err(|_| ClientError::Start("background thread unavailable".into()))?,
        );
        let state = shared.clone();
        let service = background.clone();
        let owner = match std::thread::Builder::new()
            .name("tibro-thumbnail-client".into())
            .spawn(move || owner::entry(state, service))
        {
            Ok(owner) => owner,
            Err(_) => {
                background.close();
                return Err(ClientError::Start("consumer thread unavailable".into()));
            }
        };
        Ok(Self {
            shared,
            background,
            owner,
        })
    }

    pub fn set_page_budget(&self, budget: SpeculativePageBudget) -> Result<(), ClientError> {
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            if budget == SpeculativePageBudget::Admissions(0)
                && gate.budget.pause_revision == u64::MAX
            {
                gate.fail("thumbnail budget counters exhausted");
                Err(ClientError::IdExhausted)
            } else {
                gate.bump(false, false, false).map(|()| {
                    gate.budget.set(budget).expect("pause revision checked");
                    gate.view.page_budget = budget;
                    if budget == SpeculativePageBudget::Admissions(0) {
                        gate.cancel(true)
                    } else {
                        None
                    }
                })
            }
        };
        self.finish_command(result)
    }
    pub fn replace(&self, entries: Vec<Entry>) -> Result<(), ClientError> {
        validate(&entries)?;
        let posters = pending_posters(&entries);
        let entries = Arc::new(entries);
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            match gate.bump(true, false, true) {
                Ok(()) => {
                    let active = gate
                        .view
                        .active_id
                        .filter(|id| entries.iter().any(|e| e.id == *id))
                        .or_else(|| entries.first().map(|e| e.id));
                    gate.reset_first_usable();
                    gate.view.active_id = active;
                    let old_entries = std::mem::replace(&mut gate.entries, entries);
                    let old_posters = std::mem::replace(&mut gate.view.posters, posters);
                    let old_hover = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
                    expiry_control::cancel_current(&mut gate, &self.background);
                    Ok((old_entries, old_posters, old_hover, gate.cancel(false)))
                }
                Err(error) => Err(error),
            }
        };
        self.finish_command(result.map(|(entries, posters, hover, cancel)| {
            drop((entries, posters, hover));
            cancel
        }))
    }
    pub fn activate(&self, id: u64) -> Result<(), ClientError> {
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            if !gate.entries.iter().any(|entry| entry.id == id) {
                return Err(ClientError::Invalid("unknown occurrence"));
            }
            if gate.view.active_id == Some(id) {
                return Ok(());
            }
            gate.bump(false, false, true).map(|()| {
                let hover = gate.fences.hover;
                gate.diagnostics.reset_hover(hover, false);
                gate.view.active_id = Some(id);
                let old = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
                expiry_control::cancel_current(&mut gate, &self.background);
                (old, gate.cancel(true))
            })
        };
        self.finish_command(result.map(|(old, cancel)| {
            drop(old);
            cancel
        }))
    }
    pub fn hover(&self, target_ns: Option<u64>) -> Result<(), ClientError> {
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            if target_ns.is_some() && !gate.timeline_enabled {
                return Err(ClientError::Invalid(
                    "timeline thumbnail generation is disabled",
                ));
            }
            if target_ns.is_some() && gate.view.active_id.is_none() {
                return Err(ClientError::Invalid("hover has no active occurrence"));
            }
            gate.bump(false, false, true).map(|()| {
                let hover = gate.fences.hover;
                gate.diagnostics.reset_hover(hover, target_ns.is_some());
                let old = std::mem::replace(&mut gate.view.hover, Hover::empty(target_ns));
                if target_ns.is_some() {
                    expiry_control::cancel_current(&mut gate, &self.background);
                }
                (
                    old,
                    if target_ns.is_some() {
                        gate.cancel(true)
                    } else {
                        None
                    },
                )
            })
        };
        self.finish_command(result.map(|(old, cancel)| {
            drop(old);
            cancel
        }))
    }
    pub fn clear(&self) -> Result<(), ClientError> {
        // Allocate the bounded replacement outside the public gate.
        let entries = self.shared.lock().entries.clone();
        let posters = pending_posters(&entries);
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            if gate.migration.is_some() || gate.migration_retirement.is_some() {
                // This is an admission refusal, not a failed accepted clear.
                // Return before finish_command can close a healthy owner.
                return Err(ClientError::Invalid(
                    "cache migration or retirement is active",
                ));
            }
            match media_clear_control::reserve_category(&mut gate) {
                Ok(false) => return Ok(()),
                Err(error) => Err(error),
                Ok(true) => {
                    gate.reset_first_usable();
                    gate.clear_pending = true;
                    gate.view.state = ClientState::Clearing;
                    // A concurrent replace can only change these <=16 metadata rows.
                    let replacement = if Arc::ptr_eq(&entries, &gate.entries) {
                        posters
                    } else {
                        pending_posters(&gate.entries)
                    };
                    let old_posters = std::mem::replace(&mut gate.view.posters, replacement);
                    let old_hover = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
                    expiry_control::cancel_current(&mut gate, &self.background);
                    Ok((old_posters, old_hover, gate.cancel(false)))
                }
            }
        };
        let result = self.finish_command(result.map(|(posters, hover, cancel)| {
            drop((posters, hover));
            cancel
        }));
        if result.is_ok() {
            prune_control::cancel_boundary(&self.shared, &self.background);
        }
        result
    }
    fn finish_command(
        &self,
        result: Result<Option<JobId>, ClientError>,
    ) -> Result<(), ClientError> {
        match result {
            Ok(cancel) => {
                if let Some(id) = cancel {
                    record_cancel(&self.shared, &self.background, id);
                }
                self.shared.wake.notify_one();
                Ok(())
            }
            Err(error) => {
                self.background.close();
                self.shared.wake.notify_one();
                Err(error)
            }
        }
    }
    /// Foreground jobs on this Client's existing Background owner; no I/O or snapshot.
    pub fn foreground_jobs_pending(&self) -> bool {
        self.background.foreground_jobs_pending()
    }

    /// Approximate observation: active metrics are sampled after the command gate is released.
    pub fn diagnostics(&self) -> DiagnosticsSnapshot {
        let (active, completed, records_evicted, totals, first_usable, direct) = {
            let gate = self.shared.lock();
            let d = &gate.diagnostics;
            (
                d.active.clone(),
                d.completed.clone(),
                d.records_evicted,
                d.totals.clone(),
                d.first,
                d.direct.clone(),
            )
        };
        DiagnosticsSnapshot {
            active: active.map(|a| a.snapshot()),
            completed,
            records_evicted,
            totals,
            first_usable,
            direct_cost: direct.cost_snapshot(),
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        let gate = self.shared.lock();
        let mut view = gate.view.clone();
        // The native graph can start and finish between owner polls. Project
        // only its unaccounted delta into this copy, never into the owner.
        if let Some(active) = &gate.diagnostics.active {
            view.stats
                .observe_graphs(active.record.source_metrics, active.metrics.snapshot());
        }
        if gate.resources_done && self.owner.is_finished() {
            view.state = ClientState::Exited;
        }
        view
    }
    pub fn is_current(&self, snapshot: &Snapshot) -> bool {
        let current = self.snapshot();
        (
            snapshot.list_generation,
            snapshot.cache_fence,
            snapshot.hover_generation,
            snapshot.active_id,
            snapshot.state,
        ) == (
            current.list_generation,
            current.cache_fence,
            current.hover_generation,
            current.active_id,
            current.state,
        )
    }
    pub fn close(&self) {
        let old = {
            let mut gate = self.shared.lock();
            gate.close_requested = true;
            expiry_control::cancel_current(&mut gate, &self.background);
            if gate.view.failure.is_none() {
                gate.view.state = ClientState::Closing;
            }
            let _ = gate.bump(false, false, true);
            let hover = gate.fences.hover;
            gate.diagnostics.reset_hover(hover, false);
            (
                std::mem::take(&mut gate.view.posters),
                std::mem::replace(&mut gate.view.hover, Hover::empty(None)),
            )
        };
        drop(old);
        // The owner may currently be blocked reading a JPEG. Close does not depend on it.
        prune_control::cancel_boundary(&self.shared, &self.background);
        media_clear_control::cancel_on_close(&self.shared, &self.background);
        self.background.close();
        self.shared.wake.notify_one();
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}
fn record_cancel(shared: &Shared, background: &Background, id: JobId) {
    if background.cancel(id) == player_core::jobs::CancelDisposition::Accepted {
        let mut gate = shared.lock();
        gate.view.stats.accepted_cancellations =
            gate.view.stats.accepted_cancellations.saturating_add(1);
    }
}
fn same_binding(a: &Entry, b: &Entry) -> bool {
    a.source == b.source && a.duration_ns == b.duration_ns && a.video_ordinal == b.video_ordinal
}
fn pending_posters(entries: &[Entry]) -> Vec<Poster> {
    entries
        .iter()
        .map(|e| Poster {
            id: e.id,
            label: e.label.clone(),
            state: SlotState::Pending,
            image: None,
        })
        .collect()
}
fn validate(entries: &[Entry]) -> Result<(), ClientError> {
    if entries.len() > 16 {
        return Err(ClientError::Invalid("more than sixteen occurrences"));
    }
    let operation = OperationKey::new("consumer_validation", 1, &[])
        .map_err(|_| ClientError::Invalid("operation"))?;
    let mut bindings: Vec<&Entry> = Vec::with_capacity(8);
    for (index, entry) in entries.iter().enumerate() {
        if entry.id == 0 || entries[..index].iter().any(|e| e.id == entry.id) {
            return Err(ClientError::Invalid("invalid or duplicate occurrence"));
        }
        if entry.label.len() > 128
            || entry.duration_ns == 0
            || entry.duration_ns > i64::MAX as u64
            || entry.video_ordinal >= 128
        {
            return Err(ClientError::Invalid("metadata outside admitted bounds"));
        }
        CacheKey::new(entry.source.clone(), Category::Thumbnail, operation.clone())
            .map_err(|_| ClientError::Invalid("invalid source identity"))?;
        if !bindings.iter().any(|known| same_binding(known, entry)) {
            bindings.push(entry);
        }
        if bindings.len() > 8 {
            return Err(ClientError::Invalid("more than eight source bindings"));
        }
    }
    Ok(())
}

impl Client {
    /// Independent surface gates. A change cancels obsolete work and revokes
    /// existing image publications while keeping the same Cache/Background owner.
    pub fn set_generation_policy(&self, preview: bool, timeline: bool) -> Result<(), ClientError> {
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            if gate.preview_enabled == preview && gate.timeline_enabled == timeline {
                return Ok(());
            }
            gate.bump(true, false, true)?;
            gate.reset_first_usable();
            gate.preview_enabled = preview;
            gate.timeline_enabled = timeline;
            let mut posters = pending_posters(&gate.entries);
            for poster in &mut posters {
                if !preview
                    || !preview_requested(gate.preview_ids.as_deref().map(Vec::as_slice), poster.id)
                {
                    poster.state = SlotState::Unavailable;
                }
            }
            let old_posters = std::mem::replace(&mut gate.view.posters, posters);
            let old_hover = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
            let cancel = gate.cancel(false);
            Ok((old_posters, old_hover, cancel))
        };
        self.finish_command(result.map(|(posters, hover, cancel)| {
            drop((posters, hover));
            cancel
        }))
    }
}

impl Client {
    /// Only these bounded occurrence IDs demand preview production. IDs may be
    /// registered before replace; generation still requires an admitted binding.
    pub fn set_preview_demand(&self, mut ids: Vec<u64>) -> Result<(), ClientError> {
        if ids.len() > 16 || ids.contains(&0) {
            return Err(ClientError::Invalid("invalid preview demand"));
        }
        ids.sort_unstable();
        if ids.windows(2).any(|ids| ids[0] == ids[1]) {
            return Err(ClientError::Invalid("duplicate preview demand"));
        }
        let result = {
            let mut gate = self.shared.lock();
            gate.open()?;
            if gate.preview_ids.as_deref() == Some(&ids) {
                return Ok(());
            }
            gate.bump(true, false, true)?;
            gate.reset_first_usable();
            gate.preview_ids = Some(Arc::new(ids));
            let mut posters = pending_posters(&gate.entries);
            for poster in &mut posters {
                if !gate.preview_enabled
                    || !preview_requested(gate.preview_ids.as_deref().map(Vec::as_slice), poster.id)
                {
                    poster.state = SlotState::Unavailable;
                }
            }
            let old_posters = std::mem::replace(&mut gate.view.posters, posters);
            let old_hover = std::mem::replace(&mut gate.view.hover, Hover::empty(None));
            Ok((old_posters, old_hover, gate.cancel(false)))
        };
        self.finish_command(result.map(|(posters, hover, cancel)| {
            drop((posters, hover));
            cancel
        }))
    }
}

fn preview_requested(ids: Option<&[u64]>, id: u64) -> bool {
    ids.is_none_or(|ids| ids.contains(&id))
}
fn preview_binding_requested(entries: &[Entry], ids: Option<&[u64]>, entry: &Entry) -> bool {
    entries
        .iter()
        .any(|candidate| same_binding(candidate, entry) && preview_requested(ids, candidate.id))
}

mod migration;
