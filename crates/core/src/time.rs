//! Time, as the caller's monotonic clock reports it.

use core::time::Duration;

/// A point on a monotonic clock, as the time since the clock started.
///
/// The core never reads a clock. Everything that depends on the time takes an
/// `Instant` from the caller: the TSC on the node, the OS's monotonic clock in
/// the gateway, and made-up values in the tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(Duration);

impl Instant {
    /// When the clock started.
    pub const ZERO: Self = Self(Duration::ZERO);

    pub const fn from_millis(ms: u64) -> Self {
        Self(Duration::from_millis(ms))
    }

    /// The time since the clock started.
    pub const fn since_start(self) -> Duration {
        self.0
    }

    /// `duration` after `self`, or the end of time if that overflows.
    pub fn saturating_add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(duration))
    }

    /// How long ago `earlier` was, or zero if it isn't earlier.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}
