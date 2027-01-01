#![forbid(unsafe_code)]
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct VideoRateSnapshot {
    pub fps: f64,
    pub paused: bool,
    pub warming_up: bool,
    pub updates: u64,
}
#[derive(Clone, Copy, Default)]
struct Bucket {
    millisecond: u64,
    updates: u64,
}
/// Fixed 1000 one-millisecond buckets: approximately one second of monotonic
/// wall time, independent of media timestamps and UI timer/redraw frequency.
pub struct VideoUpdateRate {
    started: Instant,
    paused: bool,
    updates: u64,
    buckets: [Bucket; 1000],
}
impl VideoUpdateRate {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            paused: true,
            updates: 0,
            buckets: [Bucket::default(); 1000],
        }
    }
    pub fn set_paused(&mut self, paused: bool, now: Instant) {
        if self.paused != paused {
            self.paused = paused;
            self.reset_window(now);
        }
    }
    /// Seek/restart resets the rate only. Counts remain cumulative for this clip.
    pub fn reset_window(&mut self, now: Instant) {
        self.started = now;
        self.buckets.fill(Bucket::default());
    }
    /// Called only after an actual playing video image has been applied to Slint.
    pub fn record_update(&mut self, now: Instant) {
        if self.paused {
            return;
        }
        let millisecond = self.elapsed(now).as_millis() as u64;
        let bucket = &mut self.buckets[millisecond as usize % 1000];
        if bucket.millisecond != millisecond {
            *bucket = Bucket {
                millisecond,
                updates: 0,
            };
        }
        bucket.updates = bucket.updates.saturating_add(1);
        self.updates = self.updates.saturating_add(1);
    }
    fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }
    pub fn snapshot(&self, now: Instant) -> VideoRateSnapshot {
        let elapsed = self.elapsed(now);
        let millisecond = elapsed.as_millis() as u64;
        let count: u64 = self
            .buckets
            .iter()
            .filter(|bucket| {
                bucket.millisecond <= millisecond && millisecond - bucket.millisecond < 1000
            })
            .map(|bucket| bucket.updates)
            .sum();
        let warming_up = !self.paused && elapsed < Duration::from_millis(250);
        VideoRateSnapshot {
            fps: if self.paused || warming_up {
                0.0
            } else {
                count as f64 / elapsed.as_secs_f64().min(1.0)
            },
            paused: self.paused,
            warming_up,
            updates: self.updates,
        }
    }
}
#[derive(Default)]
pub struct CumulativeCounter {
    previous: Option<u64>,
    total: u64,
}
impl CumulativeCounter {
    /// A native decrease starts a new epoch. Missing readings remain unknown;
    /// preserve the previous reading so recovery does not count it twice.
    pub fn observe(&mut self, raw: Option<u64>) -> Option<u64> {
        let raw = raw?;
        let delta = self
            .previous
            .filter(|previous| *previous <= raw)
            .map_or(raw, |previous| raw - previous);
        self.total = self.total.saturating_add(delta);
        self.previous = Some(raw);
        Some(self.total)
    }
}
