//! Time stretch that keeps the pitch: WSOLA (waveform-similarity overlap-add).
//!
//! The output is made of grains two hops long, overlapped by one hop with a raised-cosine window
//! (the falling half of one grain plus the rising half of the next always sums to one). Grain `k`
//! is read from the input near its nominal position (where the speed puts output hop `k`), shifted
//! by at most the tolerance to the position whose first hop best matches the previous grain's
//! natural continuation: the input that would have followed that grain at speed 1. The two halves
//! that are crossfaded are then in phase, so a steady tone keeps its level and its pitch.
//!
//! [`Wsola`] holds the sizes and the window; the caller keeps the chain of grain positions (each
//! one follows from the one before, see [`Wsola::align`]) and reads the input however it is
//! stored. Nothing here allocates per call or keeps state between calls.

/// WSOLA sizes and window for one sample rate.
#[derive(Clone, Debug)]
pub struct Wsola {
    full: bool,
    hop: usize,
    tolerance: usize,
    /// The window's rising half, `hop` samples; the falling half is `1 - rise`.
    rise: Vec<f32>,
}

impl Wsola {
    /// Sizes for `sample_rate`: 15 ms hops (30 ms grains) and an 8 ms search either side, which
    /// covers a period of every pitch above 62 Hz.
    pub fn new(sample_rate: u32) -> Self {
        let sr = f64::from(sample_rate.clamp(1_000, 768_000));
        let hop = ((sr * 0.015).round() as usize).max(16);
        let tolerance = ((sr * 0.008).round() as usize).max(4);
        let rise = (0..hop)
            .map(|t| {
                let s = (std::f64::consts::FRAC_PI_2 * (t as f64 + 0.5) / hop as f64).sin();
                (s * s) as f32
            })
            .collect();
        Wsola {
            full: false,
            hop,
            tolerance,
            rise,
        }
    }

    // The carry renderer consumes two hops at the chosen offset. Keep
    // the full guide for the reference window even at the very end.
    pub(super) fn complete_grains(sample_rate: u32) -> Self {
        Self {
            full: true,
            ..Self::new(sample_rate)
        }
    }

    /// Output samples between grains (half a grain).
    pub fn hop(&self) -> usize {
        self.hop
    }

    /// Where to read the next grain: the position within the tolerance of `nominal` whose first
    /// hop of `guide` best matches the hop at `continuation` (the previous grain's position plus
    /// one hop). Positions index `guide` (a mono mix of the input); candidates whose hop would
    /// leave it are skipped, and `nominal` is returned when there is nothing to match (the
    /// continuation is outside `guide`, or silent). Ties go to the candidate closest to `nominal`.
    pub fn align(&self, guide: &[f32], continuation: i64, nominal: i64) -> i64 {
        self.align_grouped(guide, continuation, nominal)
    }

    // Eight independent accumulators. Each lane visits the same ordered
    // f32 inputs as the reference, widening before multiplies and adding
    // in f64. No reassociation, partial sums, FMA, or architecture intrinsics.
    fn coarse_eight(template: &[f32], guide: &[f32], start: i64) -> Option<[f64; 8]> {
        let start = usize::try_from(start).ok()?;
        let block = guide.get(start..start.checked_add(template.len().checked_add(14)?)?)?;
        let mut xy = [0.0f64; 8];
        let mut yy = [0.0f64; 8];
        for (&sample, row) in template.iter().zip(block.windows(15)).step_by(2) {
            let x = f64::from(sample);
            macro_rules! lane {
                ($index:literal) => {{
                    let y = f64::from(row[2 * $index]);
                    xy[$index] += x * y;
                    yy[$index] += y * y;
                }};
            }
            lane!(0);
            lane!(1);
            lane!(2);
            lane!(3);
            lane!(4);
            lane!(5);
            lane!(6);
            lane!(7);
        }
        Some(std::array::from_fn(|i| {
            if yy[i] > 1e-18 {
                xy[i] / yy[i].sqrt()
            } else {
                0.0
            }
        }))
    }

    pub(super) fn align_scalar(&self, guide: &[f32], continuation: i64, nominal: i64) -> i64 {
        let h = self.hop;
        let len = guide.len() as i64;
        let window = |p: i64| -> Option<&[f32]> {
            if p < 0 || p.checked_add(h as i64)? > len {
                return None;
            }
            guide.get(p as usize..p as usize + h)
        };
        let Some(template) = window(continuation) else {
            return nominal;
        };
        if template.iter().all(|x| x.abs() < 1e-9) {
            return nominal;
        }
        // normalized cross-correlation (the template's own energy is the same for every candidate)
        let score = |p: i64, step: usize| -> Option<f64> {
            if self.full && p.checked_add(2 * h as i64)? > len {
                return None;
            }
            let cand = window(p)?;
            let (mut xy, mut yy) = (0.0f64, 0.0f64);
            // Both slices come from window() and have exactly one hop.
            // Preserve the scalar sample order in both search passes.
            let mut i = 0;
            while i < h {
                let x = f64::from(template[i]);
                let y = f64::from(cand[i]);
                xy += x * y;
                yy += y * y;
                i += step;
            }
            Some(if yy > 1e-18 { xy / yy.sqrt() } else { 0.0 })
        };
        let tol = self.tolerance as i64;
        // coarse pass on every other offset and sample, nearest offsets first so ties keep them;
        // then the neighbours of the best at full resolution
        let consider = |d: i64, step: usize, best: &mut Option<(i64, f64)>| {
            if let Some(s) = score(nominal.saturating_add(d), step)
                && best.is_none_or(|(_, b)| s > b)
            {
                *best = Some((d, s));
            }
        };
        let mut best = None;
        let mut d = 0;
        while d <= tol {
            consider(d, 2, &mut best);
            if d > 0 {
                consider(-d, 2, &mut best);
            }
            d += 2;
        }
        let Some((coarse, _)) = best else {
            return nominal;
        };
        let mut fine = None;
        for d in [coarse, coarse - 1, coarse + 1] {
            if d.abs() <= tol {
                consider(d, 1, &mut fine);
            }
        }
        nominal.saturating_add(fine.map_or(coarse, |(d, _)| d))
    }

    fn align_grouped(&self, guide: &[f32], continuation: i64, nominal: i64) -> i64 {
        let h = self.hop;
        let len = guide.len() as i64;
        let window = |p: i64| -> Option<&[f32]> {
            if p < 0 || p.checked_add(h as i64)? > len {
                return None;
            }
            guide.get(p as usize..p as usize + h)
        };
        let Some(template) = window(continuation) else {
            return nominal;
        };
        if template.iter().all(|x| x.abs() < 1e-9) {
            return nominal;
        }
        // normalized cross-correlation (the template's own energy is the same for every candidate)
        let score = |p: i64, step: usize| -> Option<f64> {
            if self.full && p.checked_add(2 * h as i64)? > len {
                return None;
            }
            let cand = window(p)?;
            let (mut xy, mut yy) = (0.0f64, 0.0f64);
            for (x, y) in template.iter().zip(cand).step_by(step) {
                xy += f64::from(*x) * f64::from(*y);
                yy += f64::from(*y) * f64::from(*y);
            }
            Some(if yy > 1e-18 { xy / yy.sqrt() } else { 0.0 })
        };
        let tol = self.tolerance as i64;
        // coarse pass on every other offset and sample, nearest offsets first so ties keep them;
        // then the neighbours of the best at full resolution
        let consider = |d: i64, step: usize, best: &mut Option<(i64, f64)>| {
            if let Some(s) = score(nominal.saturating_add(d), step)
                && best.is_none_or(|(_, b)| s > b)
            {
                *best = Some((d, s));
            }
        };
        let mut best = None;
        let candidates = if self.full {
            &guide[..guide.len().saturating_sub(h)]
        } else {
            guide
        };
        consider(0, 2, &mut best);
        let mut d = 2;
        while d + 14 <= tol {
            let positive = Self::coarse_eight(template, candidates, nominal.saturating_add(d));
            let negative = Self::coarse_eight(template, candidates, nominal.saturating_sub(d + 14));
            // Commit exactly +2,-2,+4,-4,... even when a vector crosses an edge.
            for lane in 0..8 {
                let offset = d + 2 * lane as i64;
                if let Some(batch) = &positive {
                    let s = batch[lane];
                    if best.is_none_or(|(_, b)| s > b) {
                        best = Some((offset, s));
                    }
                } else {
                    consider(offset, 2, &mut best);
                }
                if let Some(batch) = &negative {
                    let s = batch[7 - lane];
                    if best.is_none_or(|(_, b)| s > b) {
                        best = Some((-offset, s));
                    }
                } else {
                    consider(-offset, 2, &mut best);
                }
            }
            d += 16;
        }
        while d <= tol {
            consider(d, 2, &mut best);
            consider(-d, 2, &mut best);
            d += 2;
        }
        let Some((coarse, _)) = best else {
            return nominal;
        };
        let mut fine = None;
        for d in [coarse, coarse - 1, coarse + 1] {
            if d.abs() <= tol {
                consider(d, 1, &mut fine);
            }
        }
        nominal.saturating_add(fine.map_or(coarse, |(d, _)| d))
    }

    /// The window's weight for the next grain at sample `t` of a hop (the previous grain gets one
    /// minus this).
    pub fn rise(&self, t: usize) -> f32 {
        self.rise.get(t).copied().unwrap_or(1.0)
    }
}
