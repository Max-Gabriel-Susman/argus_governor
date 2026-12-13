//! The PSE's clock: its HPET's main counter, in ticks of 1/32768 s, and the
//! node's [`Instant`]s. The firmware starts the counter at 0, so a tick count
//! is the time since the start.

use core::time::Duration;

use governor_core::time::Instant;
use governor_node::site;

/// The HPET's rate. Intel's SEDI driver for the PSE gives its period as
/// 30517578 ps: 32.768 kHz.
pub const HZ: u64 = 32_768;

/// The node's instant at `ticks`, to the nanosecond, rounded down.
pub fn instant(ticks: u64) -> Instant {
    let whole = Duration::from_secs(ticks / HZ);
    // 1 tick is 1_953_125 / 64 ns; under a second of ticks fits in u64.
    let part = Duration::from_nanos((ticks % HZ) * 1_953_125 / 64);
    Instant::ZERO.saturating_add(whole + part)
}

/// The first tick at or after `at`.
pub fn ticks(at: Instant) -> u64 {
    let since = at.since_start();
    let part = (u64::from(since.subsec_nanos()) * 64).div_ceil(1_953_125);
    since.as_secs().saturating_mul(HZ).saturating_add(part)
}

/// When control step `n` is due, for steps counted from `start`: `n`
/// periods after it, rounded down to a tick. Each is worked out from the
/// start, not from the step before, so the rounding never adds up: ten
/// steps of 100 ms are 32768 ticks exactly.
pub fn due(start: u64, n: u64) -> u64 {
    let period = site::PERIOD.as_nanos();
    let after = u128::from(n) * period * u128::from(HZ) / 1_000_000_000;
    start.saturating_add(u64::try_from(after).unwrap_or(u64::MAX))
}

/// The next control step to arm after step `n`, at `now`: the first one
/// due at least `ahead` ticks from now. Steps already too late to arm are
/// skipped rather than run in a burst; the node's widest step gap, in its
/// telemetry, shows the gap they leave.
pub fn next(start: u64, n: u64, now: u64, ahead: u64) -> (u64, u64) {
    let mut n = n + 1;
    while due(start, n) < now.saturating_add(ahead) {
        n += 1;
    }
    (n, due(start, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_and_instants_agree() {
        assert_eq!(instant(0), Instant::ZERO);
        assert_eq!(instant(HZ), Instant::from_millis(1000));
        assert_eq!(instant(3277).since_start().as_micros(), 100_006);
        assert_eq!(ticks(Instant::from_millis(1000)), HZ);
        // 100 ms is 3276.8 ticks: the first tick at or after it is 3277.
        assert_eq!(ticks(Instant::from_millis(100)), 3277);
        for t in [0, 1, 5, 3276, 3277, 32_767, 32_768, 1 << 40] {
            assert_eq!(ticks(instant(t)), t, "{t} ticks there and back");
        }
    }

    #[test]
    fn steps_keep_to_the_period_without_drift() {
        assert_eq!(due(0, 1), 3276);
        assert_eq!(due(0, 2), 6553);
        assert_eq!(due(0, 10), HZ);
        assert_eq!(due(100, 36_000), 100 + 3600 * HZ, "an hour on");
        // A year of steps from a start late in the counter: no overflow.
        assert_eq!(due(1 << 40, 315_360_000), (1 << 40) + 31_536_000 * HZ);
    }

    #[test]
    fn late_steps_are_skipped_not_bunched() {
        // On time: the step after.
        assert_eq!(next(0, 1, 3300, 5), (2, 6553));
        // Too close to arm: the one after that.
        assert_eq!(next(0, 1, 6550, 5), (3, 9830));
        // Half a second late: straight to the next step still ahead.
        assert_eq!(next(0, 1, 3276 + HZ / 2, 5), (7, 22_937));
    }
}
