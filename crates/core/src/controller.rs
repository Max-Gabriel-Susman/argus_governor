//! The controller: the core's front door, leases in and the battery's output
//! out.
//!
//! The node, and until milestone 5 the gateway, holds one `Controller`. It
//! hands over each lease as it arrives and calls `step` on every pass of its
//! control loop with the battery's latest state of charge, and it commands
//! the battery to whatever `step` returns.

use crate::dispatch::{Dispatch, Limits};
use crate::lease::{BootNonce, Lease, LeaseConfig, LeaseStatus, Leases, Rejected};
use crate::time::Instant;
use crate::units::{Soc, Vars, Watts};

#[derive(Debug)]
pub struct Controller {
    leases: Leases,
    dispatch: Dispatch,
}

impl Controller {
    /// Starts with no lease and the output at 0 W.
    pub fn new(leases: LeaseConfig, limits: Limits, boot_nonce: BootNonce, now: Instant) -> Self {
        Self {
            leases: Leases::new(leases, boot_nonce),
            dispatch: Dispatch::new(limits, now),
        }
    }

    /// The nonce to report upward, for the primary host to quote.
    pub fn boot_nonce(&self) -> BootNonce {
        self.leases.boot_nonce()
    }

    /// Takes a lease that arrived at `now`. See [`Leases::offer`].
    pub fn offer(&mut self, lease: &Lease, now: Instant) -> Result<Instant, Rejected> {
        self.leases.offer(lease, now)
    }

    /// One pass of the control loop: the output the battery should get now.
    /// `soc` is None when the battery's state of charge isn't known.
    pub fn step(&mut self, now: Instant, soc: Option<Soc>) -> Watts {
        let setpoint = self.leases.setpoint(now);
        let reactive = self.leases.reactive(now);
        self.dispatch.step(now, setpoint, reactive, soc)
    }

    /// The output the battery was last told.
    pub fn output(&self) -> Watts {
        self.dispatch.output()
    }

    /// The output in milliwatts, as the ramp counts it.
    pub fn output_milliwatts(&self) -> i64 {
        self.dispatch.output_milliwatts()
    }

    /// The reactive output the inverter was last told.
    pub fn reactive_output(&self) -> Vars {
        self.dispatch.reactive_output()
    }

    /// The reactive output in millivars, as the ramp counts it.
    pub fn output_millivars(&self) -> i64 {
        self.dispatch.output_millivars()
    }

    pub fn lease_status(&self, now: Instant) -> LeaseStatus {
        self.leases.status(now)
    }

    /// See [`Leases::last_sequence`].
    pub fn last_lease_sequence(&self) -> Option<u32> {
        self.leases.last_sequence()
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use super::*;
    use crate::lease::IssuerId;

    const HOST: IssuerId = IssuerId(1);
    const NONCE: BootNonce = BootNonce(0x5EED_0002);
    const HALF: Option<Soc> = Some(Soc::from_permille(500));

    fn controller() -> Controller {
        let leases = LeaseConfig {
            issuer: HOST,
            max_duration: Duration::from_secs(10),
        };
        let limits = Limits {
            max_discharge: 5_000,
            max_charge: 5_000,
            soc_floor: Soc::from_permille(100),
            soc_ceiling: Soc::from_permille(900),
            max_inject: 2_200,
            max_absorb: 2_200,
            max_apparent: 5_000,
            max_ramp: 1_000,
            // Long enough never to matter here: these tests step far apart.
            // Dispatch's own tests cover the cap.
            max_step_interval: Duration::from_secs(3_600),
        };
        Controller::new(leases, limits, NONCE, at(0))
    }

    fn lease(sequence: u32, watts: i32, secs: u64) -> Lease {
        Lease {
            issuer: HOST,
            boot_nonce: NONCE,
            sequence,
            setpoint: Watts(watts),
            reactive: Vars(watts / 2),
            duration: Duration::from_secs(secs),
        }
    }

    fn at(ms: u64) -> Instant {
        Instant::from_millis(ms)
    }

    #[test]
    fn no_lease_no_output() {
        let mut controller = controller();
        assert_eq!(controller.step(at(5_000), HALF), Watts::ZERO);
    }

    #[test]
    fn the_output_is_what_the_last_step_told_the_battery() {
        let mut controller = controller();
        controller.offer(&lease(1, 2_000, 10), at(0)).unwrap();
        let told = controller.step(at(1_500), HALF);
        assert_eq!(told, Watts(1_500));
        assert_eq!(controller.output(), told);
        assert_eq!(controller.output_milliwatts(), 1_500_000);
    }

    #[test]
    fn a_lease_ramps_the_output_up_to_its_setpoint() {
        let mut controller = controller();
        controller.offer(&lease(1, 2_000, 10), at(0)).unwrap();
        assert_eq!(controller.step(at(1_000), HALF), Watts(1_000));
        assert_eq!(controller.step(at(3_000), HALF), Watts(2_000));
    }

    #[test]
    fn a_lapsed_lease_ramps_the_output_down_to_zero() {
        let mut controller = controller();
        controller.offer(&lease(1, 2_000, 3), at(0)).unwrap();
        assert_eq!(controller.step(at(2_500), HALF), Watts(2_000));
        // The lease runs out at 3 s. From the first step after that, the
        // output heads for 0 W at the fastest ramp allowed, 1 kW a second.
        assert_eq!(controller.step(at(3_000), HALF), Watts(1_500));
        assert_eq!(controller.step(at(3_500), HALF), Watts(1_000));
        assert_eq!(controller.step(at(5_000), HALF), Watts::ZERO);
        let lapsed = LeaseStatus::Lapsed {
            since: Duration::from_secs(2),
        };
        assert_eq!(controller.lease_status(at(5_000)), lapsed);
    }

    #[test]
    fn renewals_keep_the_output_up() {
        let mut controller = controller();
        controller.offer(&lease(1, 2_000, 3), at(0)).unwrap();
        controller.offer(&lease(2, 2_000, 3), at(2_000)).unwrap();
        assert_eq!(controller.step(at(2_500), HALF), Watts(2_000));
        assert_eq!(controller.step(at(4_500), HALF), Watts(2_000));
    }

    #[test]
    fn a_lapsed_lease_takes_reactive_power_to_zero_too() {
        let mut controller = controller();
        controller.offer(&lease(1, 2_000, 3), at(0)).unwrap();
        controller.step(at(2_500), HALF);
        assert_eq!(controller.reactive_output(), Vars(1_000));
        // From the lapse at 3 s, 1 kvar a second toward 0 var.
        controller.step(at(3_200), HALF);
        assert_eq!(controller.reactive_output(), Vars(300));
        controller.step(at(4_000), HALF);
        assert_eq!(controller.reactive_output(), Vars::ZERO);
    }
}
