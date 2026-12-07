//! A simulated battery for the bench: an energy store with no losses and no
//! limits of its own, so everything that keeps it in bounds is the core's.
//! The gateway runs one when it keeps the controller itself, and the node
//! when its configuration says to simulate the battery.

use core::time::Duration;

use governor_core::units::Soc;

/// Nanojoules in a watt-hour. Milliwatts times microseconds is nanojoules, so
/// the energy count is exact for any step.
const NJ_PER_WH: i64 = 3_600 * 1_000_000_000;

pub struct SimBattery {
    capacity_nj: i64,
    energy_nj: i64,
}

impl SimBattery {
    /// A battery of `capacity_wh`, up to 2.5 MWh, charged to `soc`.
    pub fn new(capacity_wh: u32, soc: Soc) -> Self {
        let capacity_nj = i64::from(capacity_wh.max(1)).saturating_mul(NJ_PER_WH);
        let energy_nj = i128::from(capacity_nj) * i128::from(soc.permille()) / 1000;
        Self {
            capacity_nj,
            // In range: soc is at most full.
            energy_nj: energy_nj as i64,
        }
    }

    /// Runs at `output_mw` for `elapsed`: positive discharges, negative
    /// charges. It stops at empty and at full.
    pub fn run(&mut self, output_mw: i64, elapsed: Duration) {
        let us = i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX);
        let energy_nj = output_mw.saturating_mul(us);
        self.energy_nj = self
            .energy_nj
            .saturating_sub(energy_nj)
            .clamp(0, self.capacity_nj);
    }

    pub fn soc(&self) -> Soc {
        let permille = i128::from(self.energy_nj) * 1000 / i128::from(self.capacity_nj);
        // In range: the energy is never above the capacity.
        Soc::from_permille(permille as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KW: i64 = 1_000_000;

    #[test]
    fn a_kilowatt_for_an_hour_is_a_kilowatt_hour() {
        let mut battery = SimBattery::new(10_000, Soc::from_permille(500));
        battery.run(KW, Duration::from_secs(3600));
        assert_eq!(battery.soc(), Soc::from_permille(400));
        battery.run(-2 * KW, Duration::from_secs(3600));
        assert_eq!(battery.soc(), Soc::from_permille(600));
    }

    #[test]
    fn small_steps_add_up() {
        // 1 kW for 3.6 s is 1 Wh, a tenth of this battery, in 1000 steps.
        let mut battery = SimBattery::new(10, Soc::from_permille(500));
        for _ in 0..1000 {
            battery.run(KW, Duration::from_micros(3600));
        }
        assert_eq!(battery.soc(), Soc::from_permille(400));
    }

    #[test]
    fn it_stops_at_empty_and_at_full() {
        let mut battery = SimBattery::new(10_000, Soc::from_permille(500));
        battery.run(5 * KW, Duration::from_secs(10 * 3600));
        assert_eq!(battery.soc(), Soc::EMPTY);
        battery.run(-5 * KW, Duration::from_secs(10 * 3600));
        assert_eq!(battery.soc(), Soc::FULL);
    }
}
