//! Explicit, isolated page traversal experiment. Ordinary factories never opt in.
use crate::{JpegFactory, JpegSpec, Metrics, Quality, RgbImage, ThumbnailError, TimingEnd};
use player_cache::ReadLease;
use player_core::jobs::{Correlation, Priority};
use player_jobs::JobRequest;
use player_state::SourceIdentity;
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageStrategy {
    AccurateSeeks,
    ForwardDecode,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetObservation {
    pub ordinal: u8,
    pub target_ns: u64,
    pub stream_time_ns: u64,
    pub duration_ns: u64,
    pub acquisition_ns: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraversalSnapshot {
    pub strategy: PageStrategy,
    pub samples_pulled: u64,
    pub samples_discarded: u64,
    pub handoff_duplicates: u64,
    pub retained_reuses: u64,
    pub playing_transitions: u64,
    pub targets_completed: u8,
    pub targets: [Option<TargetObservation>; 48],
    pub active_target: Option<u8>,
    pub active_elapsed_ns: Option<u64>,
    pub active_end: Option<TimingEnd>,
    pub overflowed: bool,
}
struct State {
    snapshot: TraversalSnapshot,
    started: Option<Instant>,
}
pub struct TraversalMetrics {
    state: Mutex<State>,
}
#[derive(Clone, Copy)]
pub(crate) enum Counter {
    Pulled,
    Discarded,
    Duplicate,
    Reused,
    Playing,
}
impl TraversalMetrics {
    pub(crate) fn new(strategy: PageStrategy) -> Self {
        Self {
            state: Mutex::new(State {
                snapshot: TraversalSnapshot {
                    strategy,
                    samples_pulled: 0,
                    samples_discarded: 0,
                    handoff_duplicates: 0,
                    retained_reuses: 0,
                    playing_transitions: 0,
                    targets_completed: 0,
                    targets: [None; 48],
                    active_target: None,
                    active_elapsed_ns: None,
                    active_end: None,
                    overflowed: false,
                },
                started: None,
            }),
        }
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn snapshot(&self) -> TraversalSnapshot {
        let mut state = self.lock();
        refresh(&mut state);
        state.snapshot.clone()
    }
    pub(crate) fn start(&self, ordinal: usize) {
        let mut state = self.lock();
        if state.snapshot.active_target.is_some() {
            return;
        }
        if ordinal >= 48 {
            state.snapshot.overflowed = true;
            return;
        }
        state.snapshot.active_target = Some(ordinal as u8);
        state.snapshot.active_elapsed_ns = Some(0);
        state.snapshot.active_end = Some(TimingEnd::Active);
        state.started = Some(Instant::now());
    }
    pub(crate) fn count(&self, counter: Counter) {
        let mut state = self.lock();
        let field = match counter {
            Counter::Pulled => &mut state.snapshot.samples_pulled,
            Counter::Discarded => &mut state.snapshot.samples_discarded,
            Counter::Duplicate => &mut state.snapshot.handoff_duplicates,
            Counter::Reused => &mut state.snapshot.retained_reuses,
            Counter::Playing => &mut state.snapshot.playing_transitions,
        };
        if let Some(next) = field.checked_add(1) {
            *field = next;
        } else {
            state.snapshot.overflowed = true;
        }
    }
    pub(crate) fn complete(&self, target_ns: u64, interval: crate::traversal_policy::Interval) {
        let mut state = self.lock();
        refresh(&mut state);
        let Some(ordinal) = state.snapshot.active_target else {
            state.snapshot.overflowed = true;
            return;
        };
        if state.snapshot.active_end != Some(TimingEnd::Active)
            || state.snapshot.targets[ordinal as usize].is_some()
        {
            state.snapshot.overflowed = true;
            return;
        }
        state.snapshot.targets[ordinal as usize] = Some(TargetObservation {
            ordinal,
            target_ns,
            stream_time_ns: interval.start,
            duration_ns: interval.duration,
            acquisition_ns: state.snapshot.active_elapsed_ns.unwrap_or(0),
        });
        state.snapshot.targets_completed += 1;
        state.snapshot.active_target = None;
        state.snapshot.active_elapsed_ns = None;
        state.snapshot.active_end = None;
        state.started = None;
    }
    pub(crate) fn end(&self, end: TimingEnd) {
        let mut state = self.lock();
        if state.snapshot.active_end == Some(TimingEnd::Active) {
            refresh(&mut state);
            state.started = None;
            state.snapshot.active_end = Some(end);
        }
    }
}
fn refresh(state: &mut State) {
    if let Some(started) = state.started {
        let ns = started.elapsed().as_nanos();
        state.snapshot.overflowed |= ns > u128::from(u64::MAX);
        state.snapshot.active_elapsed_ns = Some(ns.min(u128::from(u64::MAX)) as u64);
    }
}

pub fn page_request(
    source: SourceIdentity,
    spec: JpegSpec,
    priority: Priority,
    correlation: Correlation,
    strategy: PageStrategy,
) -> Result<(JobRequest, JpegFactory, Arc<TraversalMetrics>), ThumbnailError> {
    validate_spec(&spec)?;
    let tracker = Arc::new(TraversalMetrics::new(strategy));
    let namespace = match strategy {
        PageStrategy::AccurateSeeks => "thumbnail_page_experiment_seek_v1",
        PageStrategy::ForwardDecode => "thumbnail_page_experiment_forward_v1",
    };
    let (request, factory) = crate::jpeg_producer::request_inner(
        source,
        spec,
        priority,
        correlation,
        namespace,
        Some((strategy, tracker.clone())),
    )?;
    Ok((request, factory, tracker))
}
fn validate_spec(spec: &JpegSpec) -> Result<(), ThumbnailError> {
    let geometry = spec.geometry();
    if !spec.is_page()
        || spec.quality != Quality::Quick
        || spec.video_ordinal >= 128
        || spec.duration_ns == 0
        || spec.duration_ns > i64::MAX as u64
        || !crate::traversal_policy::targets_valid(spec.targets(), spec.duration_ns)
        || geometry.cell_count as usize != spec.targets().len()
        || geometry.columns != 8
        || geometry.rows != u32::from(geometry.cell_count).div_ceil(8)
        || !(1..=512).contains(&geometry.cell_width)
        || !(1..=512).contains(&geometry.cell_height)
        || geometry
            .cell_width
            .checked_mul(geometry.columns)
            .is_none_or(|v| v > 1280)
        || geometry
            .cell_height
            .checked_mul(geometry.rows)
            .is_none_or(|v| v > 540)
    {
        return Err(ThumbnailError(
            "diagnostic page outside admitted Quick profile bounds",
        ));
    }
    Ok(())
}
pub fn read_page(
    lease: &mut ReadLease,
    spec: &JpegSpec,
    metrics: &Arc<Metrics>,
) -> Result<RgbImage, ThumbnailError> {
    crate::jpeg::read_jpeg_measured(lease, spec, metrics)
}
