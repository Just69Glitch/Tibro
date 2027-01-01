use super::Frame;

// Compare slopes, so a constant channel or a DC offset cannot decide the
// alignment. One displacement is shared by both channels of the real PCM.
fn similarity(old: &[Frame], new: &[Frame]) -> Option<f64> {
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for i in (1..old.len()).step_by(4) {
        for c in 0..2 {
            let a = f64::from(old[i][c] - old[i - 1][c]);
            let b = f64::from(new[i][c] - new[i - 1][c]);
            ab += a * b;
            aa += a * a;
            bb += b * b;
        }
    }
    (aa > 0.0 && bb > 0.0).then(|| ab / (aa * bb).sqrt())
}

pub(super) fn choose(old: &[Frame], new: &[Frame], center: usize) -> usize {
    if center == 0 {
        return center;
    }
    let score = |start: usize| similarity(old, &new[start..start + old.len()]);
    let Some(mut best_score) = score(center) else {
        return center;
    };
    let mut best = center;
    let mut visit = |start: usize, current: &mut usize| {
        if let Some(s) = score(start)
            && (s > best_score
                || (s == best_score && start.abs_diff(center) < current.abs_diff(center)))
        {
            *current = start;
            best_score = s;
        }
    };
    for span in (4..=center).step_by(4) {
        visit(center - span, &mut best);
        visit(center + span, &mut best);
    }
    let coarse = best;
    for at in coarse.saturating_sub(3)..=(coarse + 3).min(2 * center) {
        visit(at, &mut best);
    }
    best
}
