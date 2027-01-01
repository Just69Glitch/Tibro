pub(super) fn inside_both(cut: u64, start: u64, declared_end: u64, next: u64) -> bool {
    cut > start && cut < declared_end.min(next)
}

/// The elected Matroska video track declares a frame duration and its source
/// declares a timestamp tick. Native caps must independently agree and both
/// complete decoded intervals must have that duration. Consecutive ticks can
/// differ only by floor or ceiling of the rational frame period in ticks.
pub(super) fn consecutive(
    grid: (u64, u64),
    rate: (i32, i32),
    last: u64,
    duration: u64,
    next: u64,
    next_duration: u64,
) -> bool {
    let (tick, nominal) = grid;
    let (num, den) = rate;
    if tick == 0
        || num <= 0
        || den <= 0
        || !last.is_multiple_of(tick)
        || !next.is_multiple_of(tick)
        || next <= last
    {
        return false;
    }
    let numerator = u128::from(den as u32) * 1_000_000_000;
    let divisor = u128::from(num as u32);
    let duration_ok =
        |n| (numerator / divisor..=numerator.div_ceil(divisor)).contains(&u128::from(n));
    if !duration_ok(nominal) || !duration_ok(duration) || !duration_ok(next_duration) {
        return false;
    }
    let per_tick = divisor * u128::from(tick);
    let whole = numerator / per_tick;
    whole >= 2 && (whole..=numerator.div_ceil(per_tick)).contains(&u128::from((next - last) / tick))
}
