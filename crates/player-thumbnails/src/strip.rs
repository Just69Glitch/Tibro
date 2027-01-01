//! The small pictures above the time bar: one decoder stays open and goes where the pointer is.
//! They live in memory only, at most 144 of 240 x 135 pixels, and as long as the film is open.
use crate::{RgbImage, ThumbnailError, ThumbnailSpec, TimelinePlan, native::Graph};
use player_state::SourceIdentity;
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const WIDTH: u32 = 240;
const HEIGHT: u32 = 135;
/// So many places without a picture, one after the other: then only the one under the pointer is
/// tried, and nothing at all if there never was a picture.
const FAILURES: u32 = 4;
const PATIENCE: Duration = Duration::from_secs(10);
/// For a place that the pointer has left.
const LESS_PATIENCE: Duration = Duration::from_secs(2);
/// The decoder closes when nobody needed it for so long.
const REST: Duration = Duration::from_secs(10);

#[derive(Clone)]
enum Cell {
    Missing,
    Made(Arc<RgbImage>),
    Failed,
}
struct State {
    cells: Vec<Cell>,
    /// Where the pointer is.
    aim: Option<usize>,
    closing: bool,
    ended: bool,
}
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}
struct Ended(Arc<Shared>);
impl Drop for Ended {
    fn drop(&mut self) {
        self.0.lock().ended = true;
    }
}
pub struct Strip {
    shared: Arc<Shared>,
    plan: TimelinePlan,
}
impl Strip {
    /// `ahead`: fills at once. Otherwise only while the pointer is over the bar.
    pub fn open(
        source: SourceIdentity,
        video_ordinal: u32,
        duration_ns: u64,
        ahead: bool,
    ) -> Result<Self, ThumbnailError> {
        let plan = TimelinePlan::new(duration_ns)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                cells: vec![Cell::Missing; usize::from(plan.cell_count())],
                aim: None,
                closing: false,
                ended: false,
            }),
            changed: Condvar::new(),
        });
        let (own, its_plan) = (shared.clone(), plan.clone());
        std::thread::Builder::new()
            .name("tibro-strip".into())
            .spawn(move || {
                // Also after a panic: the player waits for this before it closes.
                let _ended = Ended(own.clone());
                fill(&own, &source, video_ordinal, &its_plan, ahead);
            })
            .map_err(|_| ThumbnailError("the thread for the pictures did not start"))?;
        Ok(Self { shared, plan })
    }
    /// Pictures near this place come first.
    pub fn aim(&self, target_ns: Option<u64>) {
        let mut state = self.shared.lock();
        state.aim = target_ns.map(|target| usize::from(self.plan.index_at(target)));
        self.shared.changed.notify_all();
    }
    /// The finished picture nearest to this place, and the place it shows.
    pub fn nearest(&self, target_ns: u64) -> Option<(u64, Arc<RgbImage>)> {
        let state = self.shared.lock();
        let aim = usize::from(self.plan.index_at(target_ns));
        // One from far away would be wrong where none can come.
        let failed = matches!(state.cells[aim], Cell::Failed);
        let most = if failed { 5 } else { state.cells.len() };
        around(aim, state.cells.len())
            .take(most)
            .find_map(|index| match &state.cells[index] {
                Cell::Made(image) => Some((self.plan.target(index as u16)?, image.clone())),
                _ => None,
            })
    }
    /// Its decoder is closed.
    pub fn ended(&self) -> bool {
        self.shared.lock().ended
    }
    /// Nothing can be shown and nothing will be.
    pub fn failed(&self) -> bool {
        let state = self.shared.lock();
        state.ended && !(state.cells.iter()).any(|cell| matches!(cell, Cell::Made(_)))
    }
    pub fn close(&self) {
        self.shared.lock().closing = true;
        self.shared.changed.notify_all();
    }
}
impl Drop for Strip {
    /// Does not wait: a decoder can take long to stop.
    fn drop(&mut self) {
        self.close();
    }
}

/// All places, the nearest first.
fn around(aim: usize, count: usize) -> impl Iterator<Item = usize> {
    (0..count)
        .flat_map(move |far| [aim.checked_sub(far), (far > 0).then_some(aim + far)])
        .flatten()
        .filter(move |index| *index < count)
}
/// All places, spread out: soon there is a picture not far from any place.
fn spread(count: usize) -> impl Iterator<Item = usize> {
    let bits = count.next_power_of_two().trailing_zeros().max(1);
    (0..1_usize << bits)
        .map(move |place| place.reverse_bits() >> (usize::BITS - bits))
        .filter(move |index| *index < count)
}
/// The place to work on. None: nothing to do until something changes.
fn next(state: &State, ahead: bool, failures: u32) -> Option<usize> {
    let count = state.cells.len();
    let missing = |index: &usize| matches!(state.cells[*index], Cell::Missing);
    let tired = failures >= FAILURES;
    match state.aim {
        Some(aim) => {
            let most = if tired { 1 } else { count };
            around(aim, count).take(most).find(missing)
        }
        None if ahead && !tired => spread(count).find(missing),
        None => None,
    }
}

fn fill(shared: &Shared, source: &SourceIdentity, ordinal: u32, plan: &TimelinePlan, ahead: bool) {
    if source.check_fresh().is_err() {
        return;
    }
    let mut graph: Option<Graph> = None;
    let mut failures = 0;
    let mut proven = false;
    let mut last = Duration::ZERO;
    loop {
        let index = {
            let mut state = shared.lock();
            // Nobody looks yet: the film itself goes first, so take at most half of the time.
            if state.aim.is_none() && !state.closing {
                let wait = shared.changed.wait_timeout(state, last);
                state = wait.unwrap_or_else(|e| e.into_inner()).0;
            }
            // The decoder goes when all pictures are there.
            let done = !(state.cells.iter()).any(|cell| matches!(cell, Cell::Missing));
            if state.closing || done || (failures >= FAILURES && !proven) {
                return;
            }
            let Some(index) = next(&state, ahead, failures) else {
                let wait = shared.changed.wait_timeout(state, REST);
                let (state, rested) = wait.unwrap_or_else(|e| e.into_inner());
                drop(state);
                if rested.timed_out() {
                    graph = None;
                }
                continue;
            };
            index
        };
        let started = Instant::now();
        let used = graph.is_some();
        let spec = (plan.target(index as u16))
            .and_then(|target| ThumbnailSpec::new(ordinal, target, WIDTH, HEIGHT).ok());
        let mut made = None;
        if let Some(spec) = spec {
            let mut one = || {
                one(
                    shared,
                    source,
                    &spec,
                    plan,
                    proven.then_some(index),
                    &mut graph,
                )
            };
            made = one();
            // A decoder that has read to the end refuses the next jump. A new one does not.
            if made.is_none() && used && started.elapsed() < LESS_PATIENCE && !shared.lock().closing
            {
                made = one();
            }
        }
        last = started.elapsed();
        let mut state = shared.lock();
        state.cells[index] = match made {
            Some(pixels) => {
                failures = 0;
                proven = true;
                Cell::Made(Arc::new(RgbImage {
                    width: WIDTH,
                    height: HEIGHT,
                    pixels,
                }))
            }
            None => {
                failures += 1;
                Cell::Failed
            }
        };
    }
}
/// `place`: given up early if the pointer is at another one.
fn one(
    shared: &Shared,
    source: &SourceIdentity,
    spec: &ThumbnailSpec,
    plan: &TimelinePlan,
    place: Option<usize>,
    graph: &mut Option<Graph>,
) -> Option<Vec<u8>> {
    let started = Instant::now();
    let mut patience = PATIENCE;
    while started.elapsed() < patience {
        let step = match graph {
            Some(graph) => graph.poll_rgb(spec),
            // Nothing yet if the one of another film is still open.
            None => Graph::try_build_strip(source, spec, plan.interval_ns()).map(|new| {
                *graph = new;
                None
            }),
        };
        match step {
            Ok(Some(pixels)) => return Some(pixels),
            Ok(None) => {}
            Err(_) => break,
        }
        let state = shared.lock();
        if state.closing {
            break;
        }
        let elsewhere = place.is_some() && state.aim.is_some() && state.aim != place;
        patience = if elsewhere { LESS_PATIENCE } else { PATIENCE };
        // Woken when the pointer moves or the film closes, so this is only a short sleep.
        let _ = shared.changed.wait_timeout(state, Duration::from_millis(2));
    }
    let rough = graph.as_mut().and_then(Graph::take_rough);
    *graph = None;
    rough
}
