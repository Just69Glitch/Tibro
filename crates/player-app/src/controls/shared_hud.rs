#![forbid(unsafe_code)]
use crate::{
    presentation::{ClipVideoStats, NativeSinkStats},
    telemetry::VideoRateSnapshot,
};
pub fn diagnostics(
    stats: Option<ClipVideoStats>,
    rate: VideoRateSnapshot,
    native: NativeSinkStats,
    queue: Option<u64>,
    base: Option<u64>,
) -> String {
    let count = |v: Option<u64>| v.map_or_else(|| "unavailable".into(), |n| n.to_string());
    let source = stats
        .and_then(|s| s.source_fps)
        .map_or_else(|| "unknown".into(), |v| format!("{v:.2}"));
    let ui = if stats.is_none() {
        "unavailable".into()
    } else if rate.paused {
        "0.0 (paused)".into()
    } else if rate.warming_up {
        "warming up".into()
    } else {
        format!("{:.1}", rate.fps)
    };
    let late = match native.max_lateness_ns {
        // Smooth speed changes: the player itself skips them, before they reach the output.
        Some(-1) => "late pictures skipped before the output, not counted".into(),
        Some(ns) => format!("late threshold {:.1} ms", ns as f64 / 1_000_000.0),
        None => "late policy unknown".into(),
    };
    format!(
        "Source FPS: {source}  |  UI FPS: {ui} (video updates)\nDrops (clip totals) · appsink queue: {} · BaseSink: {}\n{late} · UI skips: {}",
        count(queue),
        count(base),
        count(stats.map(|s| s.ui_skipped_frames))
    )
}
pub fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
