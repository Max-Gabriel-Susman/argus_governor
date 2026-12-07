//! The bench site: the core's controller, driving a simulated battery.

use std::time::Duration;

use governor_core::controller::Controller;
use governor_core::dispatch::Limits;
use governor_core::lease::{BootNonce, IssuerId, Lease, LeaseConfig, LeaseStatus, Rejected};
use governor_core::time::Instant;
use governor_core::units::{Soc, Watts};

use crate::battery::SimBattery;
use crate::modbus;
use governor_node::profile::Measured;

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
    battery: Battery,
    last: Instant,
}

/// What the battery reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// The battery in the gateway, which has nothing to report beyond the
    /// output it's given.
    Internal,
    /// A battery over Modbus, with a fresh reading.
    Fresh(Measured),
    /// A battery over Modbus with no fresh reading.
    Silent,
}

/// Which battery the site drives.
enum Battery {
    /// The simulated battery inside the gateway, the default.
    Internal(SimBattery),
    /// A battery behind its own controller, over Modbus TCP.
    Modbus(modbus::Battery),
}

impl Site {
    /// A site driving the simulated battery inside the gateway.
    pub fn new(boot_nonce: BootNonce, now: Instant) -> Self {
        Self::with(
            boot_nonce,
            now,
            Battery::Internal(SimBattery::new(CAPACITY_WH, START)),
        )
    }

    /// A site driving a battery over Modbus TCP, through `battery`'s link.
    pub fn with_modbus(boot_nonce: BootNonce, now: Instant, battery: modbus::Battery) -> Self {
        Self::with(boot_nonce, now, Battery::Modbus(battery))
    }

    fn with(boot_nonce: BootNonce, now: Instant, battery: Battery) -> Self {
        let leases = LeaseConfig {
            issuer: HOST,
            max_duration: MAX_LEASE,
        };
        Self {
            controller: Controller::new(leases, LIMITS, boot_nonce, now),
            battery,
            last: now,
        }
    }

    /// Takes a lease that arrived at `now`, and says when it expires.
    pub fn offer(&mut self, lease: &Lease, now: Instant) -> Result<Instant, Rejected> {
        self.controller.offer(lease, now)
    }

    /// One pass of the control loop. The battery has run at the last output
    /// since the last pass; from its state of charge now, the controller sets
    /// the next output. A battery over Modbus is then asked for that output,
    /// with the next heartbeat, and its state of charge is unknown, so the
    /// output heads for 0, unless a reading is fresh.
    pub fn step(&mut self, now: Instant) -> Watts {
        let soc = match &mut self.battery {
            Battery::Internal(battery) => {
                let elapsed = now.saturating_duration_since(self.last);
                battery.run(self.controller.output_milliwatts(), elapsed);
                Some(battery.soc())
            }
            Battery::Modbus(battery) => battery.soc(now),
        };
        self.last = self.last.max(now);
        let output = self.controller.step(now, soc);
        if let Battery::Modbus(battery) = &mut self.battery {
            battery.ask(
                self.controller.output_milliwatts(),
                self.controller.output_millivars(),
            );
        }
        output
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

    /// The state of charge: for a battery over Modbus, the last one read,
    /// however old, and None before the first reading.
    pub fn soc(&self) -> Option<Soc> {
        match &self.battery {
            Battery::Internal(battery) => Some(battery.soc()),
            Battery::Modbus(battery) => battery.last_soc(),
        }
    }

    /// What the battery reports at `now`.
    pub fn report(&self, now: Instant) -> Report {
        match &self.battery {
            Battery::Internal(_) => Report::Internal,
            Battery::Modbus(battery) => match battery.fresh(now) {
                Some(measured) => Report::Fresh(measured),
                None => Report::Silent,
            },
        }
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
        assert_eq!(site.soc(), Some(START));
        assert_eq!(site.report(Instant::ZERO), Report::Internal);
    }

    /// A site on a Modbus battery, with the link's end for the test to play.
    fn modbus_site() -> (Site, modbus::Ends) {
        let (battery, ends) = modbus::Battery::new();
        (Site::with_modbus(NONCE, Instant::ZERO, battery), ends)
    }

    fn reading(at_ms: u64, output_mw: i64) -> Option<modbus::Reading> {
        Some(modbus::Reading {
            measured: Measured {
                output_mw,
                output_mvar: 0,
                soc: START,
            },
            at: Instant::from_millis(at_ms),
        })
    }

    #[test]
    fn a_modbus_battery_is_asked_for_the_output_with_a_new_heartbeat_each_step() {
        let (mut site, ends) = modbus_site();
        let lease = Lease {
            reactive: Vars(-1500),
            ..lease(1, 3000)
        };
        site.offer(&lease, Instant::ZERO).unwrap();
        let mut beats = Vec::new();
        for ms in (100..=1000).step_by(100) {
            // The link reads the battery between steps.
            ends.readings.send_replace(reading(ms - 50, 0));
            site.step(Instant::from_millis(ms));
            beats.push(ends.commands.borrow().beat);
        }
        assert_eq!(beats, (1..=10).collect::<Vec<u16>>());
        let command = *ends.commands.borrow();
        assert_eq!(command.output_mw, 1000 * W, "1 kW/s, for 1 s");
        assert_eq!(command.output_mvar, -1000 * W);
        assert_eq!(command.output_mw, site.output_milliwatts());
    }

    #[test]
    fn a_modbus_battery_that_stops_answering_is_ramped_to_0() {
        let (mut site, ends) = modbus_site();
        site.offer(&lease(1, 3000), Instant::ZERO).unwrap();
        for ms in (100..=2000).step_by(100) {
            ends.readings.send_replace(reading(ms - 50, 0));
            site.step(Instant::from_millis(ms));
        }
        assert_eq!(site.output_milliwatts(), 2000 * W);
        // The last reading was at 1950 ms. It counts until 2450 ms, so the
        // output goes on rising until then, and falls from the step after.
        run(&mut site, 2100, 2400);
        assert_eq!(site.output_milliwatts(), 2400 * W);
        assert!(matches!(
            site.report(Instant::from_millis(2450)),
            Report::Fresh(_)
        ));
        site.step(Instant::from_millis(2500));
        assert_eq!(site.output_milliwatts(), 2300 * W);
        assert_eq!(site.report(Instant::from_millis(2500)), Report::Silent);
        run(&mut site, 2600, 4800);
        assert_eq!(site.output_milliwatts(), 0);
        // Still asked, at 0 W, so the heartbeat keeps going.
        assert_eq!(ends.commands.borrow().output_mw, 0);
        assert_eq!(ends.commands.borrow().beat, 48);
        // The last state of charge read is still there for telemetry.
        assert_eq!(site.soc(), Some(START));
    }

    #[test]
    fn a_modbus_battery_that_never_answered_stays_at_0() {
        let (mut site, ends) = modbus_site();
        site.offer(&lease(1, 3000), Instant::ZERO).unwrap();
        run(&mut site, 100, 3000);
        assert_eq!(site.output_milliwatts(), 0);
        assert_eq!(ends.commands.borrow().output_mw, 0);
        assert_eq!(site.soc(), None);
        assert_eq!(site.report(Instant::from_millis(3000)), Report::Silent);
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
        assert!(site.soc().unwrap() < START, "the battery discharged");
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
