//! Model predictive dispatch, for `--dispatch mpc`. Simulated: the stand-in
//! host plans each site's real power over a horizon of fixed steps, and
//! leases the first step's setpoint for that step alone.
//!
//! The plan is a quadratic program (solved by `qp`): track the reference
//! (the held setpoint, or a profile of one setpoint per step), with a small
//! cost on each change, subject to the site's own protective limits as
//! constraints:
//!
//! - the power box, `max_charge` and `max_discharge`, each within the
//!   apparent-power rating;
//! - the ramp, no more change per step than `max_ramp` allows in one step,
//!   starting from the site's latest output;
//! - the state-of-charge window, `soc_floor` and `soc_ceiling` drawn in by a
//!   margin, with the state of charge predicted from each step's energy and
//!   the battery's capacity.
//!
//! The limits are the node's own (`governor_node::site::LIMITS`), the same
//! constants the site's dispatch clamps to, so the plan works inside the
//! clamp instead of running into it. The solver's answer is then held to the
//! constraints step by step, in whole watts, by `hold`: the solver is never
//! trusted for feasibility. Where the ramp can't be kept without breaking
//! the box or the window (a site discharging hard just above its floor),
//! the ramp gives way, since the site's own ramp limit still governs how
//! fast its output moves; the box and the window never do. So every planned
//! setpoint is one the site's dispatch passes unchanged, as long as the
//! state of charge stays within the margin of its prediction.
//!
//! Reactive power isn't planned: each step's reactive setpoint is the held
//! one, within the injection and absorption limits and the room the rating
//! leaves beside the step's real power, as the site shares it out. So the
//! site doesn't cut that either.
//!
//! `Leaser` turns plans into leases on a grid of steps shared by every
//! connection: at each step's start it plans again from the site's latest
//! telemetry (a receding horizon), and leases the first setpoint with a
//! duration that runs to the end of the step plus a margin. It renews the
//! lease twice more within the step, each time with the duration left. A
//! site that loses the host keeps the step's setpoint until the margin runs
//! out, then falls back to 0 W, as with any lapsed lease. Without a recent
//! sample from the site there is nothing to plan from, so the lease offers
//! 0 W.

use std::sync::Arc;
use std::time::Duration;

use governor_core::dispatch::Limits;

use crate::qp;

/// The defaults for the command line.
pub const STEP_MS: u32 = 2_000;
pub const MARGIN_MS: u32 = 1_000;
pub const HORIZON: usize = 30;
pub const SOC_MARGIN: u16 = 10;
/// A sample older than this is too old to plan from.
pub const STALE_MS: u64 = 5_000;
/// The cost of a change between steps, against tracking error, both in
/// units of the rating.
pub const SMOOTHING: f64 = 0.1;

/// What a plan is made against: the site's limits and battery, and the
/// steps.
#[derive(Clone, Debug)]
pub struct Plant {
    limits: Limits,
    capacity_wh: u32,
    step: Duration,
    horizon: usize,
    soc_margin: u16,
    smoothing: f64,
}

/// Where the site stands, from its latest sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub soc_permille: u16,
    pub output_w: i32,
}

/// A plan: one real setpoint per step, and the state of charge predicted at
/// the end of each.
#[derive(Clone, Debug)]
pub struct Plan {
    pub setpoints_w: Vec<i32>,
    pub soc_permille: Vec<f64>,
    /// Whether the solver met its tolerance. Either way the setpoints are
    /// within the constraints.
    pub converged: bool,
    pub iterations: u32,
    /// The steps where the ramp gave way to the box or the window.
    pub ramp_relaxed: usize,
}

impl Plant {
    pub fn new(
        limits: Limits,
        capacity_wh: u32,
        step: Duration,
        horizon: usize,
        soc_margin: u16,
    ) -> Result<Self, String> {
        if capacity_wh == 0 {
            return Err("the capacity must be at least 1 Wh".into());
        }
        if step.is_zero() {
            return Err("the step must be longer than 0".into());
        }
        if !(1..=200).contains(&horizon) {
            return Err("the horizon must be 1 to 200 steps".into());
        }
        let floor = u32::from(limits.soc_floor.permille()) + u32::from(soc_margin);
        let ceiling = u32::from(limits.soc_ceiling.permille());
        if floor + u32::from(soc_margin) >= ceiling {
            return Err(format!(
                "a state-of-charge margin of {soc_margin} permille leaves no window between the floor and the ceiling"
            ));
        }
        Ok(Self {
            limits,
            capacity_wh,
            step,
            horizon,
            soc_margin,
            smoothing: SMOOTHING,
        })
    }

    pub fn horizon(&self) -> usize {
        self.horizon
    }

    #[cfg(test)]
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The real power the site's dispatch lets through, as its clamp
    /// computes it: each power limit within the rating.
    pub fn real_range(&self) -> (i32, i32) {
        let low = self.limits.max_charge.min(self.limits.max_apparent);
        let high = self.limits.max_discharge.min(self.limits.max_apparent);
        // In range: each is at most a u32 that fits the site's i32 setpoints;
        // a limit beyond i32 would make the site's clamp meaningless anyway.
        (
            -(low.min(i32::MAX as u32) as i32),
            high.min(i32::MAX as u32) as i32,
        )
    }

    /// The most the output can change in one step.
    pub fn ramp_per_step(&self) -> f64 {
        f64::from(self.limits.max_ramp) * self.step.as_secs_f64()
    }

    /// The state of charge one watt for one step moves, in permille.
    pub fn permille_per_watt_step(&self) -> f64 {
        self.step.as_secs_f64() / 3600.0 * 1000.0 / f64::from(self.capacity_wh)
    }

    /// The window the plan keeps to: the site's, drawn in by the margin.
    pub fn soc_window(&self) -> (f64, f64) {
        (
            f64::from(self.limits.soc_floor.permille()) + f64::from(self.soc_margin),
            f64::from(self.limits.soc_ceiling.permille()) - f64::from(self.soc_margin),
        )
    }

    /// Plans from `state` against `reference_w`, one setpoint per step of
    /// the horizon.
    pub fn plan(&self, state: State, reference_w: &[i32]) -> Plan {
        assert_eq!(reference_w.len(), self.horizon, "one reference per step");
        let solution = qp::solve(&self.problem(state, reference_w), &qp::Settings::default());
        let (low, high) = self.real_range();
        let scale = f64::from(high.max(-low).max(1));
        let wanted: Vec<f64> = solution.x.iter().map(|x| x * scale).collect();
        let (setpoints_w, soc_permille, ramp_relaxed) = self.hold(state, &wanted);
        Plan {
            setpoints_w,
            soc_permille,
            converged: solution.converged,
            iterations: solution.iterations,
            ramp_relaxed,
        }
    }

    /// The quadratic program, in units of the larger power limit so its
    /// numbers are about 1.
    fn problem(&self, state: State, reference_w: &[i32]) -> qp::Problem {
        let n = self.horizon;
        let (low, high) = self.real_range();
        let scale = f64::from(high.max(-low).max(1));
        let before = f64::from(state.output_w) / scale;
        let lambda = self.smoothing;

        // Cost: the sum of (x_k - r_k)^2, plus lambda times the sum of
        // (x_k - x_{k-1})^2 with x_{-1} the output now. As x'Px / 2 + q'x:
        // P = 2 (I + lambda L), L the path's Laplacian with the first
        // node tied to the fixed output.
        let mut p = vec![0.0; n * n];
        let mut q = vec![0.0; n];
        for k in 0..n {
            let links = if k + 1 < n { 2.0 } else { 1.0 };
            p[k * n + k] = 2.0 * (1.0 + lambda * links);
            if k + 1 < n {
                p[k * n + k + 1] = -2.0 * lambda;
                p[(k + 1) * n + k] = -2.0 * lambda;
            }
            let reference = f64::from(reference_w[k].clamp(low, high)) / scale;
            q[k] = -2.0 * reference;
        }
        q[0] -= 2.0 * lambda * before;

        // The window's floor and ceiling, drawn in by the margin. A state of
        // charge already beyond one may not move further out, and the box
        // allows no discharging below the floor (or charging above the
        // ceiling) at all, as `hold` will: otherwise the plan could charge
        // first to discharge later from below the floor, which the site
        // would cut.
        let s0 = f64::from(state.soc_permille);
        let (floor, ceiling) = self.soc_window();
        let high = if s0 < floor { 0 } else { high };
        let low = if s0 > ceiling { 0 } else { low };
        let (floor, ceiling) = (floor.min(s0), ceiling.max(s0));

        let mut a = Vec::with_capacity(3 * n * n);
        let (mut l, mut u) = (Vec::with_capacity(3 * n), Vec::with_capacity(3 * n));
        let mut row = |coefficients: &[(usize, f64)], lower: f64, upper: f64| {
            let norm = coefficients.iter().map(|(_, c)| c * c).sum::<f64>().sqrt();
            let mut dense = vec![0.0; n];
            for &(j, c) in coefficients {
                dense[j] = c / norm;
            }
            a.extend(dense);
            l.push(lower / norm);
            u.push(upper.max(lower) / norm);
        };
        // The power box.
        for k in 0..n {
            row(&[(k, 1.0)], f64::from(low) / scale, f64::from(high) / scale);
        }
        // The ramp, from the output now.
        let ramp = self.ramp_per_step() / scale;
        row(&[(0, 1.0)], before - ramp, before + ramp);
        for k in 1..n {
            row(&[(k, 1.0), (k - 1, -1.0)], -ramp, ramp);
        }
        // The window: s_k = s_0 - c * scale * (x_0 + ... + x_k).
        let c = self.permille_per_watt_step() * scale;
        for k in 0..n {
            let coefficients: Vec<(usize, f64)> = (0..=k).map(|j| (j, 1.0)).collect();
            row(&coefficients, (s0 - ceiling) / c, (s0 - floor) / c);
        }
        qp::Problem { p, q, a, l, u }
    }

    /// Holds the solver's answer to the constraints, step by step in whole
    /// watts, and predicts the state of charge as it goes. Discharging is
    /// allowed only as far as stays at or above the window's floor, charging
    /// only as far as stays at or below its ceiling, so a state of charge
    /// outside the window is never pushed further out, and every setpoint is
    /// inside the power box. The ramp holds too, unless it can't without
    /// breaking one of those.
    fn hold(&self, state: State, wanted: &[f64]) -> (Vec<i32>, Vec<f64>, usize) {
        let (low, high) = self.real_range();
        let (floor, ceiling) = self.soc_window();
        let c = self.permille_per_watt_step();
        let ramp = self.ramp_per_step();
        let mut soc = f64::from(state.soc_permille);
        let mut before = f64::from(state.output_w);
        let mut setpoints = Vec::with_capacity(wanted.len());
        let mut predicted = Vec::with_capacity(wanted.len());
        let mut relaxed = 0;
        for &want in wanted {
            let discharge_room = ((soc - floor) / c).max(0.0);
            let charge_room = ((ceiling - soc) / c).max(0.0);
            let lower = f64::from(low).max(-charge_room);
            let upper = f64::from(high).min(discharge_room);
            // Both include 0, so whole watts always fit between them.
            let (mut lower_w, mut upper_w) = (lower.ceil(), upper.floor());
            let (ramp_lower, ramp_upper) = (
                lower.max(before - ramp).ceil(),
                upper.min(before + ramp).floor(),
            );
            if ramp_lower <= ramp_upper {
                (lower_w, upper_w) = (ramp_lower, ramp_upper);
            } else {
                relaxed += 1;
            }
            let setpoint = want.round().clamp(lower_w, upper_w);
            soc -= c * setpoint;
            before = setpoint;
            // In range: between two bounds that are within the power box.
            setpoints.push(setpoint as i32);
            predicted.push(soc);
        }
        (setpoints, predicted, relaxed)
    }

    /// A step's reactive setpoint: the held one within the injection and
    /// absorption limits and the room the rating leaves beside the step's
    /// real power, from where it starts (`before`) to where it ends.
    pub fn reactive(&self, reference_var: i32, before_w: i32, after_w: i32) -> i32 {
        let real = u64::from(before_w.unsigned_abs().max(after_w.unsigned_abs()));
        let rating = u64::from(self.limits.max_apparent);
        let room = (rating * rating).saturating_sub(real * real).isqrt();
        let inject = u64::from(self.limits.max_inject).min(room);
        let absorb = u64::from(self.limits.max_absorb).min(room);
        // In range: both are at most the rating, a u32 that fits i32 for
        // any site whose setpoints are i32.
        reference_var.clamp(-(absorb as i32), inject as i32)
    }
}

/// How `Leaser` paces its leases and plans, shared by every connection.
#[derive(Clone, Debug)]
pub struct Config {
    pub plant: Plant,
    pub step_ms: u32,
    pub margin_ms: u32,
    /// One real setpoint per step, repeated, in place of the held setpoint.
    pub profile: Option<Arc<[i32]>>,
    pub stale_ms: u64,
}

impl Config {
    /// The reference for the horizon that starts at step `step`: the
    /// profile from there, or the held setpoint throughout.
    pub fn reference(&self, step: u64, held_w: i32) -> Vec<i32> {
        let n = self.plant.horizon();
        match &self.profile {
            Some(profile) => (0..n as u64)
                .map(|k| profile[((step + k) % profile.len() as u64) as usize])
                .collect(),
            None => vec![held_w; n],
        }
    }
}

/// A profile from its file: one real setpoint per step, in watts, a line
/// each. Blank lines and lines starting with `#` are skipped.
pub fn read_profile(text: &str) -> Result<Vec<i32>, String> {
    let mut profile = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let watts = line.parse().map_err(|_| {
            format!(
                "line {}: {line:?} isn't a whole number of watts",
                number + 1
            )
        })?;
        profile.push(watts);
    }
    if profile.is_empty() {
        return Err("no setpoints in it".into());
    }
    Ok(profile)
}

/// One lease to send.
#[derive(Clone, Debug, PartialEq)]
pub struct Lease {
    pub setpoint_w: i32,
    pub setpoint_var: i32,
    pub duration_ms: u32,
    pub step: u64,
    /// The plan this lease starts, if it starts one.
    pub planned: Option<Planned>,
}

/// What a new plan says, for the log.
#[derive(Clone, Debug, PartialEq)]
pub enum Planned {
    /// No sample recent enough to plan from: 0 W.
    NoTelemetry,
    Plan {
        state: State,
        reference_w: i32,
        setpoints_w: Vec<i32>,
        soc_end_permille: f64,
        converged: bool,
        iterations: u32,
        ramp_relaxed: usize,
    },
}

/// One connection's leases under model predictive dispatch. Times are
/// milliseconds since the host started, the origin of the step grid.
#[derive(Debug)]
pub struct Leaser {
    config: Arc<Config>,
    /// The latest live sample, and when it arrived.
    observed: Option<(u64, State)>,
    /// The step the current setpoints are for, and the setpoints.
    current: Option<(u64, i32, i32)>,
    replan: bool,
    next_ms: u64,
}

impl Leaser {
    /// Starts with a lease due at once.
    pub fn new(config: Arc<Config>, now_ms: u64) -> Self {
        Self {
            config,
            observed: None,
            current: None,
            replan: true,
            next_ms: now_ms,
        }
    }

    /// When the next lease is due.
    pub fn due_ms(&self) -> u64 {
        self.next_ms
    }

    /// A live sample from the site, arriving at `now_ms`. Replays are old
    /// news and don't count.
    pub fn observe(&mut self, now_ms: u64, state: State) {
        self.observed = Some((now_ms, state));
    }

    /// The held setpoints changed: plan again and lease at once.
    pub fn reference_changed(&mut self, now_ms: u64) {
        self.replan = true;
        self.next_ms = now_ms;
    }

    /// The lease due at `now_ms`, with the held setpoints `held`. It plans
    /// first at the start of each step, or when the setpoints changed.
    pub fn lease(&mut self, now_ms: u64, held_w: i32, held_var: i32) -> Lease {
        let step_ms = u64::from(self.config.step_ms);
        let step = now_ms / step_ms;
        let start = step * step_ms;
        let mut planned = None;
        if self.replan || self.current.is_none_or(|(at, _, _)| at != step) {
            let (setpoint_w, setpoint_var, report) = self.plan(now_ms, step, held_w, held_var);
            self.current = Some((step, setpoint_w, setpoint_var));
            self.replan = false;
            planned = Some(report);
        }
        let (_, setpoint_w, setpoint_var) = self.current.expect("planned above");
        let end = start + step_ms;
        // In range: at most a step and the margin, both u32.
        let duration_ms = (end + u64::from(self.config.margin_ms) - now_ms) as u32;
        // The next renewal: the next third of the step after now, or the
        // next step's start.
        self.next_ms = (1..=3)
            .map(|third| start + third * step_ms / 3)
            .find(|&at| at > now_ms)
            .unwrap_or(end);
        Lease {
            setpoint_w,
            setpoint_var,
            duration_ms,
            step,
            planned,
        }
    }

    fn plan(&self, now_ms: u64, step: u64, held_w: i32, held_var: i32) -> (i32, i32, Planned) {
        let fresh = self
            .observed
            .filter(|(at, _)| now_ms.saturating_sub(*at) <= self.config.stale_ms);
        let Some((_, state)) = fresh else {
            return (0, 0, Planned::NoTelemetry);
        };
        let plant = &self.config.plant;
        let reference = self.config.reference(step, held_w);
        let plan = plant.plan(state, &reference);
        let setpoint_w = plan.setpoints_w[0];
        let setpoint_var = plant.reactive(held_var, state.output_w, setpoint_w);
        let report = Planned::Plan {
            state,
            reference_w: reference[0],
            setpoints_w: plan.setpoints_w.clone(),
            soc_end_permille: *plan.soc_permille.last().expect("a step at least"),
            converged: plan.converged,
            iterations: plan.iterations,
            ramp_relaxed: plan.ramp_relaxed,
        };
        (setpoint_w, setpoint_var, report)
    }
}

#[cfg(test)]
mod tests {
    use governor_core::dispatch::Dispatch;
    use governor_core::time::Instant;
    use governor_core::units::{Soc, Vars, Watts};
    use governor_node::site::{CAPACITY_WH, LIMITS};
    use proptest::prelude::*;

    use super::*;

    fn plant(capacity_wh: u32, horizon: usize) -> Plant {
        Plant::new(
            LIMITS,
            capacity_wh,
            Duration::from_millis(u64::from(STEP_MS)),
            horizon,
            SOC_MARGIN,
        )
        .unwrap()
    }

    /// Whether the site's own dispatch passes `setpoint` unchanged at every
    /// state of charge from `start` to `end`, each rounded the way that
    /// favours a cut: down when discharging, up when charging.
    fn passes(limits: &Limits, setpoint: i32, start: f64, end: f64) -> bool {
        let dispatch = Dispatch::new(*limits, Instant::from_millis(0));
        let lowest = start.min(end);
        let highest = start.max(end);
        let socs = [lowest.floor(), highest.ceil()];
        socs.iter().all(|&soc| {
            let soc = Soc::from_permille(soc.clamp(0.0, 1000.0) as u16);
            dispatch.target(Some(Watts(setpoint)), Some(soc)) == Watts(setpoint)
        })
    }

    #[test]
    fn the_node_s_limits_make_a_plant() {
        let plant = plant(CAPACITY_WH, HORIZON);
        assert_eq!(plant.real_range(), (-5000, 5000));
        assert_eq!(plant.ramp_per_step(), 2000.0);
        assert_eq!(plant.soc_window(), (110.0, 890.0));
    }

    #[test]
    fn a_plant_refuses_settings_that_leave_nothing_to_plan() {
        let step = Duration::from_secs(2);
        assert!(Plant::new(LIMITS, 0, step, 10, 10).is_err());
        assert!(Plant::new(LIMITS, 10, Duration::ZERO, 10, 10).is_err());
        assert!(Plant::new(LIMITS, 10, step, 0, 10).is_err());
        assert!(Plant::new(LIMITS, 10, step, 201, 10).is_err());
        // Floor 100, ceiling 900: a 400 permille margin meets in the middle.
        assert!(Plant::new(LIMITS, 10, step, 10, 400).is_err());
        assert!(Plant::new(LIMITS, 10, step, 10, 399).is_ok());
    }

    #[test]
    fn a_reference_the_site_already_holds_is_planned_as_is() {
        let plant = plant(CAPACITY_WH, HORIZON);
        let state = State {
            soc_permille: 500,
            output_w: 3000,
        };
        let plan = plant.plan(state, &[3000; HORIZON]);
        assert_eq!(plan.setpoints_w, vec![3000; HORIZON]);
        assert!(plan.converged);
        assert_eq!(plan.ramp_relaxed, 0);
    }

    #[test]
    fn a_step_in_the_reference_is_ramped_into_starting_before_it() {
        let plant = plant(CAPACITY_WH, 20);
        let mut reference = vec![0; 20];
        reference[10..].fill(5000);
        let plan = plant.plan(
            State {
                soc_permille: 500,
                output_w: 0,
            },
            &reference,
        );
        // 5000 W takes three steps of 2000 W at most, so the plan leaves
        // early to share the error out.
        assert!(plan.setpoints_w[9] > 0, "{:?}", plan.setpoints_w);
        assert_eq!(plan.setpoints_w[19], 5000, "{:?}", plan.setpoints_w);
        for pair in plan.setpoints_w.windows(2) {
            assert!((pair[1] - pair[0]).abs() <= 2000, "{:?}", plan.setpoints_w);
        }
    }

    #[test]
    fn a_reference_outside_the_box_is_planned_at_the_box() {
        let plant = plant(CAPACITY_WH, 10);
        let plan = plant.plan(
            State {
                soc_permille: 500,
                output_w: 5000,
            },
            &[9000; 10],
        );
        assert_eq!(plan.setpoints_w, vec![5000; 10]);
        let plan = plant.plan(
            State {
                soc_permille: 500,
                output_w: -5000,
            },
            &[-9000; 10],
        );
        assert_eq!(plan.setpoints_w, vec![-5000; 10]);
    }

    #[test]
    fn discharging_toward_the_floor_spreads_what_is_left_and_ends_on_the_margin() {
        // 20 Wh: 5000 W moves 139 permille a step. From 600 permille, full
        // discharge would cross the floor in four steps.
        let plant = plant(20, 12);
        let state = State {
            soc_permille: 600,
            output_w: 5000,
        };
        let plan = plant.plan(state, &[5000; 12]);
        let (floor, _) = plant.soc_window();
        let mut soc = 600.0;
        for (k, (&p, &end)) in plan.setpoints_w.iter().zip(&plan.soc_permille).enumerate() {
            assert!(
                end >= floor - 1e-9,
                "step {k} ends at {end}: {:?}",
                plan.setpoints_w
            );
            assert!(passes(plant.limits(), p, soc, end), "step {k}: {p} W cut");
            soc = end;
        }
        // Squared tracking error spreads the energy left above the margin
        // over the horizon, so the plan ends on the margin, discharging less
        // than asked all the way rather than all of it and then nothing.
        assert!(
            plan.soc_permille.last().unwrap() - floor < 1.0,
            "{:?}",
            plan.soc_permille
        );
        let tail = &plan.setpoints_w[3..];
        let (least, most) = (tail.iter().min().unwrap(), tail.iter().max().unwrap());
        assert!(most - least <= 20, "an even spread: {:?}", plan.setpoints_w);
        assert_eq!(plan.ramp_relaxed, 0, "{:?}", plan.setpoints_w);
    }

    #[test]
    fn below_the_margin_a_site_may_charge_but_never_discharge() {
        let plant = plant(20, 6);
        let plan = plant.plan(
            State {
                soc_permille: 105,
                output_w: 0,
            },
            &[5000; 6],
        );
        assert_eq!(plan.setpoints_w, vec![0; 6]);
        let plan = plant.plan(
            State {
                soc_permille: 105,
                output_w: 0,
            },
            &[-3000; 6],
        );
        assert!(
            plan.setpoints_w.iter().all(|&p| p < 0),
            "{:?}",
            plan.setpoints_w
        );
        assert!(plan.soc_permille.iter().all(|&s| s <= 890.0 + 1e-9));
        // An empty site isn't charged now to be discharged later, from
        // below its floor, which it would cut.
        let plan = plant.plan(
            State {
                soc_permille: 0,
                output_w: 0,
            },
            &[0, 0, 3000, 3000, 3000, 3000],
        );
        assert_eq!(plan.setpoints_w, vec![0; 6]);
    }

    #[test]
    fn a_site_discharging_hard_at_the_floor_is_stopped_whatever_the_ramp() {
        let plant = plant(20, 6);
        let plan = plant.plan(
            State {
                soc_permille: 110,
                output_w: 5000,
            },
            &[5000; 6],
        );
        assert_eq!(plan.setpoints_w[0], 0, "{:?}", plan.setpoints_w);
        assert_eq!(plan.ramp_relaxed, 1);
    }

    #[test]
    fn reactive_power_gets_the_room_the_rating_leaves() {
        let plant = plant(CAPACITY_WH, 1);
        assert_eq!(plant.reactive(1500, 0, 3000), 1500);
        // 4800 W leaves 1400 var of a 5000 VA rating.
        assert_eq!(plant.reactive(2200, 3000, 4800), 1400);
        assert_eq!(plant.reactive(-2200, -4800, 0), -1400);
        assert_eq!(plant.reactive(3000, 0, 0), 2200, "the injection limit");
        assert_eq!(plant.reactive(500, 5000, 5000), 0);
    }

    #[test]
    fn the_reactive_setpoint_is_one_the_site_never_cuts() {
        let plant = plant(CAPACITY_WH, 1);
        for (before, after, held) in [(0, 4800, 2200), (4800, 0, -2200), (5000, 3000, 900)] {
            let var = plant.reactive(held, before, after);
            for real in [before, after] {
                let mut dispatch = Dispatch::new(LIMITS, Instant::from_millis(0));
                // Long steps so both outputs reach their targets.
                let mut now = 0;
                for _ in 0..100 {
                    now += 100;
                    dispatch.step(
                        Instant::from_millis(now),
                        Some(Watts(real)),
                        Some(Vars(var)),
                        Some(Soc::from_permille(500)),
                    );
                }
                assert_eq!(dispatch.reactive_output(), Vars(var), "{real} W, {var} var");
            }
        }
    }

    fn config(step_ms: u32, margin_ms: u32, profile: Option<Vec<i32>>) -> Arc<Config> {
        let plant = Plant::new(
            LIMITS,
            CAPACITY_WH,
            Duration::from_millis(u64::from(step_ms)),
            10,
            10,
        )
        .unwrap();
        Arc::new(Config {
            plant,
            step_ms,
            margin_ms,
            profile: profile.map(Arc::from),
            stale_ms: STALE_MS,
        })
    }

    #[test]
    fn leases_run_to_the_step_s_end_plus_the_margin_and_renew_in_thirds() {
        let mut leaser = Leaser::new(config(3000, 1000, None), 0);
        leaser.observe(
            0,
            State {
                soc_permille: 500,
                output_w: 2000,
            },
        );
        let mut sent = Vec::new();
        while leaser.due_ms() < 9000 {
            let now = leaser.due_ms();
            let lease = leaser.lease(now, 2000, 0);
            sent.push((now, lease.step, lease.duration_ms, lease.planned.is_some()));
        }
        assert_eq!(
            sent,
            vec![
                (0, 0, 4000, true),
                (1000, 0, 3000, false),
                (2000, 0, 2000, false),
                (3000, 1, 4000, true),
                (4000, 1, 3000, false),
                (5000, 1, 2000, false),
                (6000, 2, 4000, true),
                (7000, 2, 3000, false),
                (8000, 2, 2000, false),
            ]
        );
    }

    #[test]
    fn a_late_lease_still_ends_with_its_step() {
        let mut leaser = Leaser::new(config(3000, 1000, None), 0);
        leaser.observe(
            0,
            State {
                soc_permille: 500,
                output_w: 0,
            },
        );
        leaser.lease(0, 0, 0);
        // Due at 1000, sent at 2700: the duration is what's left.
        let lease = leaser.lease(2700, 0, 0);
        assert_eq!((lease.step, lease.duration_ms), (0, 1300));
        assert_eq!(leaser.due_ms(), 3000, "the next step's start");
    }

    #[test]
    fn a_change_of_setpoints_plans_again_at_once_on_the_same_grid() {
        let mut leaser = Leaser::new(config(3000, 1000, None), 0);
        leaser.observe(
            0,
            State {
                soc_permille: 500,
                output_w: 1000,
            },
        );
        assert_eq!(leaser.lease(0, 1000, 0).setpoint_w, 1000);
        leaser.reference_changed(1500);
        assert_eq!(leaser.due_ms(), 1500);
        let lease = leaser.lease(1500, 2500, 0);
        assert!(lease.planned.is_some());
        // Toward the new setpoint, less a little for the cost of change.
        assert!((2000..=2500).contains(&lease.setpoint_w), "{lease:?}");
        assert_eq!(lease.duration_ms, 2500);
        assert_eq!(leaser.due_ms(), 2000, "back on the step's thirds");
    }

    #[test]
    fn without_a_recent_sample_the_lease_offers_nothing() {
        let mut leaser = Leaser::new(config(2000, 1000, None), 0);
        let lease = leaser.lease(0, 3000, 1000);
        assert_eq!((lease.setpoint_w, lease.setpoint_var), (0, 0));
        assert_eq!(lease.planned, Some(Planned::NoTelemetry));
        leaser.observe(
            1000,
            State {
                soc_permille: 500,
                output_w: 0,
            },
        );
        let lease = leaser.lease(2000, 3000, 1000);
        assert_eq!(
            (lease.setpoint_w, lease.setpoint_var),
            (2000, 1000),
            "ramping up"
        );
        // Then the site goes quiet: its sample still says 0 W at 6000 ms,
        // so the plan starts from there again, and stops once the sample is
        // stale.
        let lease = leaser.lease(6000, 3000, 1000);
        assert_eq!(lease.setpoint_w, 2000);
        let lease = leaser.lease(8000, 3000, 1000);
        assert_eq!(lease.planned, Some(Planned::NoTelemetry));
        assert_eq!(lease.setpoint_w, 0);
    }

    #[test]
    fn a_profile_is_followed_from_the_step_the_grid_is_on() {
        let config = config(2000, 1000, Some(vec![0, 0, 1000, 2000]));
        assert_eq!(
            config.reference(0, 4000),
            vec![0, 0, 1000, 2000, 0, 0, 1000, 2000, 0, 0]
        );
        assert_eq!(
            config.reference(3, 4000),
            vec![2000, 0, 0, 1000, 2000, 0, 0, 1000, 2000, 0]
        );
        let mut leaser = Leaser::new(config, 4000);
        leaser.observe(
            4000,
            State {
                soc_permille: 500,
                output_w: 1000,
            },
        );
        let lease = leaser.lease(4000, 4000, 0);
        let Some(Planned::Plan { reference_w, .. }) = lease.planned else {
            panic!("a plan");
        };
        assert_eq!(reference_w, 1000, "step 2 of the profile");
    }

    #[test]
    fn a_profile_is_a_whole_number_of_watts_a_line() {
        assert_eq!(
            read_profile("# a morning\n0\n\n -2500 \n5000\n"),
            Ok(vec![0, -2500, 5000])
        );
        assert_eq!(
            read_profile("0\n2.5\n"),
            Err("line 2: \"2.5\" isn't a whole number of watts".into())
        );
        assert!(read_profile("# nothing\n\n").is_err());
    }

    fn state() -> impl Strategy<Value = State> {
        (0u16..=1000, -5000i32..=5000).prop_map(|(soc_permille, output_w)| State {
            soc_permille,
            output_w,
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Whatever the state and reference, every planned setpoint is
        /// within the box, never pushes the state of charge further out of
        /// the window, and is one the site's dispatch passes unchanged all
        /// through its step.
        #[test]
        fn the_site_s_clamp_never_cuts_a_planned_setpoint(
            state in state(),
            reference in prop::collection::vec(-7000i32..=7000, 8),
            capacity_wh in 5u32..=20_000,
        ) {
            let plant = plant(capacity_wh, 8);
            let plan = plant.plan(state, &reference);
            let (low, high) = plant.real_range();
            let (floor, ceiling) = plant.soc_window();
            let mut soc = f64::from(state.soc_permille);
            for (k, (&p, &end)) in plan.setpoints_w.iter().zip(&plan.soc_permille).enumerate() {
                prop_assert!((low..=high).contains(&p), "step {k}: {p} W");
                if p > 0 {
                    prop_assert!(end >= floor - 1e-9, "step {k} discharges to {end}");
                }
                if p < 0 {
                    prop_assert!(end <= ceiling + 1e-9, "step {k} charges to {end}");
                }
                prop_assert!(passes(plant.limits(), p, soc, end), "step {k}: {p} W from {soc} to {end}");
                soc = end;
            }
        }

        /// Whatever the solver hands over, even a plan far from converged
        /// or past every limit, the held setpoints are ones the site's
        /// dispatch passes unchanged, inside the box, and never push the
        /// state of charge further out of the window.
        #[test]
        fn whatever_the_solver_says_the_held_plan_is_never_cut(
            state in state(),
            wanted in prop::collection::vec(-20_000.0f64..=20_000.0, 8),
            capacity_wh in 5u32..=20_000,
        ) {
            let plant = plant(capacity_wh, 8);
            let (setpoints, predicted, _) = plant.hold(state, &wanted);
            let (low, high) = plant.real_range();
            let (floor, ceiling) = plant.soc_window();
            let mut soc = f64::from(state.soc_permille);
            for (k, (&p, &end)) in setpoints.iter().zip(&predicted).enumerate() {
                prop_assert!((low..=high).contains(&p), "step {k}: {p} W");
                if p > 0 {
                    prop_assert!(end >= floor - 1e-9, "step {k} discharges to {end}");
                }
                if p < 0 {
                    prop_assert!(end <= ceiling + 1e-9, "step {k} charges to {end}");
                }
                prop_assert!(passes(plant.limits(), p, soc, end), "step {k}: {p} W from {soc} to {end}");
                soc = end;
            }
        }

        /// Away from the window's edges, the ramp always holds.
        #[test]
        fn mid_window_every_change_is_within_the_ramp(
            soc_permille in 400u16..=600,
            output_w in -5000i32..=5000,
            reference in prop::collection::vec(-7000i32..=7000, 10),
        ) {
            let plant = plant(CAPACITY_WH, 10);
            let state = State { soc_permille, output_w };
            let plan = plant.plan(state, &reference);
            prop_assert_eq!(plan.ramp_relaxed, 0);
            let mut before = output_w;
            for &p in &plan.setpoints_w {
                prop_assert!((p - before).abs() <= 2000, "{} to {}: {:?}", before, p, plan.setpoints_w);
                before = p;
            }
        }

        /// A reference the box, the ramp and the window all allow, held
        /// flat at the output, is planned as is.
        #[test]
        fn a_reachable_flat_reference_is_tracked_exactly(
            soc_permille in 400u16..=600,
            output_w in -5000i32..=5000,
        ) {
            let plant = plant(CAPACITY_WH, 10);
            let plan = plant.plan(State { soc_permille, output_w }, &[output_w; 10]);
            prop_assert_eq!(plan.setpoints_w, vec![output_w; 10]);
        }
    }
}
