//! The bench site: the core's controller, driving a simulated battery.

use std::time::Duration;

use governor_core::controller::Controller;
use governor_core::dispatch::Limits;
use governor_core::lease::{BootNonce, IssuerId, Lease, LeaseConfig, LeaseStatus, Rejected};
use governor_core::time::Instant;
use governor_core::units::{Soc, Watts};

use crate::battery::SimBattery;

/// The primary host's issuer ID, the only one whose leases count.
pub const HOST: IssuerId = IssuerId(1);

/// The longest a lease can last, however long it asks for.
pub const MAX_LEASE: Duration = Duration::from_secs(10);

/// The site's limits. Like the node's, they come with the build, and nothing
/// that arrives over the link changes them.
pub const LIMITS: Limits = Limits {
    max_discharge: 5_000,
    max_charge: 5_000,
    soc_floor: Soc::from_permille(100),
    soc_ceiling: Soc::from_permille(900),
    // IEEE 1547-2018's Category B: 44% of the rating, injected or absorbed.
    max_inject: 2_200,
    max_absorb: 2_200,
    max_apparent: 5_000,
    max_ramp: 1_000,
    // Two of the control loop's periods, so a step after a stalled loop
    // moves the output away from 0 by 200 ms of ramp at most.
    max_step_interval: crate::PERIOD.saturating_mul(2),
};

/// The simulated battery: 10 kWh, starting half full.
pub const CAPACITY_WH: u32 = 10_000;
pub const START: Soc = Soc::from_permille(500);

pub struct Site {
    controller: Controller,
    battery: SimBattery,
    last: Instant,
}

impl Site {
    pub fn new(boot_nonce: BootNonce, now: Instant) -> Self {
        let leases = LeaseConfig {
            issuer: HOST,
            max_duration: MAX_LEASE,
        };
        Self {
            controller: Controller::new(leases, LIMITS, boot_nonce, now),
            battery: SimBattery::new(CAPACITY_WH, START),
            last: now,
        }
    }

    /// Takes a lease that arrived at `now`, and says when it expires.
    pub fn offer(&mut self, lease: &Lease, now: Instant) -> Result<Instant, Rejected> {
        self.controller.offer(lease, now)
    }

    /// One pass of the control loop. The battery has run at the last output
    /// since the last pass; from its state of charge now, the controller sets
    /// the next output.
    pub fn step(&mut self, now: Instant) -> Watts {
        let elapsed = now.saturating_duration_since(self.last);
        self.battery
            .run(self.controller.output_milliwatts(), elapsed);
        self.last = self.last.max(now);
        self.controller.step(now, Some(self.battery.soc()))
    }

    /// The output in milliwatts, which is what the battery runs at.
    pub fn output_milliwatts(&self) -> i64 {
        self.controller.output_milliwatts()
    }

    /// The reactive output in millivars. It costs the battery nothing here:
    /// the simulation has no losses.
    pub fn output_millivars(&self) -> i64 {
        self.controller.output_millivars()
    }

    pub fn soc(&self) -> Soc {
        self.battery.soc()
    }

    pub fn lease_status(&self, now: Instant) -> LeaseStatus {
        self.controller.lease_status(now)
    }

    pub fn last_lease_sequence(&self) -> Option<u32> {
        self.controller.last_lease_sequence()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_core::units::Vars;

    const NONCE: BootNonce = BootNonce(0x5EED);
    /// A watt, in milliwatts.
    const W: i64 = 1000;

    fn lease(sequence: u32, setpoint: i32) -> Lease {
        Lease {
            issuer: HOST,
            boot_nonce: NONCE,
            sequence,
            setpoint: Watts(setpoint),
            reactive: Vars::ZERO,
            duration: Duration::from_secs(6),
        }
    }

    #[test]
    fn a_leases_vars_ramp_up_and_a_lapse_ramps_them_down() {
        let mut site = Site::new(NONCE, Instant::ZERO);
        let lease = Lease {
            reactive: Vars(1500),
            ..lease(1, 3000)
        };
        site.offer(&lease, Instant::ZERO).unwrap();
        run(&mut site, 100, 1000);
        assert_eq!(site.output_millivars(), 1000 * W, "1 kvar/s, for 1 s");
        run(&mut site, 1100, 5900);
        assert_eq!(site.output_millivars(), 1500 * W);
        // The lease lapses at 6 s, and the vars are gone by 7.5 s.
        run(&mut site, 6000, 7500);
        assert_eq!(site.output_millivars(), 0);
    }

    /// Steps the site every 100 ms from `from` up to and including `to`.
    fn run(site: &mut Site, from: u64, to: u64) {
        for ms in (from..=to).step_by(100) {
            site.step(Instant::from_millis(ms));
        }
    }

    #[test]
    fn without_a_lease_nothing_moves() {
        let mut site = Site::new(NONCE, Instant::ZERO);
        run(&mut site, 100, 60_000);
        assert_eq!(site.output_milliwatts(), 0);
        assert_eq!(site.soc(), START);
    }

    #[test]
    fn a_lease_ramps_up_and_a_lapse_ramps_down() {
        let mut site = Site::new(NONCE, Instant::ZERO);
        site.offer(&lease(1, 3000), Instant::ZERO).unwrap();
        run(&mut site, 100, 3000);
        assert_eq!(site.output_milliwatts(), 3000 * W, "1 kW/s, for 3 s");
        run(&mut site, 3100, 5900);
        assert_eq!(site.output_milliwatts(), 3000 * W);
        // The lease lapses at 6 s, and the output ramps back down by 9 s.
        run(&mut site, 6000, 9000);
        assert_eq!(site.output_milliwatts(), 0);
        assert!(site.soc() < START, "the battery discharged");
    }

    #[test]
    fn a_stalled_control_loop_doesnt_jump_the_output() {
        let mut site = Site::new(NONCE, Instant::ZERO);
        let lease = Lease {
            reactive: Vars(1500),
            ..lease(1, 3000)
        };
        site.offer(&lease, Instant::ZERO).unwrap();
        run(&mut site, 100, 1000);
        assert_eq!(site.output_milliwatts(), 1000 * W);
        assert_eq!(site.output_millivars(), 1000 * W);
        // The loop stalls for 2 s. The next step counts 200 ms of ramp away
        // from 0, not 2 s.
        site.step(Instant::from_millis(3000));
        assert_eq!(site.output_milliwatts(), 1200 * W);
        assert_eq!(site.output_millivars(), 1200 * W);
        // The lease lapses at 6 s, and the loop stalls again from 6.5 s to
        // 7.5 s. Toward 0, the step after it counts the whole second.
        run(&mut site, 3100, 6500);
        assert_eq!(site.output_milliwatts(), 2400 * W);
        site.step(Instant::from_millis(7500));
        assert_eq!(site.output_milliwatts(), 1400 * W);
        assert_eq!(site.output_millivars(), 0);
    }

    #[test]
    fn the_last_accepted_sequence_is_kept_for_the_birth() {
        let mut site = Site::new(NONCE, Instant::ZERO);
        assert_eq!(site.last_lease_sequence(), None);
        site.offer(&lease(5, 1000), Instant::ZERO).unwrap();
        assert!(site.offer(&lease(4, 1000), Instant::ZERO).is_err());
        assert_eq!(site.last_lease_sequence(), Some(5));
    }
}
