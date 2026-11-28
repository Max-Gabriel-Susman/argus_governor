//! Dispatch: from the lease's setpoint to what the battery is told, within the
//! battery's limits.
//!
//! The setpoint is held to the power limits, then to the state-of-charge
//! window: no discharging at or below the floor, no charging at or above the
//! ceiling. Without a lease, or without a known state of charge, the target is
//! 0 W. The output then moves toward the target no faster than the ramp limit,
//! so a lapsed lease ramps the battery down to 0 W at the fastest rate
//! allowed, rather than dropping it at once.
//!
//! The limits come with the node's image. Nothing that arrives over a link
//! changes them, so even a forged lease can't command more than they allow.

use crate::time::Instant;
use crate::units::{Soc, Watts};

/// The battery's limits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The most the battery may discharge, in watts.
    pub max_discharge: u32,
    /// The most it may charge, in watts.
    pub max_charge: u32,
    /// No discharging at or below this state of charge.
    pub soc_floor: Soc,
    /// No charging at or above this one.
    pub soc_ceiling: Soc,
    /// The fastest the output may change, in watts per second, either way.
    pub max_ramp: u32,
}

/// Moves the battery's output toward the target the lease and the limits
/// allow.
#[derive(Debug)]
pub struct Dispatch {
    limits: Limits,
    /// In milliwatts, so ramp steps too small to show in watts still add up.
    output_mw: i64,
    /// When the output was last moved.
    last: Instant,
}

impl Dispatch {
    /// Starts at 0 W at `now`.
    pub fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            output_mw: 0,
            last: now,
        }
    }

    /// The output the battery was last told, in whole watts.
    pub fn output(&self) -> Watts {
        // In range: the output only ever moves toward a target, and targets
        // are i32 watts.
        Watts((self.output_mw / 1000) as i32)
    }

    /// The output in milliwatts, as the ramp counts it.
    pub fn output_milliwatts(&self) -> i64 {
        self.output_mw
    }

    /// Where the output is headed: the lease's setpoint within the power
    /// limits and the state-of-charge window, or 0 W without a lease or a
    /// known state of charge.
    pub fn target(&self, setpoint: Option<Watts>, soc: Option<Soc>) -> Watts {
        let (Some(setpoint), Some(soc)) = (setpoint, soc) else {
            return Watts::ZERO;
        };
        let lowest = -i64::from(self.limits.max_charge);
        let highest = i64::from(self.limits.max_discharge);
        let mut watts = i64::from(setpoint.0).clamp(lowest, highest);
        if soc <= self.limits.soc_floor {
            watts = watts.min(0);
        }
        if soc >= self.limits.soc_ceiling {
            watts = watts.max(0);
        }
        // In range: `watts` lies between the setpoint and zero.
        Watts(watts as i32)
    }

    /// Moves the output toward the target, at most as far as the ramp limit
    /// allows for the time since the last step, and returns it.
    pub fn step(&mut self, now: Instant, setpoint: Option<Watts>, soc: Option<Soc>) -> Watts {
        let target_mw = i64::from(self.target(setpoint, soc).0) * 1000;
        let elapsed = now.saturating_duration_since(self.last);
        let elapsed_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        // Watts per second times microseconds, divided by 1000, is milliwatts.
        let allowed = u64::from(self.limits.max_ramp).saturating_mul(elapsed_us) / 1000;
        let allowed_mw = i64::try_from(allowed).unwrap_or(i64::MAX);
        self.output_mw += (target_mw - self.output_mw).clamp(-allowed_mw, allowed_mw);
        // A clock that steps backwards moves nothing, and doesn't let the next
        // step make up the difference either.
        self.last = self.last.max(now);
        self.output()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        max_discharge: 5_000,
        max_charge: 4_000,
        soc_floor: Soc::from_permille(100),
        soc_ceiling: Soc::from_permille(900),
        max_ramp: 1_000,
    };
    const HALF: Option<Soc> = Some(Soc::from_permille(500));

    fn at(ms: u64) -> Instant {
        Instant::from_millis(ms)
    }

    #[test]
    fn it_starts_at_zero() {
        assert_eq!(Dispatch::new(LIMITS, at(0)).output(), Watts::ZERO);
    }

    #[test]
    fn no_lease_or_no_state_of_charge_means_zero() {
        let dispatch = Dispatch::new(LIMITS, at(0));
        assert_eq!(dispatch.target(None, HALF), Watts::ZERO);
        assert_eq!(dispatch.target(Some(Watts(3_000)), None), Watts::ZERO);
    }

    #[test]
    fn the_setpoint_is_held_to_the_power_limits() {
        let dispatch = Dispatch::new(LIMITS, at(0));
        assert_eq!(dispatch.target(Some(Watts(3_000)), HALF), Watts(3_000));
        assert_eq!(dispatch.target(Some(Watts(9_000)), HALF), Watts(5_000));
        assert_eq!(dispatch.target(Some(Watts(-9_000)), HALF), Watts(-4_000));
        let extreme = dispatch.target(Some(Watts(i32::MIN)), HALF);
        assert_eq!(extreme, Watts(-4_000));
    }

    #[test]
    fn no_discharging_at_or_below_the_floor() {
        let dispatch = Dispatch::new(LIMITS, at(0));
        let floor = Some(LIMITS.soc_floor);
        assert_eq!(dispatch.target(Some(Watts(3_000)), floor), Watts::ZERO);
        assert_eq!(dispatch.target(Some(Watts(-3_000)), floor), Watts(-3_000));
    }

    #[test]
    fn no_charging_at_or_above_the_ceiling() {
        let dispatch = Dispatch::new(LIMITS, at(0));
        let full = Some(Soc::FULL);
        assert_eq!(dispatch.target(Some(Watts(-3_000)), full), Watts::ZERO);
        assert_eq!(dispatch.target(Some(Watts(3_000)), full), Watts(3_000));
    }

    #[test]
    fn the_output_ramps_no_faster_than_the_limit() {
        let mut dispatch = Dispatch::new(LIMITS, at(0));
        let up = Some(Watts(3_000));
        assert_eq!(dispatch.step(at(0), up, HALF), Watts::ZERO);
        assert_eq!(dispatch.step(at(500), up, HALF), Watts(500));
        assert_eq!(dispatch.step(at(1_000), up, HALF), Watts(1_000));
        assert_eq!(dispatch.step(at(5_000), up, HALF), Watts(3_000));
        // Down through zero to charging, at the same rate.
        let down = Some(Watts(-1_000));
        assert_eq!(dispatch.step(at(6_000), down, HALF), Watts(2_000));
        assert_eq!(dispatch.step(at(9_500), down, HALF), Watts(-1_000));
    }

    #[test]
    fn small_steps_add_up() {
        // 3 W/s in steps of 100 ms is 0.3 W a step: nothing, counted in
        // whole watts. Counted in milliwatts, it's 3 W after a second.
        let limits = Limits {
            max_ramp: 3,
            ..LIMITS
        };
        let mut dispatch = Dispatch::new(limits, at(0));
        for ms in (100..=1_000).step_by(100) {
            dispatch.step(at(ms), Some(Watts(3_000)), HALF);
        }
        assert_eq!(dispatch.output(), Watts(3));
    }

    #[test]
    fn a_clock_that_steps_back_moves_nothing() {
        let mut dispatch = Dispatch::new(LIMITS, at(0));
        let up = Some(Watts(3_000));
        assert_eq!(dispatch.step(at(1_000), up, HALF), Watts(1_000));
        assert_eq!(dispatch.step(at(400), up, HALF), Watts(1_000));
        // Counted from 1 s, not from 0.4 s.
        assert_eq!(dispatch.step(at(1_500), up, HALF), Watts(1_500));
    }
}
