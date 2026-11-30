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
//! Each step moves the output by the ramp for the time since the last one.
//! Away from 0, that time is capped at about two control loop periods, so a
//! step that comes late, after a stalled loop, can't jump the output by
//! several seconds' worth of ramp. Toward 0 it isn't capped: a late step
//! takes the output as far toward 0 as the time that really passed allows.
//!
//! Reactive power follows the same pattern. The lease's reactive setpoint is
//! held to the inverter's injection and absorption limits, and it's 0 var
//! without a lease or a known state of charge; the state-of-charge window
//! leaves it alone, since it moves no energy. Real and reactive power share
//! the inverter's apparent-power rating, and reactive power yields: at every
//! step it gets what the rating leaves beside the real output, even if that
//! means falling toward 0 faster than the ramp. Real power is held to the
//! rating as well, so together they never exceed it.
//!
//! The limits come with the node's image. Nothing that arrives over a link
//! changes them, so even a forged lease can't command more than they allow.

use core::time::Duration;

use crate::time::Instant;
use crate::units::{Soc, Vars, Watts};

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
    /// The most reactive power the inverter may inject, in vars.
    pub max_inject: u32,
    /// The most it may absorb, in vars.
    pub max_absorb: u32,
    /// The inverter's apparent-power rating, in volt-amperes. Real and
    /// reactive power together, the square root of the sum of their squares,
    /// never exceed it.
    pub max_apparent: u32,
    /// The fastest the output may change, in watts per second, either way.
    /// Reactive power moves at the same rate, in vars per second.
    pub max_ramp: u32,
    /// The most time one step counts for when it moves an output away from
    /// 0: about two control loop periods. A step after a stall moves an
    /// output away from 0 by at most this much time's ramp. Toward 0, every
    /// step counts all the time since the last one.
    pub max_step_interval: Duration,
}

/// Moves the battery's output toward the target the lease and the limits
/// allow.
#[derive(Debug)]
pub struct Dispatch {
    limits: Limits,
    /// In milliwatts, so ramp steps too small to show in watts still add up.
    output_mw: i64,
    /// The reactive output, in millivars.
    output_mvar: i64,
    /// When the output was last moved.
    last: Instant,
}

impl Dispatch {
    /// Starts at 0 W at `now`.
    pub fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            output_mw: 0,
            output_mvar: 0,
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

    /// The reactive output the inverter was last told, in whole vars.
    pub fn reactive_output(&self) -> Vars {
        // In range: like the real output, it only moves toward targets that
        // are i32 vars, or toward 0.
        Vars((self.output_mvar / 1000) as i32)
    }

    /// The reactive output in millivars, as the ramp counts it.
    pub fn output_millivars(&self) -> i64 {
        self.output_mvar
    }

    /// Where the output is headed: the lease's setpoint within the power
    /// limits and the state-of-charge window, or 0 W without a lease or a
    /// known state of charge.
    pub fn target(&self, setpoint: Option<Watts>, soc: Option<Soc>) -> Watts {
        let (Some(setpoint), Some(soc)) = (setpoint, soc) else {
            return Watts::ZERO;
        };
        // The rating bounds real power too, whatever the other limits say.
        let lowest = -i64::from(self.limits.max_charge.min(self.limits.max_apparent));
        let highest = i64::from(self.limits.max_discharge.min(self.limits.max_apparent));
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

    /// Where the reactive output is headed before the rating is shared out:
    /// the lease's reactive setpoint within the injection and absorption
    /// limits, or 0 var without a lease or a known state of charge.
    pub fn reactive_target(&self, reactive: Option<Vars>, soc: Option<Soc>) -> Vars {
        let (Some(reactive), Some(_)) = (reactive, soc) else {
            return Vars::ZERO;
        };
        let lowest = -i64::from(self.limits.max_absorb);
        let highest = i64::from(self.limits.max_inject);
        // In range: the result lies between the setpoint and zero.
        Vars(i64::from(reactive.0).clamp(lowest, highest) as i32)
    }

    /// Moves the outputs toward their targets, at most as far as the ramp
    /// limit allows for the time since the last step, and returns the real
    /// output. Away from 0, that time is capped at `max_step_interval`.
    /// Reactive power gets what the rating leaves beside the real output.
    pub fn step(
        &mut self,
        now: Instant,
        setpoint: Option<Watts>,
        reactive: Option<Vars>,
        soc: Option<Soc>,
    ) -> Watts {
        let target_mw = i64::from(self.target(setpoint, soc).0) * 1000;
        let elapsed = now.saturating_duration_since(self.last);
        let allowed = self.ramp_for(elapsed);
        let away = self.ramp_for(elapsed.min(self.limits.max_step_interval));
        self.output_mw = ramp(self.output_mw, target_mw, allowed, away);
        // Then reactive power, by the same number of millivars, within the
        // room the rating leaves beside the real output just set. If the real
        // output has grown into that room, the reactive output drops back at
        // once.
        let room = self.reactive_room();
        let target_mvar = i64::from(self.reactive_target(reactive, soc).0) * 1000;
        let target_mvar = target_mvar.clamp(-room, room);
        self.output_mvar = ramp(self.output_mvar, target_mvar, allowed, away);
        self.output_mvar = self.output_mvar.clamp(-room, room);
        // A clock that steps backwards moves nothing, and doesn't let the next
        // step make up the difference either.
        self.last = self.last.max(now);
        self.output()
    }

    /// The reactive power the rating leaves beside the real output, in
    /// millivars: none once the real output reaches the rating.
    fn reactive_room(&self) -> i64 {
        let rating = u128::from(self.limits.max_apparent) * 1000;
        let real = u128::from(self.output_mw.unsigned_abs());
        let left = (rating * rating).saturating_sub(real * real);
        // In range: at most the rating, a u32 times 1000.
        left.isqrt() as i64
    }

    /// How far the ramp limit lets an output move in `elapsed`, in
    /// milliwatts, or millivars.
    fn ramp_for(&self, elapsed: Duration) -> i64 {
        let elapsed_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        // Watts per second times microseconds, divided by 1000, is milliwatts.
        let allowed = u64::from(self.limits.max_ramp).saturating_mul(elapsed_us) / 1000;
        i64::try_from(allowed).unwrap_or(i64::MAX)
    }
}

/// Moves `output` toward `target` by at most `allowed`, and ends it no more
/// than `away` further from 0 than it started: `away` past it if it starts at
/// 0 or crosses it. So a move toward 0 gets all of `allowed`, and a move
/// through 0 gets what's left of `allowed` past it, up to `away`.
fn ramp(output: i64, target: i64, allowed: i64, away: i64) -> i64 {
    let moved = output + (target - output).clamp(-allowed, allowed);
    let reach = if moved.signum() == output.signum() {
        output.abs().saturating_add(away)
    } else {
        away
    };
    moved.clamp(-reach, reach)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        max_discharge: 5_000,
        max_charge: 4_000,
        soc_floor: Soc::from_permille(100),
        soc_ceiling: Soc::from_permille(900),
        max_inject: 2_200,
        max_absorb: 1_250,
        max_apparent: 5_000,
        max_ramp: 1_000,
        // An hour, so it never matters in the tests that step far apart to
        // show the other limits. The stall tests use `CAPPED`.
        max_step_interval: Duration::from_secs(3_600),
    };
    /// Two 100 ms loop periods, as in the gateway.
    const CAPPED: Limits = Limits {
        max_step_interval: Duration::from_millis(200),
        ..LIMITS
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
        assert_eq!(dispatch.step(at(0), up, None, HALF), Watts::ZERO);
        assert_eq!(dispatch.step(at(500), up, None, HALF), Watts(500));
        assert_eq!(dispatch.step(at(1_000), up, None, HALF), Watts(1_000));
        assert_eq!(dispatch.step(at(5_000), up, None, HALF), Watts(3_000));
        // Down through zero to charging, at the same rate.
        let down = Some(Watts(-1_000));
        assert_eq!(dispatch.step(at(6_000), down, None, HALF), Watts(2_000));
        assert_eq!(dispatch.step(at(9_500), down, None, HALF), Watts(-1_000));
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
            dispatch.step(at(ms), Some(Watts(3_000)), None, HALF);
        }
        assert_eq!(dispatch.output(), Watts(3));
    }

    #[test]
    fn a_clock_that_steps_back_moves_nothing() {
        let mut dispatch = Dispatch::new(LIMITS, at(0));
        let up = Some(Watts(3_000));
        assert_eq!(dispatch.step(at(1_000), up, None, HALF), Watts(1_000));
        assert_eq!(dispatch.step(at(400), up, None, HALF), Watts(1_000));
        // Counted from 1 s, not from 0.4 s.
        assert_eq!(dispatch.step(at(1_500), up, None, HALF), Watts(1_500));
    }

    #[test]
    fn real_power_is_held_to_the_rating_too() {
        let limits = Limits {
            max_discharge: 9_000,
            ..LIMITS
        };
        let dispatch = Dispatch::new(limits, at(0));
        assert_eq!(dispatch.target(Some(Watts(9_000)), HALF), Watts(5_000));
    }

    #[test]
    fn reactive_power_is_held_to_its_limits() {
        let dispatch = Dispatch::new(LIMITS, at(0));
        let target = |vars, soc| dispatch.reactive_target(Some(Vars(vars)), soc);
        assert_eq!(target(1_000, HALF), Vars(1_000));
        assert_eq!(target(9_000, HALF), Vars(2_200));
        assert_eq!(target(-9_000, HALF), Vars(-1_250));
        assert_eq!(target(i32::MIN, HALF), Vars(-1_250));
        assert_eq!(dispatch.reactive_target(None, HALF), Vars::ZERO);
        assert_eq!(target(1_000, None), Vars::ZERO);
        // The state-of-charge window leaves it alone: it moves no energy.
        assert_eq!(target(-1_000, Some(Soc::EMPTY)), Vars(-1_000));
    }

    #[test]
    fn reactive_power_ramps_like_real_power() {
        let mut dispatch = Dispatch::new(LIMITS, at(0));
        let inject = Some(Vars(2_000));
        dispatch.step(at(500), None, inject, HALF);
        assert_eq!(dispatch.reactive_output(), Vars(500));
        dispatch.step(at(5_000), None, inject, HALF);
        assert_eq!(dispatch.reactive_output(), Vars(2_000));
        // Without a reactive setpoint, back toward 0 var at the same rate.
        dispatch.step(at(6_000), None, None, HALF);
        assert_eq!(dispatch.reactive_output(), Vars(1_000));
    }

    #[test]
    fn reactive_power_gets_what_the_rating_leaves() {
        let mut dispatch = Dispatch::new(LIMITS, at(0));
        let inject = Some(Vars(2_200));
        // At 3 kW, the 5 kVA rating leaves 4 kvar, so all 2.2 kvar fit.
        dispatch.step(at(10_000), Some(Watts(3_000)), inject, HALF);
        assert_eq!(dispatch.reactive_output(), Vars(2_200));
        // At 4.8 kW it leaves 1.4 kvar.
        dispatch.step(at(11_800), Some(Watts(4_800)), inject, HALF);
        assert_eq!(dispatch.output(), Watts(4_800));
        assert_eq!(dispatch.reactive_output(), Vars(1_400));
        // 100 ms later the real output is 4.9 kW, which leaves 994 var. The
        // ramp alone would allow 100 var of the 406 to go, but the rest goes
        // too, in the same step.
        dispatch.step(at(11_900), Some(Watts(5_000)), inject, HALF);
        assert_eq!(dispatch.output(), Watts(4_900));
        assert_eq!(dispatch.reactive_output(), Vars(994));
        // At the full rating, there's none left.
        dispatch.step(at(12_000), Some(Watts(5_000)), inject, HALF);
        assert_eq!(dispatch.reactive_output(), Vars::ZERO);
    }

    #[test]
    fn steps_up_to_two_periods_apart_move_at_the_full_ramp() {
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        let up = Some(Watts(3_000));
        assert_eq!(dispatch.step(at(100), up, None, HALF), Watts(100));
        assert_eq!(dispatch.step(at(300), up, None, HALF), Watts(300));
        // 201 ms counts for 200 ms.
        assert_eq!(dispatch.step(at(501), up, None, HALF), Watts(500));
    }

    #[test]
    fn after_a_stall_the_output_moves_away_from_0_by_two_periods_worth() {
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        let up = Some(Watts(3_000));
        for ms in (100..=1_000).step_by(100) {
            dispatch.step(at(ms), up, None, HALF);
        }
        assert_eq!(dispatch.output(), Watts(1_000));
        // A 4 s stall: without the cap this step would reach 3000 W.
        assert_eq!(dispatch.step(at(5_000), up, None, HALF), Watts(1_200));
        // Charging is away from 0 too.
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        let down = Some(Watts(-3_000));
        assert_eq!(dispatch.step(at(5_000), down, None, HALF), Watts(-200));
    }

    #[test]
    fn after_a_stall_the_output_moves_toward_0_by_all_the_time_that_passed() {
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        let up = Some(Watts(3_000));
        for ms in (100..=3_000).step_by(100) {
            dispatch.step(at(ms), up, None, HALF);
        }
        assert_eq!(dispatch.output(), Watts(3_000));
        // A 2 s stall, and the lease gone: down by 2000 W at once.
        assert_eq!(dispatch.step(at(5_000), None, None, HALF), Watts(1_000));
        // Toward a lower setpoint on the same side, likewise.
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        for ms in (100..=3_000).step_by(100) {
            dispatch.step(at(ms), up, None, HALF);
        }
        let lower = Some(Watts(500));
        assert_eq!(dispatch.step(at(6_000), lower, None, HALF), Watts(500));
    }

    #[test]
    fn through_0_after_a_stall_the_far_side_gets_two_periods_worth() {
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        for ms in (100..=1_000).step_by(100) {
            dispatch.step(at(ms), Some(Watts(3_000)), None, HALF);
        }
        let down = Some(Watts(-3_000));
        // 3 s: 1000 W of it down to 0 W, and then 200 W of charging, not 2000.
        assert_eq!(dispatch.step(at(4_000), down, None, HALF), Watts(-200));
        // With less time than it takes to reach 0 W, it stops short of it.
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        for ms in (100..=1_000).step_by(100) {
            dispatch.step(at(ms), Some(Watts(3_000)), None, HALF);
        }
        assert_eq!(dispatch.step(at(1_900), down, None, HALF), Watts(100));
        // And with a little time left past 0 W, it gets only that much.
        assert_eq!(dispatch.step(at(2_050), down, None, HALF), Watts(-50));
    }

    #[test]
    fn after_a_stall_reactive_power_is_held_the_same_way() {
        let mut dispatch = Dispatch::new(CAPPED, at(0));
        let inject = Some(Vars(2_000));
        for ms in (100..=1_000).step_by(100) {
            dispatch.step(at(ms), None, inject, HALF);
        }
        assert_eq!(dispatch.reactive_output(), Vars(1_000));
        // Away from 0 var: 200 var for a 4 s stall.
        dispatch.step(at(5_000), None, inject, HALF);
        assert_eq!(dispatch.reactive_output(), Vars(1_200));
        // Toward 0 var: all of a 1 s stall.
        dispatch.step(at(6_000), None, None, HALF);
        assert_eq!(dispatch.reactive_output(), Vars(200));
        // Through 0 var to absorbing: what's left past it, up to 200 var.
        dispatch.step(at(9_000), None, Some(Vars(-1_000)), HALF);
        assert_eq!(dispatch.reactive_output(), Vars(-200));
    }
}
