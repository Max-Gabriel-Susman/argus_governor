//! The core's clock: the kernel's boot clock (CLOCK_BOOTTIME), counted from
//! the gateway's start. The control loop and the link thread share it, so the
//! time the link stamps on a lease as it arrives means the same thing to the
//! controller that applies it.
//!
//! Not std's `Instant`, nor tokio's: on Linux they read CLOCK_MONOTONIC,
//! which stops while the machine is suspended. A lease with 5 s left when the
//! machine went to sleep would still have 5 s left when it woke, however long
//! it slept. The boot clock is the same clock except that it keeps counting
//! through a suspend (clock_gettime(2)), so a lease received before a suspend
//! has run out after it, and the first step after the wake takes the output
//! toward 0. Like CLOCK_MONOTONIC, it never steps with the wall clock.
//!
//! The control loop's timers are still tokio's, on CLOCK_MONOTONIC: they only
//! say when to look at the clock, not what time it is.

use std::io;
use std::time::Duration;

use governor_core::time::Instant;

/// The kernel clock leases are counted on.
const LEASE_CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

#[derive(Clone, Copy, Debug)]
pub struct Clock(Source);

#[derive(Clone, Copy, Debug)]
enum Source {
    /// One of the kernel's clocks, through `read`: `clock_gettime`, or a
    /// stand-in for it in the tests. `start` is its reading at the start.
    Kernel {
        read: fn(libc::clockid_t) -> io::Result<Duration>,
        start: Duration,
    },
    /// Tokio's clock, which a test can pause and move on.
    #[cfg(test)]
    Tokio { start: tokio::time::Instant },
}

impl Clock {
    /// A clock on the kernel's boot clock that reads zero now, or why the
    /// kernel can't give one.
    pub fn start() -> io::Result<Self> {
        Self::on(clock_gettime)
    }

    /// A clock that reads zero now, reading the kernel's clocks through
    /// `read`.
    fn on(read: fn(libc::clockid_t) -> io::Result<Duration>) -> io::Result<Self> {
        let start = read(LEASE_CLOCK)?;
        Ok(Self(Source::Kernel { read, start }))
    }

    /// A clock on tokio's time that reads zero now, for the tests that pause
    /// it.
    #[cfg(test)]
    pub fn tokio() -> Self {
        Self(Source::Tokio {
            start: tokio::time::Instant::now(),
        })
    }

    pub fn now(&self) -> Instant {
        let since_start = match self.0 {
            Source::Kernel { read, start } => {
                // The clock was read once already, in `on`, and the kernel
                // fails a read only for a clock it doesn't have or a bad
                // pointer. std's `Instant::now` panics on a failure for the
                // same reason.
                let now = read(LEASE_CLOCK).expect("the boot clock was read at the start");
                now.saturating_sub(start)
            }
            #[cfg(test)]
            Source::Tokio { start } => start.elapsed(),
        };
        Instant::ZERO.saturating_add(since_start)
    }
}

/// One of the kernel's clocks, as the time since its zero.
fn clock_gettime(clock: libc::clockid_t) -> io::Result<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid timespec for the call to write, and nothing
    // else holds a reference to it.
    if unsafe { libc::clock_gettime(clock, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Both clocks this is used for count up from boot, so neither field is
    // ever negative, and the kernel keeps tv_nsec under a second.
    let secs = u64::try_from(time.tv_sec).map_err(io::Error::other)?;
    let nanos = u32::try_from(time.tv_nsec).map_err(io::Error::other)?;
    Ok(Duration::new(secs, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_core::controller::Controller;
    use governor_core::lease::{BootNonce, Lease, LeaseStatus};
    use governor_core::units::{Vars, Watts};
    use governor_node::site::{HOST, LEASES, LIMITS, START};
    use std::cell::Cell;

    /// A stand-in for the kernel's two clocks, as clock_gettime(2) describes
    /// them: both count up together while the machine runs, and only the boot
    /// clock counts while it's suspended. Each test runs on a thread of its
    /// own, so each gets its own pair.
    mod kernel {
        use super::*;

        thread_local! {
            static MONOTONIC: Cell<Duration> = const { Cell::new(Duration::ZERO) };
            static BOOT: Cell<Duration> = const { Cell::new(Duration::ZERO) };
        }

        /// Both clocks, booted `uptime` ago with no suspend yet.
        pub fn boot(uptime: Duration) {
            MONOTONIC.set(uptime);
            BOOT.set(uptime);
        }

        /// The machine runs for `time`.
        pub fn run(time: Duration) {
            MONOTONIC.set(MONOTONIC.get() + time);
            BOOT.set(BOOT.get() + time);
        }

        /// The machine is suspended for `time`.
        pub fn suspend(time: Duration) {
            BOOT.set(BOOT.get() + time);
        }

        pub fn read(clock: libc::clockid_t) -> io::Result<Duration> {
            match clock {
                libc::CLOCK_MONOTONIC => Ok(MONOTONIC.get()),
                libc::CLOCK_BOOTTIME => Ok(BOOT.get()),
                _ => Err(io::Error::from_raw_os_error(libc::EINVAL)),
            }
        }
    }

    const NONCE: BootNonce = BootNonce(0x5EED);

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn the_clock_reads_zero_at_the_start_whatever_the_uptime() {
        // Up a day, and asleep for an hour of it, so the two clocks differ.
        kernel::boot(secs(86_400));
        kernel::suspend(secs(3600));
        let clock = Clock::on(kernel::read).unwrap();
        assert_eq!(clock.now(), Instant::ZERO);
        kernel::run(Duration::from_millis(250));
        assert_eq!(clock.now(), Instant::from_millis(250));
    }

    #[test]
    fn the_clock_keeps_counting_while_the_machine_is_suspended() {
        kernel::boot(secs(100));
        let clock = Clock::on(kernel::read).unwrap();
        kernel::run(secs(2));
        kernel::suspend(secs(60));
        assert_eq!(clock.now(), Instant::from_millis(62_000));
        kernel::run(secs(1));
        assert_eq!(clock.now(), Instant::from_millis(63_000));
    }

    #[test]
    fn a_lease_received_before_a_suspend_has_run_out_after_it() {
        kernel::boot(secs(100));
        let clock = Clock::on(kernel::read).unwrap();
        // The controller the node inside the gateway runs, on this clock.
        let mut site = Controller::new(LEASES, LIMITS, NONCE, clock.now());
        let lease = Lease {
            issuer: HOST,
            boot_nonce: NONCE,
            sequence: 1,
            setpoint: Watts(3000),
            reactive: Vars(1500),
            duration: secs(6),
        };
        site.offer(&lease, clock.now()).unwrap();
        // The control loop runs every 100 ms for 3 s, up to the full setpoints.
        for _ in 0..30 {
            kernel::run(Duration::from_millis(100));
            site.step(clock.now(), Some(START));
        }
        assert_eq!(site.output_milliwatts(), 3_000_000);
        assert_eq!(site.output_millivars(), 1_500_000);
        assert_eq!(
            site.lease_status(clock.now()),
            LeaseStatus::Valid {
                setpoint: Watts(3000),
                reactive: Vars(1500),
                remaining: secs(3)
            }
        );

        // The machine sleeps for a minute with 3 s of the lease left. On
        // waking, the lease has lapsed by 57 s, and the first step takes
        // both outputs to 0, since moves toward 0 count all the time that
        // passed.
        kernel::suspend(secs(60));
        kernel::run(Duration::from_millis(100));
        assert_eq!(
            site.lease_status(clock.now()),
            LeaseStatus::Lapsed {
                since: Duration::from_millis(57_100)
            }
        );
        site.step(clock.now(), Some(START));
        assert_eq!(site.output_milliwatts(), 0);
        assert_eq!(site.output_millivars(), 0);
    }

    #[test]
    fn a_kernel_without_the_boot_clock_stops_the_start() {
        fn without(_: libc::clockid_t) -> io::Result<Duration> {
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
        let error = Clock::on(without).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    }

    /// The real kernel: the boot clock reads, it runs at least as far ahead
    /// of the monotonic clock as it did a moment ago (exactly as far, unless
    /// the machine slept in between), and a clock on it never goes back.
    #[test]
    fn the_kernels_boot_clock_is_never_behind_its_monotonic_clock() {
        let monotonic = clock_gettime(libc::CLOCK_MONOTONIC).unwrap();
        let boot = clock_gettime(libc::CLOCK_BOOTTIME).unwrap();
        assert!(boot >= monotonic, "boot {boot:?}, monotonic {monotonic:?}");

        let clock = Clock::start().unwrap();
        let mut last = clock.now();
        for _ in 0..1000 {
            let now = clock.now();
            assert!(now >= last);
            last = now;
        }
    }

    /// A clock read in whole seconds would hold a lease up to a second past
    /// its expiry. A hundred readings all on the second are as good as
    /// impossible.
    #[test]
    fn the_kernels_boot_clock_is_read_below_the_second() {
        let fractions = (0..100)
            .filter(|_| clock_gettime(LEASE_CLOCK).unwrap().subsec_nanos() != 0)
            .count();
        assert!(fractions > 0);
    }

    #[test]
    fn a_clock_the_kernel_doesnt_have_is_an_error() {
        // Linux has 16 clock IDs at most, and none at 1000.
        let error = clock_gettime(1000).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    }
}
