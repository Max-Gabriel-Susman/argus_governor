//! Property tests for the core's two promises. proptest generates random
//! sequences of events, and each test runs the core beside a model that
//! states the rules as plainly as possible, comparing the two after every
//! event:
//!
//! 1. Without a valid lease, the output only moves toward 0 W, at the full
//!    ramp rate, so it gets there within the largest rating over the ramp
//!    rate. With one, it moves toward the setpoint as the limits allow.
//!    Either way it stays within the battery's ratings and never changes
//!    faster than the ramp limit, and a step that comes late moves it away
//!    from 0 by no more than the ramp for the capped step interval. Reactive
//!    power does the same in vars,
//!    except that it gives way to real power: the two together always stay
//!    within the inverter's apparent-power rating.
//! 2. Telemetry is kept until it's acknowledged. No record disappears without
//!    an acknowledgment that covers it, sequence numbers never repeat, even
//!    across a restart, and after a reconnect everything unacknowledged goes
//!    out again.
//! 3. As the store fills, it thins new samples before it drops any: every
//!    sample is kept below the high-water mark; from there one in `n` is
//!    kept, with `n` a power of two that never falls as the store fills and
//!    keeps the room left lasting between one and two headrooms' worth of
//!    samples (`h < n * free <= 2h`); no more than `n - 1` samples are
//!    thinned between two kept; and every sample is kept, thinned or refused
//!    by a full store, never more than one of these.
//!
//! When a property fails, proptest shrinks the sequence to a short one that
//! still fails, prints it, and saves its seed next to this file, in
//! `properties.proptest-regressions`. Commit that file: proptest runs the
//! saved cases first, every time.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use governor_core::controller::Controller;
use governor_core::dispatch::Limits;
use governor_core::lease::{BootNonce, IssuerId, Lease, LeaseConfig, LeaseStatus};
use governor_core::outbox::Outbox;
use governor_core::ring::{Full, RingStorage};
use governor_core::thinning::{MAX_INTERVAL, Thinning};
use governor_core::time::Instant;
use governor_core::units::{Soc, Vars, Watts};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

/// Random sequences per property, and the most events in one.
const CASES: u32 = 2_000;
const MAX_EVENTS: usize = 200;

const HOST: IssuerId = IssuerId(1);
const OTHER_HOST: IssuerId = IssuerId(2);
const NONCE: BootNonce = BootNonce(0x5EED_0002);
const EARLIER_BOOT: BootNonce = BootNonce(0x5EED_0001);
const MAX_DURATION: Duration = Duration::from_secs(10);
const LIMITS: Limits = Limits {
    // Above the rating, so the rating is what holds real power in.
    max_discharge: 6_000,
    max_charge: 4_000,
    soc_floor: Soc::from_permille(100),
    soc_ceiling: Soc::from_permille(900),
    max_inject: 2_200,
    max_absorb: 1_250,
    max_apparent: 5_000,
    max_ramp: 1_000,
    // Inside the range of the gaps between steps, so some are stalls.
    max_step_interval: Duration::from_millis(250),
};
const MAX_STEP_MS: u64 = 250;

/// Something that happens to the controller, after `wait_ms` of quiet.
#[derive(Clone, Debug)]
enum ControlEvent {
    /// A lease arrives. Its sequence number is the last one offered plus
    /// `sequence_step`, so some go backwards or repeat.
    Offer {
        wait_ms: u64,
        from_host: bool,
        this_boot: bool,
        sequence_step: i64,
        setpoint: i32,
        reactive: i32,
        duration_ms: u64,
    },
    /// A pass of the control loop, with the state of charge if it's known.
    Step { wait_ms: u64, soc: Option<u16> },
}

fn control_event() -> impl Strategy<Value = ControlEvent> {
    let offer = (
        0..3_000u64,
        prop::bool::weighted(0.9),
        prop::bool::weighted(0.9),
        -2..4i64,
        -8_000..8_000i32,
        -4_000..4_000i32,
        prop_oneof![1 => Just(0), 9 => 1..15_000u64],
    )
        .prop_map(
            |(wait_ms, from_host, this_boot, sequence_step, setpoint, reactive, duration_ms)| {
                ControlEvent::Offer {
                    wait_ms,
                    from_host,
                    this_boot,
                    sequence_step,
                    setpoint,
                    reactive,
                    duration_ms,
                }
            },
        );
    // Mostly a pass of the loop on time, sometimes one after a stall.
    let wait_ms = prop_oneof![3 => 0..=300u64, 1 => 300..3_000u64];
    let step = (wait_ms, prop::option::weighted(0.9, 0..=1_000u16))
        .prop_map(|(wait_ms, soc)| ControlEvent::Step { wait_ms, soc });
    prop_oneof![1 => offer, 3 => step]
}

/// What the rules say about leases: the last accepted sequence number, and
/// the setpoints and expiry of the lease in force.
#[derive(Default)]
struct LeaseModel {
    last_sequence: Option<u32>,
    held: Option<(Watts, Vars, Instant)>,
}

impl LeaseModel {
    fn setpoint(&self, now: Instant) -> Option<Watts> {
        self.held
            .filter(|&(_, _, expires)| now < expires)
            .map(|(setpoint, _, _)| setpoint)
    }

    fn reactive(&self, now: Instant) -> Option<Vars> {
        self.held
            .filter(|&(_, _, expires)| now < expires)
            .map(|(_, reactive, _)| reactive)
    }

    fn status(&self, now: Instant) -> LeaseStatus {
        match self.held {
            None => LeaseStatus::NeverHeld,
            Some((setpoint, reactive, expires)) if now < expires => LeaseStatus::Valid {
                setpoint,
                reactive,
                remaining: expires.saturating_duration_since(now),
            },
            Some((_, _, expires)) => LeaseStatus::Lapsed {
                since: now.saturating_duration_since(expires),
            },
        }
    }
}

/// What the limits say the target is.
fn target_mw(setpoint: Option<Watts>, soc: Option<Soc>) -> i64 {
    let (Some(setpoint), Some(soc)) = (setpoint, soc) else {
        return 0;
    };
    let mut watts = i64::from(setpoint.0)
        .max(-i64::from(LIMITS.max_charge.min(LIMITS.max_apparent)))
        .min(i64::from(LIMITS.max_discharge.min(LIMITS.max_apparent)));
    if soc <= LIMITS.soc_floor {
        watts = watts.min(0);
    }
    if soc >= LIMITS.soc_ceiling {
        watts = watts.max(0);
    }
    watts * 1000
}

/// What the limits say the reactive target is, before the rating is shared.
fn reactive_target_mvar(reactive: Option<Vars>, soc: Option<Soc>) -> i64 {
    match (reactive, soc) {
        (Some(reactive), Some(_)) => {
            let vars = i64::from(reactive.0)
                .max(-i64::from(LIMITS.max_absorb))
                .min(i64::from(LIMITS.max_inject));
            vars * 1000
        }
        _ => 0,
    }
}

/// The millivars the rating leaves beside `real_mw`: the largest whole number
/// whose square, added to the real output's, is within the rating's.
fn room_mvar(real_mw: i64) -> i64 {
    let rating = i128::from(LIMITS.max_apparent) * 1000;
    let left = rating * rating - i128::from(real_mw) * i128::from(real_mw);
    if left <= 0 {
        return 0;
    }
    left.isqrt() as i64
}

/// Where the ramp takes an output from `before` toward `target`, in
/// milliwatts or millivars: toward 0 by up to `allowed`, the ramp for all
/// the time since the last step, and away from 0 by up to `away`, the ramp
/// for that time capped at `max_step_interval`. Never past the target.
fn ramp_model(before: i64, target: i64, allowed: i64, away: i64) -> i64 {
    let side = before.signum();
    if before == 0 || target.signum() == side {
        if target.abs() <= before.abs() {
            // Toward 0, on the same side.
            side * (before.abs() - allowed).max(target.abs())
        } else {
            // Away from 0.
            target.signum() * (before.abs() + away).min(target.abs())
        }
    } else {
        // To 0 or across it: toward 0 first, then past it with whatever is
        // left of `allowed`, up to `away`.
        let left = allowed - before.abs();
        if left <= 0 {
            side * (before.abs() - allowed)
        } else {
            target.signum() * left.min(away).min(target.abs())
        }
    }
}

/// Runs the controller and the model through `events`, checking after each.
fn run_controller(events: Vec<ControlEvent>) -> Result<(), TestCaseError> {
    let config = LeaseConfig {
        issuer: HOST,
        max_duration: MAX_DURATION,
    };
    let mut controller = Controller::new(config, LIMITS, NONCE, Instant::ZERO);
    let mut model = LeaseModel::default();
    let mut now_ms = 0;
    let mut last_step_ms = 0;
    let mut offered: i64 = 0;

    for event in events {
        match event {
            ControlEvent::Offer {
                wait_ms,
                from_host,
                this_boot,
                sequence_step,
                setpoint,
                reactive,
                duration_ms,
            } => {
                now_ms += wait_ms;
                let now = Instant::from_millis(now_ms);
                offered += sequence_step;
                let sequence = offered.clamp(0, i64::from(u32::MAX)) as u32;
                let lease = Lease {
                    issuer: if from_host { HOST } else { OTHER_HOST },
                    boot_nonce: if this_boot { NONCE } else { EARLIER_BOOT },
                    sequence,
                    setpoint: Watts(setpoint),
                    reactive: Vars(reactive),
                    duration: Duration::from_millis(duration_ms),
                };
                let fresh = model.last_sequence.is_none_or(|last| sequence > last);
                let acceptable = from_host && this_boot && fresh && duration_ms > 0;
                let result = controller.offer(&lease, now);
                prop_assert_eq!(result.is_ok(), acceptable);
                if let Ok(expires) = result {
                    let held_for = lease.duration.min(MAX_DURATION);
                    prop_assert_eq!(expires, now.saturating_add(held_for));
                    model.last_sequence = Some(sequence);
                    model.held = Some((lease.setpoint, lease.reactive, expires));
                }
                // What the node reports upward agrees with the rules.
                prop_assert_eq!(controller.lease_status(now), model.status(now));
                prop_assert_eq!(controller.last_lease_sequence(), model.last_sequence);
            }
            ControlEvent::Step { wait_ms, soc } => {
                now_ms += wait_ms;
                let now = Instant::from_millis(now_ms);
                let soc = soc.map(Soc::from_permille);
                let before = controller.output_milliwatts();
                let before_mvar = controller.output_millivars();
                let output = controller.step(now, soc);
                let after = controller.output_milliwatts();
                let after_mvar = controller.output_millivars();
                let elapsed_ms = now_ms - last_step_ms;
                last_step_ms = now_ms;

                // The ramp limit, in milliwatts: watts per second times
                // milliseconds.
                let allowed = i64::from(LIMITS.max_ramp) * elapsed_ms as i64;
                let away = i64::from(LIMITS.max_ramp) * elapsed_ms.min(MAX_STEP_MS) as i64;
                prop_assert!((after - before).abs() <= allowed);
                // However late the step, the output ends no further from 0
                // than the capped time's ramp allows.
                prop_assert!(after.abs() <= before.abs() + away);
                prop_assert!(after_mvar.abs() <= before_mvar.abs() + away);
                prop_assert!(after <= i64::from(LIMITS.max_discharge) * 1000);
                prop_assert!(after >= -i64::from(LIMITS.max_charge) * 1000);
                prop_assert_eq!(output, Watts((after / 1000) as i32));

                prop_assert_eq!(controller.lease_status(now), model.status(now));
                let setpoint = model.setpoint(now);
                if setpoint.is_none() || soc.is_none() {
                    // No valid lease or no known state of charge: straight
                    // toward zero, as fast as the ramp allows, never past it.
                    prop_assert_eq!(after.abs(), (before.abs() - allowed).max(0));
                    prop_assert!(after == 0 || after.signum() == before.signum());
                } else {
                    let target = target_mw(setpoint, soc);
                    prop_assert_eq!(after, ramp_model(before, target, allowed, away));
                }

                // Reactive power: within its limits, and with real power
                // within the rating, at every step.
                let rating = i128::from(LIMITS.max_apparent) * 1000;
                let apparent = i128::from(after).pow(2) + i128::from(after_mvar).pow(2);
                prop_assert!(apparent <= rating * rating);
                prop_assert!(after_mvar <= i64::from(LIMITS.max_inject) * 1000);
                prop_assert!(after_mvar >= -i64::from(LIMITS.max_absorb) * 1000);
                let reported = controller.reactive_output();
                prop_assert_eq!(reported, Vars((after_mvar / 1000) as i32));
                // It moves toward its target as the ramp allows, within the
                // room the rating leaves beside the new real output, and drops
                // back at once if that room has shrunk below it.
                let room = room_mvar(after);
                let target = reactive_target_mvar(model.reactive(now), soc).clamp(-room, room);
                let moved = ramp_model(before_mvar, target, allowed, away);
                prop_assert_eq!(after_mvar, moved.clamp(-room, room));
                if model.reactive(now).is_none() || soc.is_none() {
                    // Without a valid lease: only toward 0 var, never past it.
                    prop_assert!(after_mvar.abs() <= before_mvar.abs());
                    prop_assert!(after_mvar == 0 || after_mvar.signum() == before_mvar.signum());
                }
            }
        }
    }
    Ok(())
}

/// Something that happens to the outbox.
#[derive(Clone, Debug)]
enum OutboxEvent {
    Record(u32),
    Send,
    /// The host acknowledges the highest sequence sent plus this, so some
    /// acks are stale and some reach past what was sent.
    Ack(i64),
    Reconnect,
    /// The outbox starts over on the same storage.
    Restart,
}

fn outbox_event() -> impl Strategy<Value = OutboxEvent> {
    prop_oneof![
        3 => any::<u32>().prop_map(OutboxEvent::Record),
        3 => Just(OutboxEvent::Send),
        2 => (-3..3i64).prop_map(OutboxEvent::Ack),
        1 => Just(OutboxEvent::Reconnect),
        1 => Just(OutboxEvent::Restart),
    ]
}

const CAPACITY: usize = 8;
const HIGH_WATER: usize = 6;
type Ring = RingStorage<u32, CAPACITY>;

/// What the rules say about the outbox.
#[derive(Default)]
struct OutboxModel {
    /// Stored records, oldest first.
    stored: VecDeque<(u64, u32)>,
    last: Option<u64>,
    cursor: Option<u64>,
    sent: Option<u64>,
    /// The last sequence recorded when the connection came up.
    backlog: Option<u64>,
    acked: Option<u64>,
    dropped: u64,
    /// Records that may have reached the host: handed out to send, or still
    /// stored at a restart, since those may have gone out before it.
    maybe_sent: HashSet<u64>,
}

/// Runs the outbox and the model through `events`, checking after each.
fn run_outbox(events: Vec<OutboxEvent>) -> Result<(), TestCaseError> {
    let mut outbox = Outbox::new(Ring::new(), HIGH_WATER);
    let mut model = OutboxModel::default();

    for event in events {
        match event {
            OutboxEvent::Record(payload) => {
                let result = outbox.record(payload);
                if model.stored.len() < CAPACITY {
                    let sequence = model.last.map_or(1, |last| last + 1);
                    prop_assert_eq!(result, Ok(sequence));
                    model.stored.push_back((sequence, payload));
                    model.last = Some(sequence);
                } else {
                    prop_assert_eq!(result, Err(Full));
                    model.dropped += 1;
                }
            }
            OutboxEvent::Send => {
                let next = model
                    .stored
                    .iter()
                    .find(|&&(sequence, _)| model.cursor.is_none_or(|cursor| sequence > cursor))
                    .copied();
                let out = outbox.next_to_send().unwrap();
                match next {
                    None => prop_assert_eq!(out, None),
                    Some((sequence, payload)) => {
                        let out = out.expect("a record to send");
                        prop_assert_eq!(out.record.sequence, sequence);
                        prop_assert_eq!(out.record.payload, payload);
                        prop_assert_eq!(
                            out.replay,
                            model.sent.is_some_and(|sent| sequence <= sent)
                        );
                        prop_assert_eq!(
                            out.historical,
                            model.backlog.is_some_and(|backlog| sequence <= backlog)
                        );
                        // Every replay is historical.
                        prop_assert!(!out.replay || out.historical);
                        model.cursor = Some(sequence);
                        model.sent = model.sent.max(Some(sequence));
                        model.maybe_sent.insert(sequence);
                    }
                }
            }
            OutboxEvent::Ack(offset) => {
                let sent = model.sent.unwrap_or(0) as i64;
                let through = (sent + offset).max(0) as u64;
                outbox.ack(through).unwrap();
                if let Some(sent) = model.sent {
                    let through = through.min(sent);
                    if model.acked.is_none_or(|acked| through > acked) {
                        while model
                            .stored
                            .front()
                            .is_some_and(|&(sequence, _)| sequence <= through)
                        {
                            let (gone, _) = model.stored.pop_front().unwrap();
                            // Only what may have reached the host is ever deleted.
                            prop_assert!(model.maybe_sent.contains(&gone));
                        }
                        model.acked = Some(through);
                    }
                }
                prop_assert_eq!(outbox.acked(), model.acked);
            }
            OutboxEvent::Reconnect => {
                outbox.reconnected();
                model.cursor = None;
                model.backlog = model.last;
            }
            OutboxEvent::Restart => {
                outbox = Outbox::new(outbox.into_storage(), HIGH_WATER);
                model.cursor = None;
                model.sent = model.last;
                model.backlog = model.last;
                model.acked = None;
                model.dropped = 0;
                model
                    .maybe_sent
                    .extend(model.stored.iter().map(|&(sequence, _)| sequence));
            }
        }
        // Every record recorded and not acknowledged is still stored, and
        // every record refused is counted.
        prop_assert_eq!(outbox.pending(), model.stored.len());
        prop_assert_eq!(outbox.dropped(), model.dropped);
        prop_assert_eq!(outbox.above_high_water(), model.stored.len() >= HIGH_WATER);
    }

    // After a reconnect, everything unacknowledged goes out, oldest
    // first, and nothing else.
    outbox.reconnected();
    let mut resent = Vec::new();
    while let Some(out) = outbox.next_to_send().unwrap() {
        resent.push(out.record.sequence);
    }
    let expected: Vec<u64> = model.stored.iter().map(|&(sequence, _)| sequence).collect();
    prop_assert_eq!(resent, expected);
    Ok(())
}

/// `CASES` sequences per property, and failing cases saved beside this file.
fn config() -> ProptestConfig {
    ProptestConfig {
        cases: CASES,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn no_output_without_a_valid_lease(
        events in prop::collection::vec(control_event(), 1..=MAX_EVENTS),
    ) {
        run_controller(events)?;
    }

    #[test]
    fn nothing_is_lost_without_an_ack(
        events in prop::collection::vec(outbox_event(), 1..=MAX_EVENTS),
    ) {
        run_outbox(events)?;
    }

    #[test]
    fn the_store_thins_before_it_drops(
        capacity in 2usize..3000,
        steps in prop::collection::vec(fill_step(), 1..=MAX_EVENTS),
    ) {
        run_thinning(capacity, steps)?;
    }

    #[test]
    fn the_interval_keeps_the_room_left_lasting(
        capacity in 2usize..1_000_000_000,
        fifths in 0usize..=5,
        stored in fill_level(),
    ) {
        // In u64 so a 32-bit usize (the PSE, i686) can't overflow.
        let high_water = (capacity as u64 * fifths as u64 / 5) as usize;
        let thinning = Thinning::new(capacity, high_water);
        let h = (capacity - high_water).max(1);
        // The edges are where an off-by-one hides: the high-water mark, the
        // free space at each halving of the headroom, and a full store.
        let stored = match stored {
            Level::Fraction(f) => ((capacity as f64) * f) as usize,
            Level::HighWater(d) => high_water.saturating_add_signed(d),
            Level::Halving(k, d) => (capacity - (h >> k.min(usize::BITS - 1))).saturating_add_signed(d),
        }
        .min(capacity);
        let n = thinning.interval(stored);
        prop_assert!(n.is_power_of_two() && n <= MAX_INTERVAL);
        if stored < high_water {
            prop_assert_eq!(n, 1);
        } else {
            let h = h as u64;
            let free = (capacity - stored).max(1) as u64;
            prop_assert!(u64::from(n) * free <= 2 * h, "n {} free {} h {}", n, free, h);
            prop_assert!(n == MAX_INTERVAL || u64::from(n) * free > h, "n {} free {} h {}", n, free, h);
        }
        // Never falls as the store fills.
        if stored < capacity {
            prop_assert!(thinning.interval(stored + 1) >= n);
        }
    }
}

/// Where in the store to look: anywhere, or near an edge.
#[derive(Clone, Debug)]
enum Level {
    Fraction(f64),
    HighWater(isize),
    Halving(u32, isize),
}

fn fill_level() -> impl Strategy<Value = Level> {
    prop_oneof![
        (0.0f64..=1.0).prop_map(Level::Fraction),
        (-1isize..=1).prop_map(Level::HighWater),
        (0u32..40, -1isize..=1).prop_map(|(k, d)| Level::Halving(k, d)),
    ]
}

/// One step of a store filling and draining: a run of samples offered, or
/// an acknowledgment deleting the oldest few.
#[derive(Clone, Debug)]
enum FillStep {
    Offer(u16),
    Ack(u16),
}

fn fill_step() -> impl Strategy<Value = FillStep> {
    prop_oneof![
        4 => prop_oneof![1u16..8, 1u16..4000].prop_map(FillStep::Offer),
        1 => (1u16..4000).prop_map(FillStep::Ack),
    ]
}

fn run_thinning(capacity: usize, steps: Vec<FillStep>) -> Result<(), TestCaseError> {
    let high_water = capacity * 4 / 5;
    let mut thinning = Thinning::new(capacity, high_water);
    let mut stored = 0usize;
    let (mut offered, mut kept, mut refused) = (0u64, 0u64, 0u64);
    // Thinned since the last kept sample, and the largest interval in force
    // over that run.
    let (mut run, mut run_interval) = (0u32, 1u32);
    let mut last_interval = 1u32;
    for step in steps {
        match step {
            FillStep::Offer(n) => {
                for _ in 0..n {
                    offered += 1;
                    let interval = thinning.interval(stored);
                    // Never falls while nothing drains.
                    prop_assert!(interval >= last_interval);
                    last_interval = interval;
                    run_interval = run_interval.max(interval);
                    let admitted = thinning.admit(stored);
                    if stored < high_water {
                        prop_assert!(admitted, "thinned below the high-water mark");
                    }
                    if admitted {
                        run = 0;
                        run_interval = interval;
                        if stored < capacity {
                            stored += 1;
                            kept += 1;
                        } else {
                            refused += 1;
                        }
                    } else {
                        run += 1;
                        prop_assert!(
                            run < run_interval,
                            "{} thinned in a row at 1 in {}",
                            run,
                            run_interval
                        );
                    }
                }
            }
            FillStep::Ack(n) => {
                stored = stored.saturating_sub(usize::from(n));
                last_interval = thinning.interval(stored);
            }
        }
        prop_assert_eq!(offered, kept + thinning.thinned() + refused);
    }
    Ok(())
}
