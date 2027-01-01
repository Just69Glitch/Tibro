use std::collections::VecDeque;

const UNIT: u128 = 1 << 48;
const MAX_KNOTS: usize = 128;

#[derive(Clone, Copy)]
struct Knot {
    source: usize,
    output_q48: u128,
    step: u64,
}

/// Native segments express media seconds per sink second. Keep the integral
/// of its reciprocal across requests; never round each new segment in isolation.
#[derive(Clone)]
pub struct Timeline(VecDeque<Knot>);
impl Timeline {
    fn step(rate: f64) -> Result<u64, &'static str> {
        if !rate.is_finite() || !(0.1..=2.0).contains(&rate) {
            return Err("unsupported rate");
        }
        Ok((UNIT as f64 / rate).round() as u64)
    }
    pub fn new(rate: f64) -> Result<Self, &'static str> {
        Ok(Self(VecDeque::from([Knot {
            source: 0,
            output_q48: 0,
            step: Self::step(rate)?,
        }])))
    }
    fn active(&self, source: usize) -> Knot {
        *self
            .0
            .iter()
            .rev()
            .find(|k| k.source <= source)
            .expect("retained source time")
    }
    fn precise(&self, source: usize) -> u128 {
        let knot = self.active(source);
        knot.output_q48 + (source - knot.source) as u128 * u128::from(knot.step)
    }
    /// How long `span` source frames from `at` on would last at the speed before `at`.
    pub(super) fn unchanged(&self, at: usize, span: usize) -> usize {
        let step = u128::from(self.active(at.saturating_sub(1)).step);
        ((span as u128 * step + UNIT / 2) / UNIT) as usize
    }
    pub fn frame(&self, source: usize) -> usize {
        usize::try_from((self.precise(source) + UNIT / 2) / UNIT)
            .expect("representable audio duration")
    }
    pub fn fractional_frame(&self, whole: usize, billionths: u32) -> usize {
        let fraction = u128::from(billionths) * u128::from(self.active(whole).step) / 1_000_000_000;
        usize::try_from((self.precise(whole) + fraction + UNIT / 2) / UNIT)
            .expect("representable audio duration")
    }
    pub fn retarget_fractional(
        &mut self,
        at: usize,
        part: u32,
        rate: f64,
        first: usize,
    ) -> Result<(), &'static str> {
        let new = Self::step(rate)?;
        if part == 0 {
            return self.retarget_step(at, new, first);
        }
        if part >= 1_000_000_000 {
            return Err("source fraction outside one input sample");
        }
        let part = u128::from(part);
        let old = u128::from(self.active(at).step);
        let integral =
            (part * old + (1_000_000_000 - part) * u128::from(new) + 500_000_000) / 1_000_000_000;
        self.retarget_step(at, integral as u64, first)?;
        self.retarget_step(
            at.checked_add(1).ok_or("source index overflow")?,
            new,
            first,
        )
    }
    pub fn retarget(
        &mut self,
        at: usize,
        rate: f64,
        first_uncommitted: usize,
    ) -> Result<(), &'static str> {
        self.retarget_step(at, Self::step(rate)?, first_uncommitted)
    }
    fn retarget_step(
        &mut self,
        at: usize,
        step: u64,
        first_uncommitted: usize,
    ) -> Result<(), &'static str> {
        if at < first_uncommitted {
            return Err("audio already emitted");
        }
        let retained = self.0.partition_point(|k| k.source < at);
        let same = retained > 0 && self.0[retained - 1].step == step;
        if !same && retained >= MAX_KNOTS {
            return Err("pending rate limit");
        }
        let origin = self.precise(at);
        self.0.truncate(retained);
        if !same {
            self.0.push_back(Knot {
                source: at,
                output_q48: origin,
                step,
            });
        }
        Ok(())
    }
    pub fn discard_history(&mut self, base: usize) {
        while self.0.get(1).is_some_and(|k| k.source <= base) {
            self.0.pop_front();
        }
    }
    pub(super) fn uniform(&self, lo: usize, hi: usize) -> bool {
        !self.0.iter().any(|k| k.source > lo && k.source < hi)
    }
    pub fn unity(&self, lo: usize, hi: usize) -> bool {
        self.active(lo).step == UNIT as u64 && self.uniform(lo, hi)
    }
    /// Map the reference WSOLA search center through every applied rate in
    /// the gap. Grain overlap and both stereo channels keep one search offset.
    pub fn search_center(
        &self,
        source: usize,
        length: usize,
        t: usize,
        span: usize,
        limit: usize,
    ) -> usize {
        if span == 0 {
            return 0;
        }
        if self.uniform(source, source + length) {
            return t.min(span) * limit / span;
        }
        let start = self.precise(source);
        let stop = self.precise(source + length);
        let wanted = start + (stop - start) * t.min(span) as u128 / span as u128;
        let knot = self
            .0
            .iter()
            .rev()
            .find(|k| k.output_q48 <= wanted)
            .unwrap();
        let delta = wanted - knot.output_q48;
        let step = u128::from(knot.step);
        let offset = (knot.source as u128 + delta / step) * UNIT + delta % step * UNIT / step;
        (((offset.saturating_sub((source as u128) * UNIT)) * limit as u128)
            / (length as u128 * UNIT)) as usize
    }
}
