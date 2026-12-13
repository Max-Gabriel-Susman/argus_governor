//! What the store does as it fills: thin new samples before it has to drop
//! them.
//!
//! Below the high-water mark every sample is kept. From there the store keeps
//! one sample in two, and the interval doubles each time the free space
//! halves: with the headroom `h` being the room left at the high-water mark
//! and `free` the room left now, the interval `n` is the power of two with
//! `h < n * free <= 2h`. So whatever room is left lasts for at least the
//! headroom's worth of samples at the full rate, and an outage that keeps
//! going still leaves a sample every so often instead of a store that stopped
//! a week ago.
//!
//! The samples it thins are the new ones, never stored ones. Deleting stored
//! records would leave gaps in the sequence numbers, and the host refuses a
//! record past a gap; a thinned sample never gets a number, like any other
//! lost sample, and goes into the stream's loss count instead. Between two
//! kept samples there are never more than `n - 1` thinned ones.

/// The longest interval: one sample kept in this many. At one sample a second
/// that's about 18 hours.
pub const MAX_INTERVAL: u32 = 1 << 16;

/// The thinning policy for one store, and the samples it has thinned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thinning {
    capacity: usize,
    high_water: usize,
    /// Samples thinned since the last one kept.
    since_kept: u32,
    /// Samples thinned since this policy started.
    thinned: u64,
}

impl Thinning {
    /// The policy for a store that holds `capacity` records and starts
    /// thinning at `high_water` (clamped to the capacity).
    pub const fn new(capacity: usize, high_water: usize) -> Self {
        let high_water = if high_water < capacity {
            high_water
        } else {
            capacity
        };
        Self {
            capacity,
            high_water,
            since_kept: 0,
            thinned: 0,
        }
    }

    /// One sample is kept in this many while the store holds `stored`
    /// records: 1 below the high-water mark, then a power of two that
    /// doubles each time the free space halves. A full store counts as
    /// having one place left, so the interval stays defined; the store
    /// refuses what the policy lets through.
    pub fn interval(&self, stored: usize) -> u32 {
        if stored < self.high_water {
            return 1;
        }
        let headroom = self.capacity.saturating_sub(self.high_water).max(1);
        let free = self.capacity.saturating_sub(stored).max(1);
        let mut interval = 2;
        let mut limit = headroom / 2;
        while free <= limit && interval < MAX_INTERVAL {
            interval *= 2;
            limit /= 2;
        }
        interval
    }

    /// Whether to store the next sample, with `stored` records in the store.
    /// A sample it turns away counts in [`Self::thinned`].
    pub fn admit(&mut self, stored: usize) -> bool {
        let interval = self.interval(stored);
        if self.since_kept + 1 >= interval {
            self.since_kept = 0;
            true
        } else {
            self.since_kept += 1;
            self.thinned += 1;
            false
        }
    }

    /// How many samples it has turned away since it started.
    pub fn thinned(&self) -> u64 {
        self.thinned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// A week at one sample a second, thinning from four fifths full, as the
    /// gateway's store does.
    const WEEK: usize = 7 * 24 * 60 * 60;

    fn week() -> Thinning {
        Thinning::new(WEEK, WEEK * 4 / 5)
    }

    #[test]
    fn every_sample_is_kept_below_the_high_water_mark() {
        let mut thinning = week();
        for stored in [0, 1, WEEK / 2, WEEK * 4 / 5 - 1] {
            assert_eq!(thinning.interval(stored), 1);
            assert!(thinning.admit(stored));
        }
        assert_eq!(thinning.thinned(), 0);
    }

    #[test]
    fn the_interval_doubles_as_the_free_space_halves() {
        let thinning = week();
        let headroom = WEEK - WEEK * 4 / 5;
        assert_eq!(thinning.interval(WEEK * 4 / 5), 2);
        assert_eq!(thinning.interval(WEEK - headroom / 2 - 1), 2);
        assert_eq!(thinning.interval(WEEK - headroom / 2), 4);
        assert_eq!(thinning.interval(WEEK - headroom / 4), 8);
        assert_eq!(thinning.interval(WEEK - headroom / 8), 16);
        // The last place, and a full store, are as thin as it goes for this
        // store: 2^18 is past the longest interval.
        assert_eq!(thinning.interval(WEEK - 1), MAX_INTERVAL);
        assert_eq!(thinning.interval(WEEK), MAX_INTERVAL);
    }

    #[test]
    fn one_in_n_is_kept_with_n_minus_1_thinned_between() {
        let mut thinning = week();
        let stored = WEEK - (WEEK - WEEK * 4 / 5) / 4;
        assert_eq!(thinning.interval(stored), 8);
        let kept: Vec<bool> = (0..24).map(|_| thinning.admit(stored)).collect();
        let pattern = [false, false, false, false, false, false, false, true];
        assert_eq!(kept, pattern.repeat(3));
        assert_eq!(thinning.thinned(), 21);
    }

    #[test]
    fn a_store_that_drains_keeps_every_sample_again() {
        let mut thinning = week();
        assert!(!thinning.admit(WEEK - 10));
        assert!(thinning.admit(10));
        assert!(thinning.admit(10));
        assert_eq!(thinning.thinned(), 1);
    }

    #[test]
    fn a_tiny_store_still_has_an_interval() {
        // Two places, thinning from one: the headroom is a single place,
        // so it never halves and the interval stays at 2.
        let thinning = Thinning::new(2, 1);
        assert_eq!([0, 1, 2].map(|s| thinning.interval(s)), [1, 2, 2]);
        // A high-water mark at or past the capacity thins only when full.
        let late = Thinning::new(10, 50);
        assert_eq!((late.interval(9), late.interval(10)), (1, 2));
    }
}
