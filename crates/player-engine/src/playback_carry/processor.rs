use super::{Frame, HOP, dsp, timeline::Timeline};
use std::collections::VecDeque;
mod alignment;

const STRIDE: usize = 4 * HOP;
pub(crate) const HISTORY: usize = 3 * HOP;
const LOOKAHEAD: usize = STRIDE + HISTORY;
const RETAIN: usize = LOOKAHEAD + HISTORY;

#[derive(Clone)]
pub struct Processor {
    input: VecDeque<Frame>,
    base: usize,
    pub next: usize,
    pub output: usize,
    tail: Vec<Frame>,
    clock: Timeline,
}
impl Processor {
    pub fn new(rate: f64) -> Result<Self, &'static str> {
        Ok(Self {
            input: VecDeque::with_capacity(RETAIN),
            base: 0,
            next: 0,
            output: 0,
            tail: Vec::with_capacity(HOP),
            clock: Timeline::new(rate)?,
        })
    }
    /// Called only when the two media branches have authorized the same source point.
    pub fn set_rate(&mut self, at: usize, rate: f64) -> Result<(), &'static str> {
        if at > self.next.saturating_add(LOOKAHEAD) {
            return Err("rate outside retained scheduling horizon");
        }
        // Keep the predicted tail. Fading out of it is what joins the old speed
        // to the new one. Without it every speed step is a hard cut in the sound.
        self.clock.retarget(at, rate, self.next)
    }
    /// The sound up to `boundary` came from elsewhere and `next` is how it would have
    /// gone on. Use that as the tail, so this join is blended like any other.
    pub fn continue_from(&mut self, boundary: usize, next: &[Frame]) {
        if next.is_empty() {
            return;
        }
        self.tail.truncate(boundary.saturating_sub(self.output));
        let room = HOP.saturating_sub(self.tail.len());
        self.tail.extend(next.iter().take(room));
    }
    pub fn fractional_output(&self, at: usize, part: u32) -> usize {
        self.clock.fractional_frame(at, part)
    }
    // Preview the same two Q48 knots used by set_fractional_rate.
    // No predicted overlap, source position or sink receipt changes here.
    pub fn projects_output(
        &self,
        at: usize,
        part: u32,
        rate: f64,
        end: usize,
    ) -> Result<bool, &'static str> {
        if at < self.next || end <= at {
            return Err("invalid proposed source interval");
        }
        let before = self.clock.fractional_frame(at, part);
        let mut trial = self.clock.clone();
        trial.retarget_fractional(at, part, rate, at)?;
        Ok(trial.frame(end) > before)
    }
    pub fn set_fractional_rate(
        &mut self,
        at: usize,
        part: u32,
        rate: f64,
    ) -> Result<(), &'static str> {
        if part == 0 {
            return self.set_rate(at, rate);
        }
        if at < self.next || at > self.next.saturating_add(LOOKAHEAD) {
            return Err("fractional rate outside retained source");
        }
        self.clock.retarget_fractional(at, part, rate, self.next)
    }
    /// Commit only the requested source interval. Its trailing samples remain
    /// available as real analysis context for the next rate boundary.
    pub fn render_through(
        &mut self,
        end: usize,
        dry_start: usize,
        dry: &[Frame],
        out: &mut impl FnMut(Frame),
    ) -> Result<(), &'static str> {
        self.render_source(end, dry_start, dry, false, out)
    }
    /// Only an observed native EOS permits the last samples to be rendered
    /// with their shorter, genuine analysis context.
    pub fn render_source(
        &mut self,
        end: usize,
        dry_start: usize,
        dry: &[Frame],
        eos: bool,
        out: &mut impl FnMut(Frame),
    ) -> Result<(), &'static str> {
        if end < self.next || end > self.next.saturating_add(48_000) {
            return Err("invalid source interval");
        }
        if end == self.next {
            return Ok(());
        }
        let available_end = dry_start
            .checked_add(dry.len())
            .ok_or("dry interval overflow")?;
        let needed_end = end
            .checked_add(if eos { 0 } else { HISTORY })
            .ok_or("source interval overflow")?;
        if self.base + self.input.len() < dry_start || needed_end > available_end {
            return Err("missing original mixed audio context");
        }
        while self.next < end {
            let n = STRIDE.min(end - self.next);
            let have = self.base + self.input.len();
            let need = (self.next + n + HISTORY).min(available_end);
            if need > have {
                self.input.extend(&dry[have - dry_start..need - dry_start]);
            }
            self.emit(n, out);
        }
        Ok(())
    }
    fn emit(&mut self, n: usize, out: &mut impl FnMut(Frame)) {
        let tile = self.input.make_contiguous();
        let unity = self.clock.unity(self.base, self.base + tile.len());
        let origin = self.clock.frame(self.base);
        let begin = self.clock.frame(self.next) - origin;
        let end = self.clock.frame(self.next + n) - origin;
        let limit = self.clock.frame(self.base + tile.len()) - origin;
        let predicted_end = (end + HOP).min(limit);
        // Line up with the tail at every speed and across a speed step. A blend
        // that is out of phase cancels the sound. At a protected attack the
        // source wins.
        let margin = if self.tail.len() == HOP {
            (HOP / 2).min(begin).min(limit - predicted_end)
        } else {
            0
        };
        let mut levels = dsp::Levels::default();
        let (mut image, attacks) = dsp::render_range(
            tile,
            self.base,
            &self.clock,
            begin - margin..predicted_end + margin,
            predicted_end < limit,
            &mut levels,
        );
        // Align the continuous signal only. Restore steps at their mapped
        // source positions after the stereo overlap, including the prediction.
        levels.adjust(&mut self.tail, begin, -1.);
        let start = if attacks.is_empty() && predicted_end - begin >= self.tail.len() {
            alignment::choose(&self.tail, &image, margin)
        } else {
            margin
        };
        let wet = &mut image[start..start + predicted_end - begin];
        let released = end - begin;
        // The old and the new speed put an attack at different places. End the fade just
        // before the first of the two, or it would sound twice. Noise can look like an attack
        // too, so only do it for one that is sharper than the short fade itself.
        let attack = attacks.iter().filter(|&at| self.base + at >= self.next);
        let fade = attack
            .filter_map(|&at| {
                let old = self.clock.unchanged(self.next, self.base + at - self.next);
                let new = self.clock.frame(self.base + at) - self.clock.frame(self.next);
                let end = new.min(old).saturating_sub(2);
                let (a, b) = (self.tail.get(end)?, wet.get(end)?);
                let jump = (a[0] - b[0]).abs().max((a[1] - b[1]).abs()) / end.max(1) as f32;
                (old.abs_diff(new) > 2 && dsp::curvature(tile, at) > jump).then_some(end)
            })
            .min()
            .map_or(self.tail.len(), |at| at.min(self.tail.len()));
        // Carry an unfinished fade across short packet boundaries using the
        // existing prediction, without retaining extra PCM or moving the clock.
        for (i, (frame, &old)) in wet.iter_mut().zip(&self.tail[..fade]).enumerate() {
            if !unity || old != *frame {
                *frame = dsp::mix(old, *frame, dsp::rise(i, fade));
            }
        }
        levels.adjust(wet, begin, 1.);
        for &frame in &wet[..released] {
            out(frame);
        }
        self.tail.clear();
        self.tail.extend_from_slice(&wet[released..]);
        self.next += n;
        self.output += end - begin;
        let discard = self.next.saturating_sub(HISTORY) - self.base;
        self.input.drain(..discard);
        self.base += discard;
        self.clock.discard_history(self.base);
    }
}
