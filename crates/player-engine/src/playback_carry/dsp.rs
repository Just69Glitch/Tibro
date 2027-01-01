//! Local analysis/synthesis for a bounded stereo input tile.
use super::{Frame, HOP, stretch::Wsola, timeline::Timeline};
use std::ops::Range;

pub fn rise(index: usize, len: usize) -> f32 {
    let phase = std::f64::consts::FRAC_PI_2 * (index as f64 + 0.5) / len as f64;
    phase.sin().powi(2) as f32
}

pub fn mix(a: Frame, b: Frame, gain: f32) -> Frame {
    std::array::from_fn(|i| (1.0 - gain) * a[i] + gain * b[i])
}

pub(super) fn curvature(input: &[Frame], at: usize) -> f32 {
    let Some(first) = at.checked_sub(2) else {
        return 0.0;
    };
    let component = |ch: usize| (input[at][ch] - 2.0 * input[at - 1][ch] + input[first][ch]).abs();
    component(0).max(component(1))
}

// Identify oscillation in at least one original channel. A constant, monotonic
// ramp or isolated step cannot establish two complete repeating cycles.
fn oscillates(samples: &[Frame]) -> bool {
    for channel in 0..2 {
        let peak = samples.iter().map(|v| v[channel].abs()).fold(0.0, f32::max);
        let epsilon = 8.0 * f32::EPSILON * peak;
        let (mut direction, mut rises, mut falls) = (0i8, 0u8, 0u8);
        for pair in samples.windows(2) {
            let change = pair[1][channel] - pair[0][channel];
            let next = if change > epsilon {
                1
            } else if change < -epsilon {
                -1
            } else {
                continue;
            };
            if direction != 0 && next != direction {
                if next > 0 {
                    rises += 1;
                } else {
                    falls += 1;
                }
                if rises >= 2 && falls >= 2 {
                    return true;
                }
            }
            direction = next;
        }
    }
    false
}

#[derive(Clone, Copy)]
struct Window {
    start: usize,
    end: usize,
    sparse: [f64; 2],
    dense: [f64; 2],
}

fn window(input: &[Frame], center: usize, width: usize) -> Option<Window> {
    let start = center.checked_sub(width / 2)?;
    let end = start + width;
    let samples = input.get(start..end)?;
    let energy = |step| {
        let mut power = [0.0; 2];
        for sample in samples.iter().step_by(step) {
            for c in 0..2 {
                power[c] += f64::from(sample[c]).powi(2);
            }
        }
        power.map(|e| e * 0.01)
    };
    Some(Window {
        start,
        end,
        sparse: energy(8),
        dense: energy(1),
    })
}

// A shorter period must not overlap its predecessor. Preserve the original
// cap and require at least 16 observations even in the sparse precheck.
pub(super) fn recurrent(input: &[Frame], center: usize) -> bool {
    recurrence(input, center, true)
}

fn recurrence(input: &[Frame], center: usize, filter: bool) -> bool {
    let max_width = HOP / 2;
    // Each stride-eight comparison samples one residue class. A sum over
    // its enclosing region is an upper bound because the same nonnegative
    // terms appear in the same order. Only reject here; keep the exact gates.
    let mut upper = [[0.0_f64; 2]; 8];
    if filter {
        let left = center.saturating_sub(max_width / 2);
        let right = (center + max_width.div_ceil(2)).min(input.len());
        for (i, s) in input[left..right].iter().enumerate() {
            let acc = &mut upper[(left + i) % 8];
            acc[0] += f64::from(s[0]).powi(2);
            acc[1] += f64::from(s[1]).powi(2);
        }
        for row in &mut upper {
            row[0] *= 0.01;
            row[1] *= 0.01;
        }
    }

    let mut previous_width = 0;
    let mut current = None;
    'period: for lag in (16 * 8)..=(2 * HOP).min(center / 2) {
        let width = lag.min(max_width);

        if filter && width < max_width {
            let start = center - width / 2;
            if start < 2 * lag || start + width > input.len() {
                break;
            }
            let bound = upper[start % 8];
            let mut error = [0.0; 2];
            // This prefix of the first comparison is also a lower bound
            // on its full error. A tie is always passed to the old code.
            for step in 0..8 {
                let i = start + 8 * step;
                let a = f64::from(input[i][0]) - f64::from(input[i - lag][0]);
                let b = f64::from(input[i][1]) - f64::from(input[i - lag][1]);
                error[0] += a * a;
                error[1] += b * b;
                if error[0] > bound[0] || error[1] > bound[1] {
                    continue 'period;
                }
            }
        }
        if width != previous_width {
            current = window(input, center, width);
            previous_width = width;
        }
        let Some(w) = current else { continue };
        if w.start < 2 * lag {
            break;
        }
        let matches = |step, bound: [f64; 2]| {
            let mut error = [[0.0; 2]; 2];
            for i in (w.start..w.end).step_by(step) {
                for (j, old) in [i - lag, i - 2 * lag].into_iter().enumerate() {
                    for c in 0..2 {
                        let delta = f64::from(input[i][c]) - f64::from(input[old][c]);
                        error[j][c] += delta * delta;
                        if error[j][c] > bound[c] {
                            return false;
                        }
                    }
                }
            }
            true
        };
        if matches(8, w.sparse)
            && matches(1, w.dense)
            && oscillates(&input[w.start - 2 * lag..w.end])
        {
            return true;
        }
    }
    false
}

// Every beat of the vocal cords is sharp too, but one like it came just before. Pinned to its
// place it would be pulled away from the next one, and a slowed voice sounds like a robot.
fn sudden(input: &[Frame], base: usize, at: usize) -> bool {
    // Too little is left before it to tell, and it has been played already.
    if base > 0 && at < HOP {
        return false;
    }
    let peak = curvature(input, at);
    // Down to 67 Hz the beat before is in here. Looking back further would blur a fast drum
    // roll. The last 1.5 ms can be the rise of this one.
    (at.saturating_sub(HOP)..at.saturating_sub(HOP / 10)).all(|i| 2.0 * curvature(input, i) < peak)
}

fn local_attacks(input: &[Frame], base: usize) -> (Vec<usize>, usize) {
    let mut peaks = Vec::new();
    for start in (0..input.len()).step_by(HOP) {
        let values: Vec<_> = (start..(start + HOP).min(input.len()))
            .map(|i| curvature(input, i))
            .collect();
        // Only the two order statistics and the maximum are needed. Keep
        // values in source order to preserve the first peak in a tie.
        let mut ranked = values.clone();
        let lo = ranked.len() / 4;
        let hi = 3 * ranked.len() / 4;
        let (lower, pivot, upper) = ranked.select_nth_unstable_by(hi, f32::total_cmp);
        let high = *pivot;
        let low = if lo == hi {
            high
        } else {
            *lower.select_nth_unstable_by(lo, f32::total_cmp).1
        };
        let fence = high + 3.0 * (high - low);
        let peak = upper.iter().copied().max_by(f32::total_cmp).unwrap_or(high);
        if peak > fence {
            let index = start + values.iter().position(|v| *v == peak).unwrap();
            if sudden(input, base, index) {
                peaks.push((index, peak - fence));
            }
        }
    }
    // Every decision sees only neighboring peaks within one analysis hop.
    let mut isolated: Vec<_> = peaks
        .iter()
        .filter_map(|&(at, level)| {
            let stronger = peaks.iter().any(|&(other, score)| {
                at.abs_diff(other) <= HOP && (score > level || (score == level && other < at))
            });
            (!stronger && at > 0 && at + 1 < input.len()).then_some(at)
        })
        .collect();
    let total = isolated.len();
    isolated.retain(|&at| !recurrent(input, at));
    (isolated, total)
}

fn line(input: &[Frame], out: &mut [Frame], first: usize, output_len: usize) {
    let steps = output_len.saturating_sub(1).max(1);
    let width = input.len().saturating_sub(1);
    for (i, v) in out.iter_mut().enumerate() {
        let scaled = (first + i) * width;
        let idx = scaled / steps;
        *v = mix(
            input[idx],
            input[(idx + 1).min(width)],
            (scaled % steps) as f32 / steps as f32,
        );
    }
}

fn render_gap(
    input: &[Frame],
    out: &mut [Frame],
    first: usize,
    output_len: usize,
    base: usize,
    clock: &Timeline,
    open: bool,
) {
    if out.is_empty() {
        return;
    }
    if input.is_empty() {
        assert!(out.is_empty());
        return;
    }
    let desired = HOP.min(input.len() / 2).min(output_len / 2);
    // The reference correlator's minimum hop is 16 samples. Interpolate only
    // gaps shorter than its minimum valid 32-sample analysis grain.
    if desired < 16 {
        line(input, out, first, output_len);
        return;
    }
    let algorithm = Wsola::complete_grains((desired as f64 / 0.015).round() as u32);
    let hop = algorithm.hop();
    assert_eq!(hop, desired);
    let mut guides = [
        Vec::with_capacity(input.len()),
        Vec::with_capacity(input.len()),
    ];
    for (i, &[l, r]) in input.iter().enumerate() {
        let [pl, pr] = input[i.saturating_sub(1)];
        let (dl, dr) = (l - pl, r - pr);
        guides[0].push(dl + dr);
        guides[1].push(dl - dr);
    }
    let limit = input.len() - 2 * hop;
    let span = output_len - 2 * hop;
    let mut previous = 0;
    let last = first + out.len();
    // Every earlier correlation selects the next grain. Only mixing outside
    // the requested region, and all work after its end, can be skipped safely.
    for k in 0..last.div_ceil(hop) {
        let t = k * hop;
        let nominal = clock.search_center(base, input.len(), t, span, limit);
        let current = if k == 0 {
            0
        } else {
            let continuation = previous + hop;
            let energy = |g: &[f32]| {
                g[continuation..continuation + hop]
                    .iter()
                    .map(|v| f64::from(*v).powi(2))
                    .sum::<f64>()
            };
            let channel = usize::from(energy(&guides[1]) > energy(&guides[0]));
            // Group full-hop, uniform compression and the existing long
            // expansion case. Short or changing gaps keep the scalar path.
            let offset = if output_len >= input.len().saturating_mul(4)
                || (hop == HOP
                    && output_len < input.len()
                    && clock.uniform(base, base + input.len()))
            {
                algorithm.align(&guides[channel], continuation as i64, nominal as i64)
            } else {
                algorithm.align_scalar(&guides[channel], continuation as i64, nominal as i64)
            };
            offset.clamp(0, limit as i64) as usize
        };
        for index in t.max(first)..(t + hop).min(last) {
            let i = index - t;
            let mut frame = if k == 0 {
                input[i]
            } else {
                mix(
                    input[previous + hop + i],
                    input[current + i],
                    algorithm.rise(i),
                )
            };
            // Land exactly on the source where this gap meets something fixed. An open
            // end only marks how much input is here, and forcing it would break the phase.
            if !open && t + i >= output_len - hop {
                let tail = t + i - (output_len - hop);
                frame = mix(frame, input[input.len() - hop + tail], algorithm.rise(tail));
            }
            out[index - first] = frame;
        }
        previous = current;
    }
}

fn intersection(
    out: &mut [Frame],
    start: usize,
    piece: Range<usize>,
) -> Option<(usize, &mut [Frame])> {
    let lo = start.max(piece.start);
    let hi = (start + out.len()).min(piece.end);
    (lo < hi).then(|| (lo - piece.start, &mut out[lo - start..hi - start]))
}

// An isolated step can be a level change rather than a short attack.
// A full hop of data must be available in the tile. Only separate components
// whose nearby samples are stable on both sides. Short pulses need independent
// evidence for both edges. The other component still uses the same stereo grains.
struct Level {
    at: usize,
    delta: Frame,
}

impl Level {
    fn detect(input: &[Frame], peak: usize) -> Option<Self> {
        let jump = |at: usize| {
            [
                input[at][0] - input[at - 1][0],
                input[at][1] - input[at - 1][1],
            ]
        };
        let power = |x: Frame| x[0] * x[0] + x[1] * x[1];
        // Second differences can peak one sample after the edge.
        let at = if peak > 1 && power(jump(peak - 1)) > power(jump(peak)) {
            peak - 1
        } else {
            peak
        };
        if at < 2 || at + 2 > input.len() || input.len() < HOP {
            return None;
        }
        let delta = std::array::from_fn(|c| {
            let step = jump(at)[c];
            let stable = |part: &[Frame], value: f32| {
                part.iter()
                    .all(|f| (f[c] - value).abs() <= step.abs() / 32.)
            };
            if step != 0.
                && stable(&input[at.saturating_sub(HOP / 2)..at], input[at - 1][c])
                && stable(&input[at..(at + HOP / 2).min(input.len())], input[at][c])
            {
                step
            } else {
                0.
            }
        });
        (power(delta) > 0.).then_some(Self { at, delta })
    }
}

#[derive(Default)]
pub(super) struct Levels(Vec<Level>);
impl Levels {
    fn record(&mut self, at: usize, channel: usize, value: f32) {
        if let Some(edge) = self.0.iter_mut().find(|e| e.at == at) {
            edge.delta[channel] = value;
        } else {
            let mut delta = [0.; 2];
            delta[channel] = value;
            self.0.push(Level { at, delta });
        }
    }
    // Nearby edges may share one peak. A one-sample impulse cannot
    // safely shrink at accelerated rates and stays on the attack path.
    fn plateau(input: &[Frame], at: usize, c: usize) -> Option<(usize, usize, f32)> {
        if at < HOP / 2 || at + HOP / 2 > input.len() {
            return None;
        }
        let before = input[at - 1][c];
        let after = input[at][c];
        let delta = after - before;
        if delta == 0. {
            return None;
        }
        let close = |x: f32, y: f32| (x - y).abs() <= delta.abs() / 32.;
        let left = input[..at]
            .iter()
            .rev()
            .take(HOP + 1)
            .take_while(|f| close(f[c], before))
            .count();
        let right = input[at..]
            .iter()
            .take(HOP + 1)
            .take_while(|f| close(f[c], after))
            .count();
        let (first, last, height, base) = if left >= HOP / 2 && (2..=HOP).contains(&right) {
            (at, at + right, delta, before)
        } else if right >= HOP / 2 && (2..=HOP).contains(&left) {
            (at - left, at, -delta, after)
        } else {
            return None;
        };
        if first < HOP / 2
            || last + HOP / 2 > input.len()
            || !input[first - HOP / 2..first]
                .iter()
                .chain(&input[last..last + HOP / 2])
                .all(|f| close(f[c], base))
        {
            return None;
        }
        Some((first, last, height))
    }
    // Only allocate a second tile when there is a level to separate.
    fn residual(
        &mut self,
        input: &[Frame],
        peaks: &[usize],
        visible: impl Fn(usize) -> bool,
    ) -> Option<Vec<Frame>> {
        for &peak in peaks {
            // Require both half-hop windows anywhere the change could
            // reach the render or its alignment margins.
            if let Some(edge) = Level::detect(input, peak)
                && (!visible(edge.at) || (edge.at >= HOP / 2 && edge.at + HOP / 2 <= input.len()))
            {
                for (channel, value) in edge.delta.into_iter().enumerate() {
                    if value != 0. {
                        self.record(edge.at, channel, value);
                    }
                }
            }
            for at in [peak.saturating_sub(1), peak] {
                for c in 0..2 {
                    if let Some((first, last, height)) = Self::plateau(input, at, c) {
                        self.record(first, c, height);
                        self.record(last, c, -height);
                    }
                }
            }
        }
        self.0.sort_unstable_by_key(|edge| edge.at);
        if self.0.is_empty() {
            return None;
        }
        let mut signal = input.to_vec();
        self.adjust(&mut signal, 0, -1.);
        // The time stretcher may place any residual grain on either side of
        // a jump. Reserve headroom for every cumulative level, including zero.
        let mut low = [0f32; 2];
        let mut high = [0f32; 2];
        let mut level = [0f32; 2];
        for change in &self.0 {
            for c in 0..2 {
                level[c] += change.delta[c];
                low[c] = low[c].min(level[c]);
                high[c] = high[c].max(level[c]);
            }
        }
        if signal
            .iter()
            .any(|frame| (0..2).any(|c| frame[c] + low[c] < -1. || frame[c] + high[c] > 1.))
        {
            self.0.clear();
            return None;
        }
        Some(signal)
    }
    pub(super) fn adjust(&self, samples: &mut [Frame], begin: usize, sign: f32) {
        for level in &self.0 {
            let offset = level.at.saturating_sub(begin);
            if let Some(rest) = samples.get_mut(offset..) {
                for frame in rest {
                    frame[0] += sign * level.delta[0];
                    frame[1] += sign * level.delta[1];
                }
            }
        }
    }
}

pub(super) fn render_range(
    input: &[Frame],
    base: usize,
    clock: &Timeline,
    wanted: Range<usize>,
    open: bool,
    levels: &mut Levels,
) -> (Vec<Frame>, Vec<usize>) {
    if clock.unity(base, base + input.len()) {
        // Even here an attack ends a shift left over from another speed.
        return (input[wanted].to_vec(), local_attacks(input, base).0);
    }
    let origin = clock.frame(base);
    let mapped = |offset: usize| clock.frame(base + offset) - origin;
    let mut attacks = local_attacks(input, base).0;
    let residual = if !attacks.is_empty()
        && mapped(input.len()) < input.len()
        && clock.uniform(base, base + input.len())
    {
        levels.residual(input, &attacks, |at| wanted.contains(&mapped(at)))
    } else {
        None
    };
    let input = if let Some(ref signal) = residual {
        attacks = local_attacks(signal, base).0;
        for change in &mut levels.0 {
            change.at = mapped(change.at);
        }
        &signal[..]
    } else {
        input
    };
    assert!(wanted.start <= wanted.end && wanted.end <= mapped(input.len()));
    let mut output = vec![[0.0; 2]; wanted.len()];
    let (mut from, mut to) = (0, 0);
    for (i, &center) in attacks.iter().enumerate() {
        let prior = i.checked_sub(1).map(|index| attacks[index]).unwrap_or(0);
        let next = attacks.get(i + 1).copied().unwrap_or(input.len());
        // Leave real source between nearby attacks for adaptive-size grains.
        let radius = HOP
            .min((center - prior) / 4)
            .min((next - center) / 4)
            .min((mapped(center) - mapped(prior)) / 4)
            .min((mapped(next) - mapped(center)) / 4);
        if radius == 0 {
            continue;
        }
        let first = center - radius;
        let at = mapped(center) - radius;
        if let Some((skip, out)) = intersection(&mut output, wanted.start, to..at) {
            render_gap(
                &input[from..first],
                out,
                skip,
                at - to,
                base + from,
                clock,
                false,
            );
        }
        if let Some((skip, out)) = intersection(&mut output, wanted.start, at..at + 2 * radius) {
            out.copy_from_slice(&input[first + skip..first + skip + out.len()]);
        }
        from = first + 2 * radius;
        to = at + 2 * radius;
    }
    let stop = mapped(input.len());
    if let Some((skip, out)) = intersection(&mut output, wanted.start, to..stop) {
        render_gap(
            &input[from..],
            out,
            skip,
            stop - to,
            base + from,
            clock,
            open,
        );
    }
    (output, attacks)
}
