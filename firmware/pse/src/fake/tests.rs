//! The node against the fake I/O, on the PSE's clock, the way the firmware
//! runs them: the control step when it's due, and the link and the field
//! bus whenever they ask to be called.

use std::vec::Vec;

use governor_core::lease::LeaseStatus;
use governor_node::link::{self, BootRecord, Plc as PlcStatus};

use super::*;
use crate::clock;

struct Bench {
    node: Runtime,
    gateway: Gateway,
    plc: Plc,
    /// The clock, in HPET ticks.
    now: u64,
    steps: u64,
    link_next: u64,
    field_next: u64,
    /// The output after each step, in whole watts.
    outputs: Vec<i32>,
    /// The heartbeat the PLC holds, after each step.
    beats_seen: Vec<Option<u16>>,
}

impl Bench {
    fn new() -> Self {
        let start = clock::instant(0);
        Self {
            node: Runtime::new(&config(), BOOT_NONCE, BootRecord::SIMULATED, start).unwrap(),
            gateway: Gateway::new(start),
            plc: Plc::running(),
            now: 0,
            steps: 0,
            link_next: 0,
            field_next: 0,
            outputs: Vec::new(),
            beats_seen: Vec::new(),
        }
    }

    /// Runs to `until` ticks. `gateway`: whether the gateway's side runs;
    /// `stepping`: whether the control step does.
    fn run(&mut self, until: u64, gateway: bool, stepping: bool) {
        loop {
            let step_due = clock::due(0, self.steps + 1);
            let mut next = self.field_next;
            if gateway {
                next = next.min(self.link_next);
            }
            if stepping {
                next = next.min(step_due);
            }
            if next > until {
                self.now = until;
                return;
            }
            self.now = self.now.max(next);
            let now = clock::instant(self.now);
            if stepping && self.now >= step_due {
                self.node.step(now);
                self.steps += 1;
                self.outputs.push(link::whole(self.node.output().0));
                self.beats_seen.push(self.plc.heartbeat);
            }
            if gateway && self.now >= self.link_next {
                self.link_next = clock::ticks(self.gateway.turn(&mut self.node, now));
            }
            if self.now >= self.field_next {
                let at = field_turn(&mut self.node, &mut self.plc, now).unwrap();
                self.field_next = clock::ticks(at);
            }
        }
    }
}

#[test]
fn the_gateways_leases_ramp_the_simulated_battery_and_the_plc_hears_each_step() {
    let mut bench = Bench::new();
    bench.run(5 * clock::HZ, true, true);

    // 50 steps in 5 s, and the heartbeat counted each one.
    assert_eq!(bench.steps, 50);
    assert_eq!(bench.node.beat(), 50);
    // The first lease goes once the first telemetry gave the nonce, then one
    // a second; none turned down.
    assert!(bench.gateway.accepted >= 4, "{}", bench.gateway.accepted);
    assert_eq!(bench.gateway.refused, 0);
    // 100 W a step from the site's limits, up to the 2000 W asked for.
    let first = bench.outputs.iter().position(|&w| w > 0).unwrap();
    assert_eq!(&bench.outputs[first..first + 3], &[100, 200, 300]);
    assert_eq!(*bench.outputs.last().unwrap(), 2000);
    // The PLC is written the beat each cycle: by each step, the one before.
    for (n, seen) in bench.beats_seen.iter().enumerate().skip(1) {
        assert_eq!(*seen, Some(n as u16), "before step {}", n + 1);
    }
    let t = bench.gateway.telemetry.unwrap();
    assert_eq!(t.boot_nonce, BOOT_NONCE);
    assert!(
        matches!(t.lease, LeaseStatus::Valid { .. }),
        "{:?}",
        t.lease
    );
    assert!(matches!(t.plc, PlcStatus::Fresh(s) if s.trip == Trip::Running));
    assert_eq!(t.output_w, 2000);
}

#[test]
fn with_no_more_leases_the_output_only_moves_toward_0() {
    let mut bench = Bench::new();
    bench.run(3 * clock::HZ, true, true);
    let held = bench.outputs.len();
    bench.run(9 * clock::HZ, false, true);
    let after = &bench.outputs[held..];
    assert!(
        after.windows(2).all(|w| w[1] <= w[0]),
        "never up without a lease: {after:?}"
    );
    assert_eq!(*after.last().unwrap(), 0);
    // The node's own view: the lease ran out.
    let t = bench.node.telemetry(clock::instant(bench.now));
    assert!(
        matches!(t.lease, LeaseStatus::Lapsed { .. }),
        "{:?}",
        t.lease
    );
}

#[test]
fn with_the_control_step_stopped_the_plc_sees_its_heartbeat_stop() {
    let mut bench = Bench::new();
    bench.run(2 * clock::HZ, true, true);
    let writes = bench.plc.writes;
    bench.run(4 * clock::HZ, true, false);
    // The field bus still runs and writes each cycle, the same beat.
    assert!(bench.plc.writes > writes + 10);
    assert_eq!(bench.plc.heartbeat, Some(20));
    assert_eq!(bench.node.beat(), 20);
}

#[test]
fn the_plc_turns_down_what_its_register_map_doesnt_have() {
    let mut plc = Plc::running();
    let mut frame = [0; MAX_ADU];
    let n = rtu::encode(
        &mut frame,
        PLC_UNIT,
        &Request::ReadHoldingRegisters {
            address: 40,
            quantity: 2,
        },
    )
    .unwrap();
    let mut out = [0; MAX_ADU];
    let m = plc.answer(&frame[..n], &mut out).unwrap();
    let (_, pdu) = rtu::split(&out[..m]).unwrap();
    assert!(matches!(
        Response::decode(pdu).unwrap(),
        Response::Exception(Exception {
            code: ExceptionCode::IllegalDataAddress,
            ..
        })
    ));
    // Another unit's frame gets no answer.
    let n = rtu::encode(
        &mut frame,
        2,
        &Request::ReadHoldingRegisters {
            address: 16,
            quantity: 4,
        },
    )
    .unwrap();
    assert_eq!(plc.answer(&frame[..n], &mut out), None);
}
