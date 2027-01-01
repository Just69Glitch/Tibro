//! Dependency-free, fail-closed traversal decisions; native validation precedes selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Interval {
    pub(crate) start: u64,
    pub(crate) duration: u64,
    pub(crate) end: u64,
}
impl Interval {
    pub(crate) fn checked(start: u64, duration: u64) -> Option<Self> {
        if duration == 0 {
            return None;
        }
        Some(Self {
            start,
            duration,
            end: start.checked_add(duration)?,
        })
    }
    pub(crate) fn covers(self, target: u64) -> bool {
        self.start <= target && target < self.end
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Discard,
    Duplicate,
    Cell,
}
pub(crate) struct Selector {
    previous: Interval,
    handoff_pending: bool,
}
impl Selector {
    pub(crate) fn new(first: Interval) -> Self {
        Self {
            previous: first,
            handoff_pending: true,
        }
    }
    pub(crate) fn select(
        &mut self,
        interval: Interval,
        target: u64,
        discont: bool,
        same_buffer: bool,
    ) -> Result<Selection, &'static str> {
        let handoff = std::mem::replace(&mut self.handoff_pending, false);
        if handoff && same_buffer && interval == self.previous {
            return Ok(Selection::Duplicate);
        }
        if discont {
            return Err("thumbnail forward discontinuity");
        }
        if interval.start <= self.previous.start {
            return Err("thumbnail forward timestamp did not advance");
        }
        if interval.start > target {
            return Err("thumbnail forward target gap");
        }
        self.previous = interval;
        Ok(if interval.end <= target {
            Selection::Discard
        } else {
            Selection::Cell
        })
    }
}
#[derive(Default, Debug)]
pub(crate) struct Epoch {
    armed: bool,
    poisoned: bool,
    eos: bool,
}
impl Epoch {
    pub(crate) fn segment(&mut self, expected: bool) {
        if self.armed {
            self.poisoned = true;
        } else if expected && !self.poisoned {
            self.armed = true;
        }
    }
    pub(crate) fn eos(&mut self) {
        if self.valid() {
            self.eos = true;
        }
    }
    pub(crate) fn valid(&self) -> bool {
        self.armed && !self.poisoned
    }
    pub(crate) fn poisoned(&self) -> bool {
        self.poisoned
    }
    pub(crate) fn exhausted(&self, sample_available: bool) -> bool {
        self.valid() && self.eos && !sample_available
    }
    pub(crate) fn exhausted_after_empty_pull(&self, eos_before_pull: bool) -> bool {
        eos_before_pull && self.exhausted(false)
    }
}
pub(crate) fn targets_valid(targets: &[u64], duration: u64) -> bool {
    !targets.is_empty()
        && targets.len() <= 48
        && targets.iter().all(|target| *target < duration)
        && targets.windows(2).all(|pair| pair[0] < pair[1])
}
