//! Leases: permission to run at a setpoint, for a limited time.
//!
//! The node never decides on its own to deliver power. The primary host grants
//! a setpoint for a duration and keeps renewing it while it wants the power.
//! When the renewals stop, for whatever reason, the lease lapses and the node
//! goes to 0 kW. The rules:
//!
//! - A lease names its issuer, and only the primary host's leases count.
//! - It quotes the node's boot nonce, drawn fresh at every start, so a lease
//!   recorded before a restart can't be replayed after it.
//! - Its sequence number must be above the last accepted one, so a lease that
//!   arrives late or twice within one boot can't take effect.
//! - It carries a duration, not an expiry time. The node counts the duration
//!   from receipt on its own monotonic clock, so the machines' clocks never
//!   need to agree, and caps it, which bounds how long a delayed lease can
//!   keep the power on.
//!
//! A lease grants real and reactive power together, for the same time: both
//! setpoints hold while it's valid, and both go when it lapses. A rejected
//! lease changes nothing: whatever lease was in force stays as it was.

use core::time::Duration;

use crate::time::Instant;
use crate::units::{Vars, Watts};

/// Who issued a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IssuerId(pub u16);

/// A random number the node draws at every start and reports upward, for the
/// primary host to quote in its leases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootNonce(pub u64);

impl BootNonce {
    /// Every nonce the node draws is below this, 2^53. A host may hold the
    /// nonce as a signed 64-bit integer (Ignition does) or as a double (a
    /// browser's number does), and below 2^53 neither can change it: no sign
    /// to flip, and no bits a double would round away. A nonce drawn from a
    /// full u64 would come back negative from about half of all boots, and
    /// the node would refuse every lease quoting it.
    pub const LIMIT: u64 = 1 << 53;

    /// The nonce for a random number from the OS: its low 53 bits, so
    /// 2^53 equally likely nonces.
    pub const fn from_random(random: u64) -> Self {
        Self(random & (Self::LIMIT - 1))
    }
}

/// A lease as it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub issuer: IssuerId,
    /// The boot nonce of the node the lease is for.
    pub boot_nonce: BootNonce,
    /// Must be above every sequence number accepted before it.
    pub sequence: u32,
    pub setpoint: Watts,
    /// The reactive power setpoint, granted with the real one.
    pub reactive: Vars,
    /// How long the setpoints hold, counted from receipt.
    pub duration: Duration,
}

/// The node's side of the contract, fixed when it starts.
#[derive(Clone, Copy, Debug)]
pub struct LeaseConfig {
    /// The primary host. Leases from anyone else are rejected.
    pub issuer: IssuerId,
    /// Longer leases are cut to this.
    pub max_duration: Duration,
}

/// Why a lease was turned down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    /// Not from the primary host.
    WrongIssuer,
    /// For another boot of the node, such as a replay from before a restart.
    WrongBootNonce,
    /// Not above the last accepted sequence number: late, or a replay.
    StaleSequence,
    /// A duration of zero, which grants nothing.
    ZeroDuration,
}

/// Where the node stands, for telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseStatus {
    /// No lease accepted since the node started.
    NeverHeld,
    /// A lease is in force.
    Valid {
        setpoint: Watts,
        reactive: Vars,
        remaining: Duration,
    },
    /// The last lease ran out this long ago.
    Lapsed { since: Duration },
}

/// The lease in force, as the node holds it.
#[derive(Clone, Copy, Debug)]
struct Held {
    setpoint: Watts,
    reactive: Vars,
    expires: Instant,
}

/// Accepts or rejects leases, and says which setpoint, if any, holds now.
#[derive(Debug)]
pub struct Leases {
    config: LeaseConfig,
    boot_nonce: BootNonce,
    last_sequence: Option<u32>,
    held: Option<Held>,
}

impl Leases {
    pub fn new(config: LeaseConfig, boot_nonce: BootNonce) -> Self {
        Self {
            config,
            boot_nonce,
            last_sequence: None,
            held: None,
        }
    }

    /// The nonce to report upward.
    pub fn boot_nonce(&self) -> BootNonce {
        self.boot_nonce
    }

    /// The sequence number of the last lease accepted, if any, to report
    /// upward, so a host that restarted carries on above it.
    pub fn last_sequence(&self) -> Option<u32> {
        self.last_sequence
    }

    /// Takes a lease that arrived at `now`. If it's accepted, it replaces the
    /// lease in force, and the result says when it expires.
    pub fn offer(&mut self, lease: &Lease, now: Instant) -> Result<Instant, Rejected> {
        if lease.issuer != self.config.issuer {
            return Err(Rejected::WrongIssuer);
        }
        if lease.boot_nonce != self.boot_nonce {
            return Err(Rejected::WrongBootNonce);
        }
        if self.is_stale(lease.sequence) {
            return Err(Rejected::StaleSequence);
        }
        if lease.duration.is_zero() {
            return Err(Rejected::ZeroDuration);
        }
        let expires = now.saturating_add(lease.duration.min(self.config.max_duration));
        self.last_sequence = Some(lease.sequence);
        self.held = Some(Held {
            setpoint: lease.setpoint,
            reactive: lease.reactive,
            expires,
        });
        Ok(expires)
    }

    /// Whether `sequence` is at or below the last accepted one.
    fn is_stale(&self, sequence: u32) -> bool {
        self.last_sequence.is_some_and(|last| sequence <= last)
    }

    /// The setpoint in force at `now`: None if no lease was ever accepted, or
    /// once the last one has lapsed.
    pub fn setpoint(&self, now: Instant) -> Option<Watts> {
        self.held
            .filter(|held| now < held.expires)
            .map(|held| held.setpoint)
    }

    /// The reactive power setpoint in force at `now`, on the same terms as
    /// the real one.
    pub fn reactive(&self, now: Instant) -> Option<Vars> {
        self.held
            .filter(|held| now < held.expires)
            .map(|held| held.reactive)
    }

    pub fn status(&self, now: Instant) -> LeaseStatus {
        match self.held {
            None => LeaseStatus::NeverHeld,
            Some(held) if now < held.expires => LeaseStatus::Valid {
                setpoint: held.setpoint,
                reactive: held.reactive,
                remaining: held.expires.saturating_duration_since(now),
            },
            Some(held) => LeaseStatus::Lapsed {
                since: now.saturating_duration_since(held.expires),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: IssuerId = IssuerId(1);
    const NONCE: BootNonce = BootNonce(0x5EED_0002);
    const SECOND: Duration = Duration::from_secs(1);

    fn leases() -> Leases {
        let config = LeaseConfig {
            issuer: HOST,
            max_duration: 10 * SECOND,
        };
        Leases::new(config, NONCE)
    }

    fn lease(sequence: u32, watts: i32, duration: Duration) -> Lease {
        Lease {
            issuer: HOST,
            boot_nonce: NONCE,
            sequence,
            setpoint: Watts(watts),
            reactive: Vars(watts / 2),
            duration,
        }
    }

    fn at(ms: u64) -> Instant {
        Instant::from_millis(ms)
    }

    #[test]
    fn nothing_runs_without_a_lease() {
        let leases = leases();
        assert_eq!(leases.setpoint(at(0)), None);
        assert_eq!(leases.status(at(0)), LeaseStatus::NeverHeld);
    }

    #[test]
    fn a_lease_holds_for_its_duration_from_receipt() {
        let mut leases = leases();
        let expires = leases.offer(&lease(1, 5_000, 3 * SECOND), at(1_000));
        assert_eq!(expires, Ok(at(4_000)));
        assert_eq!(leases.setpoint(at(1_000)), Some(Watts(5_000)));
        assert_eq!(leases.setpoint(at(3_999)), Some(Watts(5_000)));
        // At the expiry instant, it's over.
        assert_eq!(leases.setpoint(at(4_000)), None);
        let lapsed = LeaseStatus::Lapsed {
            since: Duration::from_millis(500),
        };
        assert_eq!(leases.status(at(4_500)), lapsed);
    }

    #[test]
    fn a_long_lease_is_cut_to_the_maximum() {
        let mut leases = leases();
        let expires = leases.offer(&lease(1, 5_000, 3_600 * SECOND), at(0));
        assert_eq!(expires, Ok(at(10_000)));
        assert_eq!(leases.setpoint(at(10_000)), None);
    }

    #[test]
    fn a_renewal_replaces_the_setpoint_and_the_expiry() {
        let mut leases = leases();
        leases.offer(&lease(1, 5_000, 3 * SECOND), at(0)).unwrap();
        leases
            .offer(&lease(2, 2_000, 3 * SECOND), at(1_000))
            .unwrap();
        assert_eq!(leases.setpoint(at(3_500)), Some(Watts(2_000)));
        assert_eq!(leases.setpoint(at(4_000)), None);
    }

    #[test]
    fn only_the_primary_host_grants_leases() {
        let mut leases = leases();
        let elsewhere = Lease {
            issuer: IssuerId(2),
            ..lease(1, 5_000, 3 * SECOND)
        };
        assert_eq!(leases.offer(&elsewhere, at(0)), Err(Rejected::WrongIssuer));
        assert_eq!(leases.setpoint(at(0)), None);
    }

    #[test]
    fn a_lease_from_before_a_restart_is_refused() {
        let mut leases = leases();
        let replay = Lease {
            boot_nonce: BootNonce(0x5EED_0001),
            ..lease(1, 5_000, 3 * SECOND)
        };
        assert_eq!(leases.offer(&replay, at(0)), Err(Rejected::WrongBootNonce));
        assert_eq!(leases.setpoint(at(0)), None);
    }

    #[test]
    fn a_boot_nonce_from_any_random_number_is_below_2_to_the_53() {
        assert_eq!(BootNonce::LIMIT, 9_007_199_254_740_992);
        for random in [u64::MAX, 1 << 63, (1 << 53) | 5, 1 << 53, i64::MAX as u64] {
            let nonce = BootNonce::from_random(random);
            assert!(
                nonce.0 < BootNonce::LIMIT,
                "{random:#x} gave {:#x}",
                nonce.0
            );
            // A host holding it as a signed 64-bit integer reads it back.
            assert_eq!(nonce.0 as i64 as u64, nonce.0);
            assert!(nonce.0 as i64 >= 0);
        }
    }

    #[test]
    fn a_boot_nonce_keeps_every_one_of_the_random_numbers_low_53_bits() {
        let below = BootNonce::LIMIT - 1;
        assert_eq!(BootNonce::from_random(below), BootNonce(below));
        assert_eq!(BootNonce::from_random(u64::MAX), BootNonce(below));
        assert_eq!(BootNonce::from_random(1 << 53), BootNonce(0));
        assert_eq!(BootNonce::from_random((1 << 63) | 5), BootNonce(5));
        assert_eq!(BootNonce::from_random(0), BootNonce(0));
        for bit in 0..53 {
            assert_eq!(BootNonce::from_random(1 << bit), BootNonce(1 << bit));
        }
    }

    #[test]
    fn a_late_or_repeated_lease_changes_nothing() {
        let mut leases = leases();
        leases.offer(&lease(5, 5_000, 3 * SECOND), at(0)).unwrap();
        // Sequence 4 arrives late and sequence 5 again, both with a longer
        // duration and another setpoint. Both are refused, and the lease in
        // force keeps its setpoint and its expiry.
        let late = leases.offer(&lease(4, 9_000, 9 * SECOND), at(1_000));
        let again = leases.offer(&lease(5, 9_000, 9 * SECOND), at(1_000));
        assert_eq!(late, Err(Rejected::StaleSequence));
        assert_eq!(again, Err(Rejected::StaleSequence));
        assert_eq!(leases.setpoint(at(2_999)), Some(Watts(5_000)));
        assert_eq!(leases.setpoint(at(3_000)), None);
    }

    #[test]
    fn a_zero_duration_grants_nothing() {
        let mut leases = leases();
        let empty = leases.offer(&lease(1, 5_000, Duration::ZERO), at(0));
        assert_eq!(empty, Err(Rejected::ZeroDuration));
        assert_eq!(leases.status(at(0)), LeaseStatus::NeverHeld);
    }

    #[test]
    fn status_says_how_long_is_left() {
        let mut leases = leases();
        leases.offer(&lease(1, -3_000, 3 * SECOND), at(0)).unwrap();
        let valid = LeaseStatus::Valid {
            setpoint: Watts(-3_000),
            reactive: Vars(-1_500),
            remaining: 2 * SECOND,
        };
        assert_eq!(leases.status(at(1_000)), valid);
    }

    #[test]
    fn reactive_power_holds_and_lapses_with_the_lease() {
        let mut leases = leases();
        assert_eq!(leases.reactive(at(0)), None);
        leases
            .offer(&lease(1, 2_000, 3 * SECOND), at(1_000))
            .unwrap();
        assert_eq!(leases.reactive(at(3_999)), Some(Vars(1_000)));
        assert_eq!(leases.reactive(at(4_000)), None);
        // A refused lease leaves the reactive setpoint alone too.
        let late = lease(1, -4_000, 9 * SECOND);
        leases
            .offer(&lease(2, 2_000, 3 * SECOND), at(4_000))
            .unwrap();
        assert_eq!(leases.offer(&late, at(5_000)), Err(Rejected::StaleSequence));
        assert_eq!(leases.reactive(at(5_000)), Some(Vars(1_000)));
    }
}
