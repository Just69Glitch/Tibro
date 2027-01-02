//! Temporary positions for simultaneous plain text. Keep cached libass output in its
//! original coordinates so a disappearing neighbour never leaves a stale offset.
use super::{SubtitleImage, SubtitleStyle};
use player_subtitles::StyleOverridePolicy;

// A shared appearance supplies the baseline. Even zero is a deliberate per-track margin.
pub(super) fn automatic(style: &SubtitleStyle) -> bool {
    style.override_policy == StyleOverridePolicy::StyleDefaults
        && style.alignment.is_none()
        && style.margin_vertical.is_none()
        && style.margin_left.is_none()
        && style.margin_right.is_none()
}

#[derive(Clone, Copy)]
struct Bounds {
    left: i64,
    right: i64,
    top: i64,
    bottom: i64,
}
impl Bounds {
    fn of(images: &[SubtitleImage]) -> Option<Self> {
        images
            .iter()
            .filter(|i| i.width != 0 && i.height != 0)
            .map(|i| Self {
                left: i64::from(i.x),
                right: i64::from(i.x) + i64::from(i.width),
                top: i64::from(i.y),
                bottom: i64::from(i.y) + i64::from(i.height),
            })
            .reduce(|a, b| Self {
                left: a.left.min(b.left),
                right: a.right.max(b.right),
                top: a.top.min(b.top),
                bottom: a.bottom.max(b.bottom),
            })
    }

    fn shifted(self, dy: i64) -> Self {
        Self {
            top: self.top + dy,
            bottom: self.bottom + dy,
            ..self
        }
    }

    fn offset(self, occupied: &[Self], height: i64) -> i64 {
        let clear = |dy, gap| {
            let b = self.shifted(dy);
            b.top >= 0
                && b.bottom <= height
                && occupied.iter().all(|r| {
                    b.right <= r.left
                        || b.left >= r.right
                        || b.bottom + gap <= r.top
                        || b.top >= r.bottom + gap
                })
        };
        if clear(0, 0) {
            return 0;
        }
        // At most four layers. Prefer the closest gap above, then below.
        // Drop the gap before giving up. Never clip or shrink a cue to force a fit.
        for gap in [(height / 144).max(1), 0] {
            if let Some(dy) = occupied
                .iter()
                .flat_map(|r| [r.top - gap - self.bottom, r.bottom + gap - self.top])
                .filter(|&dy| clear(dy, gap))
                .min_by_key(|dy| (*dy > 0, dy.abs()))
            {
                return dy;
            }
        }
        0
    }
}

pub(super) fn compose<'a>(
    mut layers: impl ExactSizeIterator<Item = (&'a [SubtitleImage], bool)>,
    height: u32,
) -> Vec<SubtitleImage> {
    if layers.len() <= 1 {
        return layers
            .next()
            .map_or_else(Vec::new, |(images, _)| images.to_vec());
    }
    let mut out = Vec::new();
    let mut fixed = Vec::new();
    let mut floating = Vec::new();
    for (images, movable) in layers {
        let start = out.len();
        out.extend_from_slice(images);
        if let Some(bounds) = Bounds::of(images) {
            if movable {
                floating.push((start..out.len(), bounds));
            } else {
                fixed.push(bounds);
            }
        }
    }
    // Reserve even the last manual track before moving the first automatic one.
    // Group bounds include shadows, borders, boxes and every line of the cue.
    for (range, bounds) in floating {
        let dy = bounds.offset(&fixed, height.into());
        if dy != 0 {
            for image in &mut out[range] {
                image.y = (i64::from(image.y) + dy) as u32;
            }
        }
        fixed.push(bounds.shifted(dy));
    }
    out
}
