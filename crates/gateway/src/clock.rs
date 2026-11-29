//! The core's clock: the OS's monotonic clock, counted from the gateway's
//! start. The control loop and the link thread share it, so the time the
//! link stamps on a lease as it arrives means the same thing to the
//! controller that applies it.

use governor_core::time::Instant;

#[derive(Clone, Copy, Debug)]
pub struct Clock {
    start: tokio::time::Instant,
}

impl Clock {
    /// A clock that reads zero now.
    pub fn start() -> Self {
        Self {
            start: tokio::time::Instant::now(),
        }
    }

    pub fn now(&self) -> Instant {
        Instant::ZERO.saturating_add(self.start.elapsed())
    }
}
