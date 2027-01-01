const FIRST_TICK_NS: u64 = 15_000_000;

fn native_tick_due(began: u64, now: u64) -> bool {
    now.checked_sub(began).is_some_and(|dt| dt >= FIRST_TICK_NS)
}

// The owner timer can lead a quantized Windows device clock, especially
// across Pause/Play. Keep serving original output until both have advanced.
pub(super) fn first_tick_ready(began: u64, now: u64, elapsed: std::time::Duration) -> bool {
    elapsed >= std::time::Duration::from_nanos(FIRST_TICK_NS) && native_tick_due(began, now)
}

/// A retained buffer already has a known native running time. Its applied rate
/// belongs to that instant; the time it happened to enter preparation only
/// determines whether there is still room to admit it.
pub(super) fn at_cut(
    from: f64,
    target: f64,
    began: u64,
    prepare: u64,
    cut: u64,
    had_interior: bool,
    duration_ns: u64,
) -> Result<f64, &'static str> {
    if !native_tick_due(began, prepare) {
        return Err("first interpolation tick pending");
    }
    if cut <= prepare {
        return Err("already late before proposed native cut");
    }
    let elapsed = cut - began;
    if elapsed >= duration_ns {
        if !had_interior && from != target {
            return Err("no earlier accepted interior on this request");
        }
        Ok(target)
    } else {
        Ok(from + (target - from) * (elapsed as f64 / duration_ns as f64))
    }
}
