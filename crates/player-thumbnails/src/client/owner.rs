use super::diagnostics::{Active, ns};
use super::*;
use crate::cost::CostCounter;
use crate::jpeg::read_jpeg_measured;
use crate::{CostPhase, JpegSpec, Metrics, ThumbnailError, TimelinePlan, crop_cell, jpeg_request};
use player_cache::{CacheKey, ReadLease};
use player_core::jobs::{Correlation, FailureClass, Priority};
use player_jobs::{
    JobFailure, Producer, ProducerFactory, ServiceState, ServiceStatus, TerminalOutcome,
};
use std::time::Instant;
use std::{
    ops::ControlFlow,
    panic::{AssertUnwindSafe, catch_unwind},
    time::Duration,
};

struct Binding {
    entry: Entry,
    plan: TimelinePlan,
    unavailable: bool,
    poster_attempted: bool,
    poster: Option<Arc<RgbImage>>,
    known: [[bool; 3]; 2],
    attempted: [[bool; 3]; 2],
}
#[derive(Clone, Copy)]
enum Kind {
    Poster,
    Hover {
        index: u16,
    },
    Page {
        page: u8,
        quality: Quality,
        cache_only: bool,
    },
}
struct Work {
    id: JobId,
    entry: Entry,
    kind: Kind,
    spec: JpegSpec,
    key: CacheKey,
    correlation: Correlation,
    epoch: u64,
    list: u64,
    cache: u64,
    metrics: Arc<Metrics>,
}
struct Decoded {
    binding: usize,
    page: u8,
    quality: Quality,
    spec: JpegSpec,
    image: RgbImage,
}
struct Intent {
    entries: Arc<Vec<Entry>>,
    list: u64,
    cache: u64,
    hover: u64,
    active: Option<u64>,
    target: Option<u64>,
    closing: bool,
    clearing: bool,
    preview_enabled: bool,
    preview_ids: Option<Arc<Vec<u64>>>,
    timeline_enabled: bool,
}
impl Intent {
    fn read(shared: &Shared) -> Self {
        let gate = shared.lock();
        Self {
            entries: gate.entries.clone(),
            list: gate.fences.list,
            cache: gate.fences.cache,
            hover: gate.fences.hover,
            active: gate.view.active_id,
            target: gate.view.hover.requested_ns,
            closing: gate.close_requested,
            clearing: gate.clear_pending,
            preview_enabled: gate.preview_enabled,
            preview_ids: gate.preview_ids.clone(),
            timeline_enabled: gate.timeline_enabled,
        }
    }
    fn binding(&self, bindings: &[Binding]) -> Option<usize> {
        let entry = self
            .entries
            .iter()
            .find(|entry| Some(entry.id) == self.active)?;
        bindings
            .iter()
            .position(|binding| same_binding(&binding.entry, entry))
    }
}

pub(super) fn entry(shared: Arc<Shared>, background: Arc<Background>) {
    let result = catch_unwind(AssertUnwindSafe(|| run(&shared, &background)));
    if result.is_err() {
        shared
            .lock()
            .fail("thumbnail owner panicked; best-effort drain");
    }
    background.close();
    // An unwind must also consume any terminal lease before acknowledging resource completion.
    loop {
        assets::collect(&shared, &background);
        capacity_control::collect(&shared, &background);
        prune_control::owner_step(&shared, &background);
        expiry_control::owner_step(&shared, &background);
        media_clear_control::collect(&shared, &background);
        let id = shared.lock().control.map(|control| control.id);
        if let Some(id) = id
            && let Some(result) = background.take_terminal(id)
        {
            drop(result);
            shared.lock().control = None;
        }
        if background.status().state == ServiceState::Exited
            && shared.lock().control.is_none()
            && !assets::pending(&shared)
            && !capacity_control::pending(&shared)
            && !prune_control::owner_pending(&shared)
            && !expiry_control::owner_pending(&shared)
            && !media_clear_control::owner_pending(&shared)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // The worker has exited. Preserve even the last counters observed by
    // readers between owner polls if an unwind left the work unfinished.
    observe_metrics(&shared);
    let orphan = shared.lock().diagnostics.active.take();
    if let Some(diag) = orphan {
        let r = diag.snapshot();
        shared.lock().diagnostics.finish(r);
    }
    let old = {
        let mut gate = shared.lock();
        (
            std::mem::take(&mut gate.view.posters),
            std::mem::replace(&mut gate.view.hover, Hover::empty(None)),
        )
    };
    drop(old);
    let mut gate = shared.lock();
    gate.resources_done = true;
    gate.view.stats.retained_rgb_bytes = 0;
    gate.view.stats.live_graphs = 0;
    if gate.view.failure.is_none() {
        gate.view.state = ClientState::Closing;
    }
    let _ = gate.bump(false, false, false);
    // snapshot() additionally requires this actual owner JoinHandle to be finished.
}

/// One chosen work: the position of its binding, what to make, how urgent it is.
type Choice = (usize, Kind, Priority);

/// What the owner thread keeps from one turn of its loop to the next.
/// The first four fields drop in this order when the owner panics.
struct Owner {
    hover_image: Option<(usize, u16, Quality, Arc<RgbImage>)>,
    work: Option<Work>,
    pages: Vec<Decoded>,
    bindings: Vec<Binding>,
    list: u64,
    cache: u64,
    next_request: u64,
    round_robin: usize,
    higher_burst: u8,
    hover_done: u64,
}

fn run(shared: &Shared, background: &Background) {
    let mut owner = Owner::new();
    loop {
        let intent = Intent::read(shared);
        let status = background.status();
        if status.failure.is_some() {
            shared.lock().fail("background startup or cleanup failed");
            background.close();
        }
        if intent.list != owner.list || intent.cache != owner.cache {
            owner.rebuild_bindings(shared, &intent);
        }
        owner.collect_finished(shared, background);
        assets::collect(shared, background);
        capacity_control::collect(shared, background);
        prune_control::owner_step(shared, background);
        expiry_control::owner_step(shared, background);
        media_clear_control::collect(shared, background);

        let intent = Intent::read(shared);
        if intent.closing {
            background.close();
            if owner.drained(shared, status.state) {
                break;
            }
            wait(shared, None);
            continue;
        }
        if intent.clearing {
            owner.clear_turn(shared, background);
            continue;
        }
        if status.state == ServiceState::Starting {
            wait(shared, None);
            continue;
        }
        if status.state != ServiceState::Ready {
            shared.lock().fail("background exited unexpectedly");
            background.close();
            continue;
        }
        {
            let mut gate = shared.lock();
            if gate.view.state == ClientState::Starting {
                gate.view.state = ClientState::Ready;
                let _ = gate.bump(false, false, false);
            }
        }
        if owner.work.is_some() {
            wait(shared, None);
            continue;
        }
        // The refreshed intent can change while this turn collects completions.
        // Rebuild its bindings before recording attempts against that generation.
        if (owner.list, owner.cache) != (intent.list, intent.cache) {
            continue;
        }
        if let Some(choice) = owner.choose(shared, &intent)
            && owner
                .submit(shared, background, &intent, &status, choice)
                .is_break()
        {
            continue;
        }
        refresh_bytes(shared, &owner.pages, &owner.bindings, &owner.hover_image);
        wait(shared, owner.work.is_none().then_some(intent.hover));
    }
    let Owner {
        pages,
        bindings,
        hover_image,
        work,
        ..
    } = owner;
    drop((pages, bindings, hover_image, work));
}

impl Owner {
    fn new() -> Self {
        Self {
            hover_image: None,
            work: None,
            pages: Vec::with_capacity(2),
            bindings: Vec::new(),
            list: 0,
            cache: 0,
            next_request: 1,
            round_robin: 0,
            higher_burst: 0,
            hover_done: 0,
        }
    }

    /// Takes over a changed list or a changed cache.
    fn rebuild_bindings(&mut self, shared: &Shared, intent: &Intent) {
        // Drops of replaced entries/images happen on this owner, outside the public gate.
        let old_bindings = std::mem::take(&mut self.bindings);
        self.pages.clear();
        self.hover_image = None;
        self.hover_done = 0;
        for entry in intent.entries.iter() {
            if !self
                .bindings
                .iter()
                .any(|binding| same_binding(&binding.entry, entry))
            {
                let Ok(plan) = TimelinePlan::new(entry.duration_ns) else {
                    shared.lock().fail("admitted timeline plan invalid");
                    break;
                };
                self.bindings.push(Binding {
                    entry: entry.clone(),
                    plan,
                    unavailable: intent.list == self.list
                        && old_bindings
                            .iter()
                            .any(|old| old.unavailable && same_binding(&old.entry, entry)),
                    poster_attempted: false,
                    poster: None,
                    known: [[false; 3]; 2],
                    attempted: [[false; 3]; 2],
                });
            }
        }
        self.list = intent.list;
        self.cache = intent.cache;
        self.round_robin = 0;
        self.higher_burst = 0;
        let mut gate = shared.lock();
        gate.view.stats.coalesced_posters = gate
            .view
            .stats
            .coalesced_posters
            .saturating_add(intent.entries.len().saturating_sub(self.bindings.len()) as u64);
    }

    /// Takes the result of the running work, if it has ended, and uses or refuses it.
    fn collect_finished(&mut self, shared: &Shared, background: &Background) {
        let Some(active) = self.work.as_ref() else {
            return;
        };
        observe_metrics(shared);
        // A refused result keeps its lease in here until this function ends.
        let Some(result) = background.take_terminal(active.id) else {
            return;
        };
        record_terminal(shared, &result.outcome);
        // Cancellation no longer targets a live service record. Keep the sole
        // local work/lease through read, but do not leave an already-consumed
        // ID for panic teardown to wait on forever.
        shared.lock().control = None;
        let active = self.work.take().expect("one admitted work");
        // The terminal record remains the sole work until its lease is read and dropped.
        observe_metrics(shared);
        let current = Intent::read(shared);
        let binding = self
            .bindings
            .iter()
            .position(|b| same_binding(&b.entry, &active.entry));
        let valid = !current.closing
            && !current.clearing
            && active.list == current.list
            && active.cache == current.cache
            && result.id == active.id
            && result.correlation == active.correlation
            && result.epoch == active.epoch
            && active.key.source() == &active.entry.source
            && binding.is_some();
        if !valid && let Some(d) = shared.lock().diagnostics.active.as_mut() {
            d.record.acceptance = Acceptance::RejectedStale;
        }
        match result.outcome {
            TerminalOutcome::Succeeded { artifact, reused } if valid => {
                let binding = binding.expect("validated binding");
                self.make_room(shared, active.kind);
                let image = read_artifact(shared, artifact, &active);
                if reused {
                    let mut gate = shared.lock();
                    gate.view.stats.cache_hits = gate.view.stats.cache_hits.saturating_add(1);
                }
                match image {
                    Ok(image) => {
                        if active.entry.source.check_fresh().is_err() {
                            if let Some(d) = shared.lock().diagnostics.active.as_mut() {
                                d.record.acceptance = Acceptance::RejectedSource;
                            }
                            unavailable(shared, &mut self.bindings[binding], &current);
                        } else {
                            match active.kind {
                                Kind::Poster => {
                                    self.bindings[binding].poster = Some(Arc::new(image));
                                    publish_posters(shared, &self.bindings, &current);
                                }
                                Kind::Hover { index } => {
                                    self.accept_hover(shared, &active, binding, index, image);
                                }
                                Kind::Page { page, quality, .. } => self.accept_page(
                                    shared,
                                    &current,
                                    Decoded {
                                        binding,
                                        page,
                                        quality,
                                        spec: active.spec,
                                        image,
                                    },
                                ),
                            }
                        }
                    }
                    Err(_) => self.read_failed(shared, &current, binding, active.kind),
                }
            }
            TerminalOutcome::Failed(failure) if valid => {
                let binding = binding.expect("validated binding");
                self.work_failed(shared, &current, binding, active.kind, failure.class);
            }
            TerminalOutcome::Cancelled | TerminalOutcome::Superseded => {
                if valid
                    && let Kind::Page {
                        page,
                        quality,
                        cache_only: false,
                    } = active.kind
                {
                    self.bindings[binding.expect("validated binding")].attempted[tier(quality)]
                        [page as usize] = false;
                }
            }
            _ => {
                let mut gate = shared.lock();
                gate.view.stats.stale_results = gate.view.stats.stale_results.saturating_add(1);
            }
        }
        finish_diagnostic(shared);
        shared.lock().control = None;
        refresh_bytes(shared, &self.pages, &self.bindings, &self.hover_image);
    }

    /// Frees the older picture before the next one is read.
    fn make_room(&mut self, shared: &Shared, kind: Kind) {
        if matches!(kind, Kind::Page { .. }) {
            // Staging counts: evict and release BEFORE allocating a third atlas.
            if self.pages.len() == 2 {
                drop(self.pages.remove(0));
            }
            let mut gate = shared.lock();
            gate.view.stats.peak_decoded_pages = gate
                .view
                .stats
                .peak_decoded_pages
                .max((self.pages.len() + 1) as u64);
        }
        if matches!(kind, Kind::Hover { .. }) {
            self.hover_image = None;
        }
    }

    fn accept_hover(
        &mut self,
        shared: &Shared,
        active: &Work,
        binding: usize,
        index: u16,
        image: RgbImage,
    ) {
        let image = Arc::new(image);
        self.hover_image = Some((binding, index, Quality::Full, image.clone()));
        // A same-cell pointer change can reuse this read. A
        // replacement or clear cannot inherit its older lease.
        let latest = Intent::read(shared);
        if (latest.list, latest.cache) != (active.list, active.cache) {
            reject_hover(shared, Acceptance::RejectedStale);
        } else if publish_hover(
            shared,
            &self.bindings,
            &latest,
            binding,
            index,
            Quality::Full,
            image,
        ) {
            self.hover_done = latest.hover;
        }
    }

    fn accept_page(&mut self, shared: &Shared, current: &Intent, decoded: Decoded) {
        let (binding, page, quality) = (decoded.binding, decoded.page, decoded.quality);
        self.bindings[binding].known[tier(quality)][page as usize] = true;
        // Full promotion removes a resident quick version for the same page.
        if quality == Quality::Full {
            self.pages
                .retain(|p| !(p.binding == binding && p.page == page));
        }
        self.pages.push(decoded);
        self.hover_done = 0;
        let mut gate = shared.lock();
        if super::owner::current(&gate, current) {
            let elapsed = ns(gate.diagnostics.origin);
            gate.diagnostics
                .first
                .first_page_resident_ns
                .get_or_insert(elapsed);
            if let Some(d) = gate.diagnostics.active.as_mut() {
                d.record.acceptance = Acceptance::PageResident;
            }
        } else if let Some(d) = gate.diagnostics.active.as_mut() {
            d.record.acceptance = Acceptance::RejectedStale;
        }
        let count = if quality == Quality::Quick {
            &mut gate.view.stats.quick_pages
        } else {
            &mut gate.view.stats.full_pages
        };
        *count = count.saturating_add(1);
    }

    /// The work succeeded, but its stored picture could not be read.
    fn read_failed(&mut self, shared: &Shared, current: &Intent, binding: usize, kind: Kind) {
        match kind {
            Kind::Page { page, quality, .. } => {
                self.bindings[binding].known[tier(quality)][page as usize] = false;
            }
            Kind::Poster => {
                publish_posters(shared, &self.bindings, current);
            }
            Kind::Hover { index } => {
                if hover_matches(current, &self.bindings, binding, index) {
                    publish_hover_unavailable(shared, current);
                    self.hover_done = current.hover;
                }
            }
        }
    }

    /// The work itself failed.
    fn work_failed(
        &mut self,
        shared: &Shared,
        current: &Intent,
        binding: usize,
        kind: Kind,
        class: FailureClass,
    ) {
        if class == FailureClass::SourceChanged {
            unavailable(shared, &mut self.bindings[binding], current);
        }
        match kind {
            Kind::Page {
                page,
                quality,
                cache_only: true,
            } => {
                self.bindings[binding].known[tier(quality)][page as usize] = false;
            }
            Kind::Hover { index } => {
                if hover_matches(current, &self.bindings, binding, index) {
                    publish_hover_unavailable(shared, current);
                    self.hover_done = current.hover;
                }
            }
            Kind::Poster => {
                publish_posters(shared, &self.bindings, current);
            }
            _ => {}
        }
    }

    /// Nothing is left to wait for, so a closing owner may end its loop.
    fn drained(&self, shared: &Shared, state: ServiceState) -> bool {
        self.work.is_none()
            && !assets::pending(shared)
            && state == ServiceState::Exited
            && !capacity_control::pending(shared)
            && !prune_control::owner_pending(shared)
            && !expiry_control::owner_pending(shared)
            && !media_clear_control::owner_pending(shared)
    }

    /// One whole turn, with its wait, while the cache is being cleared.
    fn clear_turn(&self, shared: &Shared, background: &Background) {
        media_clear_control::drive(shared, background);
        let intent = Intent::read(shared);
        // Replacement can race row preparation. Retain this acknowledgement
        // until current bindings can commit, without issuing another clear.
        if media_clear_control::acknowledged(shared, intent.cache)
            && (self.list, self.cache) == (intent.list, intent.cache)
        {
            publish_clear_completion(shared, &self.bindings, &intent);
        }
        wait(shared, None);
    }

    /// Decides what to make next: hover first, then posters, then pages in advance.
    fn choose(&mut self, shared: &Shared, intent: &Intent) -> Option<Choice> {
        let active = intent.binding(&self.bindings);
        let chosen = self.choose_hover(shared, intent, active);
        let chosen = self.choose_poster(intent, active, chosen);
        let speculative_enabled =
            shared.lock().budget.remaining != SpeculativePageBudget::Admissions(0);
        if chosen.is_none()
            && intent.target.is_none()
            && !self.bindings.is_empty()
            && speculative_enabled
            && intent.timeline_enabled
        {
            self.choose_page()
        } else {
            chosen
        }
    }

    /// Answers the pointer from pictures in memory. Without one, chooses the work that makes it.
    fn choose_hover(
        &mut self,
        shared: &Shared,
        intent: &Intent,
        active: Option<usize>,
    ) -> Option<Choice> {
        let (Some(binding), Some(target)) = (active, intent.target) else {
            self.hover_image = None;
            return None;
        };
        if self.hover_done == intent.hover {
            return None;
        }
        let index = self.bindings[binding].plan.index_at(target);
        if self.bindings[binding].unavailable
            || self.bindings[binding].entry.source.check_fresh().is_err()
        {
            unavailable(shared, &mut self.bindings[binding], intent);
            self.hover_done = intent.hover;
            None
        } else if let Some((_, _, quality, image)) =
            self.hover_image.as_ref().filter(|(b, i, quality, _)| {
                *b == binding
                    && *i == index
                    && (*quality == Quality::Full
                        || best_page(&self.pages, binding, (index / 48) as u8)
                            .is_none_or(|p| self.pages[p].quality == Quality::Quick))
            })
        {
            if publish_hover(
                shared,
                &self.bindings,
                intent,
                binding,
                index,
                *quality,
                image.clone(),
            ) {
                self.hover_done = intent.hover;
            }
            None
        } else if let Some(position) = best_page(&self.pages, binding, (index / 48) as u8) {
            self.hover_from_page(shared, intent, binding, index, position);
            None
        } else {
            let page = (index / 48) as u8;
            let known = if self.bindings[binding].known[1][page as usize] {
                Some(Quality::Full)
            } else if self.bindings[binding].known[0][page as usize] {
                Some(Quality::Quick)
            } else {
                None
            };
            Some((
                binding,
                if let Some(quality) = known {
                    Kind::Page {
                        page,
                        quality,
                        cache_only: true,
                    }
                } else {
                    Kind::Hover { index }
                },
                Priority::P0ActiveUserRequest,
            ))
        }
    }

    /// Cuts the hover picture out of the page at `position` and shows it.
    fn hover_from_page(
        &mut self,
        shared: &Shared,
        intent: &Intent,
        binding: usize,
        index: u16,
        position: usize,
    ) {
        let page = self.pages.remove(position);
        self.hover_image = None;
        let direct = shared.lock().diagnostics.direct.clone();
        let span = direct.span(CostPhase::Crop);
        let cropped = crop_cell(&page.image, page.spec.geometry(), (index % 48) as u8);
        span.finish(cropped.is_ok());
        if let Ok(image) = cropped {
            direct.add_cost(CostCounter::CroppedRgbBytes, image.pixels.len() as u64);
            let image = Arc::new(image);
            if publish_hover(
                shared,
                &self.bindings,
                intent,
                binding,
                index,
                page.quality,
                image.clone(),
            ) {
                self.hover_done = intent.hover;
            }
            self.hover_image = Some((binding, index, page.quality, image));
        } else {
            publish_hover_unavailable(shared, intent);
            self.hover_done = intent.hover;
        }
        self.pages.push(page);
    }

    /// Gives a waiting poster its turn. Otherwise `chosen` stays as it is.
    fn choose_poster(
        &self,
        intent: &Intent,
        active: Option<usize>,
        mut chosen: Option<Choice>,
    ) -> Option<Choice> {
        // Four higher admissions, then an eligible lower poster admission.
        let lower = self
            .bindings
            .iter()
            .enumerate()
            .find(|(index, b)| {
                intent.preview_enabled
                    && preview_binding_requested(
                        &intent.entries,
                        intent.preview_ids.as_deref().map(Vec::as_slice),
                        &b.entry,
                    )
                    && Some(*index) != active
                    && !b.unavailable
                    && !b.poster_attempted
            })
            .map(|(i, _)| i);
        if self.higher_burst >= 4
            && let Some(binding) = lower
        {
            chosen = Some((binding, Kind::Poster, Priority::P2VisibleNext));
        }
        if chosen.is_none() {
            if let Some(binding) = active.filter(|index| {
                intent.preview_enabled
                    && preview_binding_requested(
                        &intent.entries,
                        intent.preview_ids.as_deref().map(Vec::as_slice),
                        &self.bindings[*index].entry,
                    )
                    && !self.bindings[*index].unavailable
                    && !self.bindings[*index].poster_attempted
            }) {
                chosen = Some((binding, Kind::Poster, Priority::P1ActiveVideo));
            } else if let Some(binding) = lower {
                chosen = Some((binding, Kind::Poster, Priority::P2VisibleNext));
            }
        }
        chosen
    }

    /// Chooses the next timeline page to make in advance.
    fn choose_page(&mut self) -> Option<Choice> {
        // Complete every source's quick pages before any full upgrade. Round robin sources.
        for quality in [Quality::Quick, Quality::Full] {
            for offset in 0..self.bindings.len() {
                let index = (self.round_robin + offset) % self.bindings.len();
                let b = &self.bindings[index];
                if b.unavailable {
                    continue;
                }
                if let Some(page) = (0..b.plan.page_count())
                    .find(|page| !b.attempted[tier(quality)][*page as usize])
                {
                    self.round_robin = (index + 1) % self.bindings.len();
                    return Some((
                        index,
                        Kind::Page {
                            page,
                            quality,
                            cache_only: false,
                        },
                        Priority::P3Background,
                    ));
                }
            }
        }
        None
    }

    /// Hands the chosen work to the background. `Break` ends this turn of the loop at once.
    fn submit(
        &mut self,
        shared: &Shared,
        background: &Background,
        intent: &Intent,
        status: &ServiceStatus,
        choice: Choice,
    ) -> ControlFlow<()> {
        let (binding, kind, priority) = choice;

        let paused = {
            let gate = shared.lock();
            gate.capacity_paused || gate.migration.is_some()
        };
        if paused {
            wait(shared, None);
            return ControlFlow::Break(());
        }
        if self.next_request == u64::MAX {
            shared
                .lock()
                .fail("thumbnail request identifiers exhausted");
            background.close();
            return ControlFlow::Break(());
        }
        let b = &self.bindings[binding];
        let Ok(spec) = spec_for(b, kind) else {
            shared.lock().fail("thumbnail plan invalid");
            return ControlFlow::Break(());
        };
        let correlation = Correlation {
            consumer: 1,
            request_generation: self.next_request,
        };
        self.next_request += 1;
        let Ok((request, factory)) =
            jpeg_request(b.entry.source.clone(), spec.clone(), priority, correlation)
        else {
            shared.lock().fail("thumbnail request invalid");
            return ControlFlow::Break(());
        };
        let metrics = factory.metrics();
        let key = request.key.clone();
        let epoch = status.cache.as_ref().map_or(0, |cache| cache.epoch);
        let factory: Box<dyn ProducerFactory> = if matches!(
            kind,
            Kind::Page {
                cache_only: true,
                ..
            }
        ) {
            Box::new(CacheOnly)
        } else {
            Box::new(factory)
        };

        // Linearize the in-memory queue admission with the all-demand pause.
        // Producer execution and Cache lookup/reservation run on Background.
        let admitted = {
            let mut gate = shared.lock();
            let reservation = reserve(&mut gate, intent, b, kind, priority);
            reservation.map(|tag| (tag, background.submit(request, factory)))
        };
        let Some((reservation, result)) = admitted else {
            wait(shared, None);
            return ControlFlow::Break(());
        };
        match result {
            Ok(id) => {
                let work = Work {
                    id,
                    entry: b.entry.clone(),
                    kind,
                    spec,
                    key,
                    correlation,
                    epoch,
                    list: intent.list,
                    cache: intent.cache,
                    metrics,
                };
                self.register(shared, background, intent, choice, work, reservation);
            }
            Err(error) => {
                // Background Close is out of band: it may win after this
                // owner's open intent read but before the submit call.
                // Only that exact refusal under Client Close authority is
                // normal shutdown; every other admission error fails closed.

                let expected_close = matches!(
                    &error,
                    player_jobs::SubmitError::Core(player_core::jobs::AdmissionError::Closed)
                ) && shared.lock().close_requested;

                let _ = error;
                if !expected_close {
                    shared.lock().fail("thumbnail work admission failed");
                }
                background.close();
            }
        }
        ControlFlow::Continue(())
    }

    /// Notes the work the background has just accepted, and cancels it if it is already outdated.
    fn register(
        &mut self,
        shared: &Shared,
        background: &Background,
        intent: &Intent,
        choice: Choice,
        work: Work,
        reservation: u64,
    ) {
        let (binding, kind, priority) = choice;
        let id = work.id;
        self.work = Some(work);
        match kind {
            Kind::Poster => self.bindings[binding].poster_attempted = true,
            Kind::Page {
                page,
                quality,
                cache_only: false,
            } => self.bindings[binding].attempted[tier(quality)][page as usize] = true,
            _ => {}
        }
        self.higher_burst =
            if priority == Priority::P2VisibleNext || priority == Priority::P3Background {
                0
            } else {
                self.higher_burst.saturating_add(1)
            };
        let diagnostic = new_diagnostic(self.work.as_ref().expect("admitted"), priority);
        let cancel = {
            let mut gate = shared.lock();
            gate.diagnostics.active = Some(diagnostic);
            gate.control = Some(Control {
                id,
                background_page: priority == Priority::P3Background,
                cancel_requested: false,
            });
            gate.view.stats.jobs_submitted = gate.view.stats.jobs_submitted.saturating_add(1);
            if matches!(kind, Kind::Poster) {
                gate.view.stats.poster_jobs_submitted =
                    gate.view.stats.poster_jobs_submitted.saturating_add(1);
            }
            if priority == Priority::P3Background {
                gate.view.stats.background_jobs_submitted =
                    gate.view.stats.background_jobs_submitted.saturating_add(1);
            }
            gate.view.stats.peak_work_records = gate.view.stats.peak_work_records.max(1);
            // Recheck the submit/register race under the intent gate, then cancel outside.
            if gate.close_requested
                || gate.clear_pending
                || gate.fences.list != intent.list
                || gate.fences.cache != intent.cache
                || (priority == Priority::P3Background
                    && (gate.view.hover.requested_ns.is_some() || gate.budget.revoked(reservation)))
            {
                gate.cancel(false)
            } else {
                None
            }
        };
        if let Some(id) = cancel {
            record_cancel(shared, background, id);
        }
    }
}

/// Writes into the running diagnostic how the work ended.
fn record_terminal(shared: &Shared, outcome: &TerminalOutcome) {
    let mut gate = shared.lock();
    if let Some(diag) = gate.diagnostics.active.as_mut() {
        diag.record.terminal_elapsed_ns = Some(ns(diag.started));
        diag.record.terminal = Some(match outcome {
            TerminalOutcome::Succeeded { reused, .. } => {
                WorkTerminal::Succeeded { reused: *reused }
            }
            TerminalOutcome::Cancelled => WorkTerminal::Cancelled,
            TerminalOutcome::Superseded => WorkTerminal::Superseded,
            TerminalOutcome::Failed(f) => WorkTerminal::Failed(f.class),
        });
    }
}

/// Reads the finished picture and gives its lease back.
fn read_artifact(
    shared: &Shared,
    artifact: ReadLease,
    active: &Work,
) -> Result<RgbImage, ThumbnailError> {
    // On unwind, drop the artifact before freeing the test slot.

    // Moved into a local after the slot: a parameter would drop after it.
    let mut artifact = artifact;

    let image = read_jpeg_measured(&mut artifact, &active.spec, &active.metrics);
    if let Some(d) = shared.lock().diagnostics.active.as_mut() {
        d.record.read = if image.is_ok() {
            ReadDisposition::Decoded
        } else {
            ReadDisposition::Failed
        };
        d.record.acceptance = Acceptance::None;
    }
    // Retain the lease through the entire decode, then release before replacement admission.
    drop(artifact);

    image
}

/// Closes the running diagnostic and adds it to the history.
fn finish_diagnostic(shared: &Shared) {
    {
        let mut gate = shared.lock();
        if let Some(d) = gate.diagnostics.active.as_mut()
            && d.record.acceptance == Acceptance::Pending
        {
            d.record.acceptance = Acceptance::None;
        }
    }
    let diagnostic = shared.lock().diagnostics.active.take();
    if let Some(diag) = diagnostic {
        let r = diag.snapshot();
        shared.lock().diagnostics.finish(r);
    }
}

fn spec_for(b: &Binding, kind: Kind) -> Result<JpegSpec, ThumbnailError> {
    match kind {
        Kind::Poster => JpegSpec::poster(b.entry.video_ordinal, b.entry.duration_ns),
        Kind::Hover { index } => JpegSpec::hover(
            b.entry.video_ordinal,
            &b.plan,
            b.plan.target(index).expect("bounded index"),
        ),
        Kind::Page { page, quality, .. } => {
            JpegSpec::page(b.entry.video_ordinal, &b.plan, page, quality)
        }
    }
}

/// Decides under the held gate whether the work is still wanted. `Some` carries the page
/// budget's tag, or 0 for work the budget does not count.
fn reserve(
    gate: &mut Gate,
    intent: &Intent,
    b: &Binding,
    kind: Kind,
    priority: Priority,
) -> Option<u64> {
    // Pointer motion and activation do not advance the list fence.
    // Recheck demand at admission, coalescing the same cell or page.
    let wanted_cell = || {
        gate.view
            .hover
            .requested_ns
            .filter(|_| gate.view.active_id == intent.active)
            .map(|target| b.plan.index_at(target))
    };
    let generation_allowed = match kind {
        Kind::Poster => {
            gate.preview_enabled
                && preview_binding_requested(
                    &gate.entries,
                    gate.preview_ids.as_deref().map(Vec::as_slice),
                    &b.entry,
                )
        }
        Kind::Hover { index } => gate.timeline_enabled && wanted_cell() == Some(index),
        Kind::Page {
            page,
            cache_only: true,
            ..
        } => gate.timeline_enabled && wanted_cell().is_some_and(|i| (i / 48) as u8 == page),
        Kind::Page {
            cache_only: false, ..
        } => gate.timeline_enabled,
    };
    if gate.capacity_paused
        || gate.migration.is_some()
        || !generation_allowed
        || gate.close_requested
        || gate.clear_pending
        || gate.fences.list != intent.list
        || gate.fences.cache != intent.cache
    {
        None
    } else if priority != Priority::P3Background {
        Some(0)
    } else if gate.close_requested
        || gate.clear_pending
        || gate.fences.list != intent.list
        || gate.fences.cache != intent.cache
        || gate.view.hover.requested_ns.is_some()
    {
        None
    } else {
        let tag = gate.budget.reserve();
        gate.view.page_budget = gate.budget.remaining;
        tag
    }
}

/// The first diagnostic record of a work the background has just accepted.
fn new_diagnostic(work: &Work, priority: Priority) -> Active {
    Active {
        record: WorkDiagnostic {
            serial: work.correlation.request_generation,
            kind: match work.kind {
                Kind::Poster => WorkKind::Poster,
                Kind::Hover { .. } => WorkKind::Hover,
                Kind::Page {
                    page,
                    quality,
                    cache_only,
                } => WorkKind::Page {
                    page,
                    quality,
                    cache_only,
                },
            },
            priority,
            targets_admitted: work.spec.targets().len() as u8,
            elapsed_ns: 0,
            terminal_elapsed_ns: None,
            terminal: None,
            read: ReadDisposition::NotRead,
            acceptance: Acceptance::Pending,
            // No graph counts have been folded into the view yet.
            source_metrics: Default::default(),
            native_stage: work.metrics.stage_snapshot(),
            cost: work.metrics.cost_snapshot(),
        },
        metrics: work.metrics.clone(),
        started: Instant::now(),
    }
}

struct CacheOnly;
pub(super) fn observe_metrics(shared: &Shared) {
    let mut gate = shared.lock();
    if let Some(active) = gate.diagnostics.active.as_mut() {
        let current = active.metrics.snapshot();
        let prior = std::mem::replace(&mut active.record.source_metrics, current);
        gate.view.stats.observe_graphs(prior, current);
    }
}
fn hover_matches(intent: &Intent, bindings: &[Binding], binding: usize, index: u16) -> bool {
    intent.binding(bindings) == Some(binding)
        && intent
            .target
            .is_some_and(|target| bindings[binding].plan.index_at(target) == index)
}
impl ProducerFactory for CacheOnly {
    fn create(&mut self, _: u8) -> Result<Box<dyn Producer>, JobFailure> {
        Err(JobFailure {
            class: FailureClass::Permanent,
            message: "known thumbnail page cache miss".into(),
        })
    }
}
fn tier(quality: Quality) -> usize {
    if quality == Quality::Full { 1 } else { 0 }
}
fn best_page(pages: &[Decoded], binding: usize, page: u8) -> Option<usize> {
    pages
        .iter()
        .enumerate()
        .filter(|(_, p)| p.binding == binding && p.page == page)
        .max_by_key(|(_, p)| tier(p.quality))
        .map(|(i, _)| i)
}
fn wait(shared: &Shared, idle_hover: Option<u64>) {
    let gate = shared.lock();
    // A hover can change after the idle selection pass but before this
    // lock. Its notification has already fired. Recheck the generation
    // under the wait lock, without spinning while existing work drains.
    let pending = shared.wake.pending();
    let should_wait = !*pending
        && !gate.asset_admission_unseen
        && idle_hover.is_none_or(|generation| generation == gate.fences.hover);

    // Transfer the wait to the notification lock before releasing the
    // gate. A ticket can signal without ever acquiring the client gate.
    drop(gate);
    if should_wait {
        drop(
            shared
                .wake
                .ready
                .wait_timeout(pending, Duration::from_millis(5))
                .unwrap_or_else(|e| e.into_inner()),
        );
    }
}
fn current(gate: &Gate, intent: &Intent) -> bool {
    !gate.close_requested
        && !gate.clear_pending
        && gate.fences.list == intent.list
        && gate.fences.cache == intent.cache
}
fn publication_metrics(shared: &Shared) -> Arc<Metrics> {
    let gate = shared.lock();
    gate.diagnostics
        .active
        .as_ref()
        .map_or_else(|| gate.diagnostics.direct.clone(), |a| a.metrics.clone())
}

fn poster_rows(bindings: &[Binding], intent: &Intent) -> Vec<Poster> {
    intent
        .entries
        .iter()
        .map(|entry| {
            let binding = bindings.iter().find(|b| same_binding(&b.entry, entry));
            let requested = intent.preview_enabled
                && preview_requested(intent.preview_ids.as_deref().map(Vec::as_slice), entry.id);
            let image = requested
                .then(|| binding.and_then(|b| b.poster.clone()))
                .flatten();
            let state = if !requested {
                SlotState::Unavailable
            } else if image.is_some() {
                SlotState::Ready
            } else if binding.is_some_and(|b| b.unavailable || b.poster_attempted) {
                SlotState::Unavailable
            } else {
                SlotState::Pending
            };
            Poster {
                id: entry.id,
                label: entry.label.clone(),
                state,
                image,
            }
        })
        .collect()
}
fn publish_clear_completion(shared: &Shared, bindings: &[Binding], intent: &Intent) -> bool {
    let metric = publication_metrics(shared);
    let span = metric.span(CostPhase::Publication);
    let posters = poster_rows(bindings, intent);

    let old = {
        let mut gate = shared.lock();
        if gate.close_requested
            || !gate.clear_pending
            || gate.view.state != ClientState::Clearing
            || gate.fences.list != intent.list
            || gate.fences.cache != intent.cache
            || !media_clear_control::can_publish(&gate, intent.cache)
        {
            return false;
        }
        if gate.bump(false, false, false).is_err() {
            return false;
        }
        let old = std::mem::replace(&mut gate.view.posters, posters);
        gate.clear_pending = false;
        gate.view.state = ClientState::Ready;
        media_clear_control::published(&mut gate);
        old
    };
    drop(old);

    span.finish(true);
    true
}
fn publish_posters(shared: &Shared, bindings: &[Binding], intent: &Intent) {
    let metric = publication_metrics(shared);
    let span = metric.span(CostPhase::Publication);
    let posters = poster_rows(bindings, intent);
    let old = {
        let mut gate = shared.lock();
        if !current(&gate, intent) {
            if let Some(d) = gate.diagnostics.active.as_mut()
                && d.record.kind == WorkKind::Poster
                && d.record.read == ReadDisposition::Decoded
            {
                d.record.acceptance = Acceptance::RejectedStale;
            }
            return;
        }
        let accepted = posters
            .iter()
            .zip(&gate.view.posters)
            .filter(|(new, old)| new.image.is_some() && old.image.is_none())
            .count() as u8;
        if accepted > 0 {
            gate.diagnostics.accepted_posters(accepted);
        }
        let old = std::mem::replace(&mut gate.view.posters, posters);
        let _ = gate.bump(false, false, false);
        old
    };
    drop(old);

    span.finish(true);
}
fn reject_hover(shared: &Shared, reason: Acceptance) {
    let mut gate = shared.lock();
    if let Some(d) = gate.diagnostics.active.as_mut()
        && d.record.kind == WorkKind::Hover
        && d.record.read == ReadDisposition::Decoded
    {
        d.record.acceptance = reason;
    }
}
fn publish_hover(
    shared: &Shared,
    bindings: &[Binding],
    intent: &Intent,
    binding: usize,
    index: u16,
    quality: Quality,
    image: Arc<RgbImage>,
) -> bool {
    let metric = publication_metrics(shared);
    let span = metric.span(CostPhase::Publication);
    let Some(target) = intent.target else {
        reject_hover(shared, Acceptance::RejectedStale);
        return false;
    };
    if intent.binding(bindings) != Some(binding) || bindings[binding].plan.index_at(target) != index
    {
        reject_hover(shared, Acceptance::RejectedStale);
        return false;
    }
    // Freshness must be established off-UI even for each new intent using reused pixels.
    if bindings[binding].entry.source.check_fresh().is_err() {
        reject_hover(shared, Acceptance::RejectedSource);
        return false;
    }
    let hover = Hover {
        requested_ns: Some(target),
        representative_ns: bindings[binding].plan.target(index),
        quality: Some(quality),
        state: SlotState::Ready,
        image: Some(image),
    };
    let old = {
        let mut gate = shared.lock();
        if !current(&gate, intent)
            || gate.fences.hover != intent.hover
            || gate.view.active_id != intent.active
        {
            if let Some(d) = gate.diagnostics.active.as_mut()
                && d.record.kind == WorkKind::Hover
                && d.record.read == ReadDisposition::Decoded
            {
                d.record.acceptance = Acceptance::RejectedStale;
            }
            return false;
        }
        // A late quick page can never replace a full cell for the same intent.
        if gate.view.hover.quality == Some(Quality::Full) && quality == Quality::Quick {
            drop(gate);
            span.finish(true);
            return true;
        }
        gate.diagnostics.accepted_hover();
        let old = std::mem::replace(&mut gate.view.hover, hover);
        let _ = gate.bump(false, false, false);
        old
    };
    drop(old);
    span.finish(true);
    true
}
fn publish_hover_unavailable(shared: &Shared, intent: &Intent) {
    let old = {
        let mut gate = shared.lock();
        if !current(&gate, intent) || gate.fences.hover != intent.hover {
            return;
        }
        let mut hover = Hover::empty(intent.target);
        hover.state = SlotState::Unavailable;
        let old = std::mem::replace(&mut gate.view.hover, hover);
        let _ = gate.bump(false, false, false);
        old
    };
    drop(old);
}
fn unavailable(shared: &Shared, binding: &mut Binding, intent: &Intent) {
    binding.unavailable = true;
    binding.poster = None;
    let old = {
        let mut gate = shared.lock();
        if !current(&gate, intent) {
            return;
        }
        let mut removed = Vec::new();
        let entries = gate.entries.clone();
        for poster in &mut gate.view.posters {
            if entries
                .iter()
                .any(|entry| entry.id == poster.id && same_binding(entry, &binding.entry))
            {
                if let Some(image) = poster.image.take() {
                    removed.push(image);
                }
                poster.state = SlotState::Unavailable;
            }
        }
        let hover = if entries.iter().any(|entry| {
            Some(entry.id) == gate.view.active_id && same_binding(entry, &binding.entry)
        }) {
            let target = gate.view.hover.requested_ns;
            let mut hover = Hover::empty(target);
            hover.state = SlotState::Unavailable;
            Some(std::mem::replace(&mut gate.view.hover, hover))
        } else {
            None
        };
        let _ = gate.bump(false, false, false);
        (removed, hover)
    };
    drop(old);
}
fn refresh_bytes(
    shared: &Shared,
    pages: &[Decoded],
    bindings: &[Binding],
    hover: &Option<(usize, u16, Quality, Arc<RgbImage>)>,
) {
    let mut unique: Vec<Arc<RgbImage>> = Vec::with_capacity(18);
    for image in bindings
        .iter()
        .filter_map(|b| b.poster.as_ref())
        .chain(hover.as_ref().map(|(_, _, _, image)| image))
    {
        if !unique.iter().any(|known| Arc::ptr_eq(known, image)) {
            unique.push(image.clone());
        }
    }
    let bytes = pages
        .iter()
        .map(|p| p.image.pixels.len() as u64)
        .chain(unique.iter().map(|p| p.pixels.len() as u64))
        .fold(0u64, u64::saturating_add);
    let mut gate = shared.lock();
    gate.view.stats.retained_rgb_bytes = bytes;
}
