use std::vec::Vec;

use governor_core::lease::{IssuerId, LeaseStatus};
use governor_core::units::{Vars, Watts};
use governor_modbus::rtu::{self, line::Format};
use governor_modbus::{Registers, Request, Response};

use super::*;
use crate::config::{Carrier, Field, Serial};
use crate::plc::{self, Trip};

const NONCE: BootNonce = BootNonce(0x0000_1234_5678_9ABC);
const PERIOD_MS: u64 = 100;

fn at(ms: u64) -> Instant {
    Instant::from_millis(ms)
}

fn simulated() -> Config {
    Config {
        link: Serial::rtu(19_200),
        field: None,
        battery: Wired::Simulated,
    }
}

fn with_plc() -> Config {
    Config {
        field: Some(Field {
            carrier: Carrier::Serial(Serial::rtu(19_200)),
            bus: field::Config::new(Format::rtu(19_200)),
            plc: Some(1),
        }),
        ..simulated()
    }
}

fn lease(sequence: u32, watts: i32, duration_ms: u64) -> Lease {
    Lease {
        issuer: site::HOST,
        boot_nonce: NONCE,
        sequence,
        setpoint: Watts(watts),
        reactive: Vars(0),
        duration: Duration::from_millis(duration_ms),
    }
}

/// A request to the node over COM3, framed and split as the line hands it
/// over, and the reply's PDU.
fn ask(node: &mut Runtime, unit: u8, request: &Request<'_>, now: Instant) -> Option<Vec<u8>> {
    let mut frame = [0; MAX_ADU];
    let len = rtu::encode(&mut frame, unit, request).unwrap();
    let (address, pdu) = rtu::split(&frame[..len]).unwrap();
    let mut out = [0; MAX_ADU];
    let n = node.link_frame(address, pdu, now, &mut out)?;
    let (from, reply) = rtu::split(&out[..n]).unwrap();
    assert_eq!(from, link::UNIT);
    Some(reply.to_vec())
}

fn offer(node: &mut Runtime, lease: &Lease, now: Instant) -> Response<'static> {
    let words = link::encode_lease(lease);
    let request = Request::WriteMultipleRegisters {
        address: link::LEASE,
        values: Registers::Words(&words),
    };
    let reply = ask(node, link::UNIT, &request, now).unwrap();
    match Response::decode(&reply).unwrap() {
        Response::WriteMultipleRegisters { address, quantity } => {
            Response::WriteMultipleRegisters { address, quantity }
        }
        Response::Exception(e) => Response::Exception(e),
        other => panic!("not an answer to a write: {other:?}"),
    }
}

fn read_telemetry(node: &mut Runtime, now: Instant) -> Telemetry {
    let request = Request::ReadHoldingRegisters {
        address: link::TELEMETRY,
        quantity: link::TELEMETRY_LEN as u16,
    };
    let reply = ask(node, link::UNIT, &request, now).unwrap();
    let Response::ReadHoldingRegisters { values } = Response::decode(&reply).unwrap() else {
        panic!("not an answer to a read");
    };
    let mut words = [0; link::TELEMETRY_LEN];
    values.copy_to(&mut words).unwrap();
    Telemetry::decode(&words).unwrap()
}

/// Steps the node every period from `from` up to `to`, and returns the
/// output after each step, in whole watts.
fn run(node: &mut Runtime, from: u64, to: u64) -> Vec<i32> {
    (from..=to)
        .step_by(PERIOD_MS as usize)
        .map(|ms| {
            node.step(at(ms));
            link::whole(node.output().0)
        })
        .collect()
}

#[test]
fn a_lease_over_com3_ramps_the_simulated_battery_and_a_lapse_ramps_it_to_0() {
    let mut node = Runtime::new(&simulated(), NONCE, BootRecord::SIMULATED, at(0)).unwrap();
    assert!(matches!(
        offer(&mut node, &lease(1, 2000, 3000), at(0)),
        Response::WriteMultipleRegisters { .. }
    ));
    // 1000 W/s from the site's limits: 100 W a step, up to 2000 W.
    let up = run(&mut node, 100, 2500);
    assert_eq!(&up[..3], &[100, 200, 300]);
    assert_eq!(up[19], 2000);
    assert_eq!(*up.last().unwrap(), 2000);
    // The lease runs out at 3000 ms, by the node's clock, from when it came
    // off the wire; the output heads for 0 at the same rate.
    let down = run(&mut node, 2600, 6000);
    assert_eq!(down[3], 2000, "still held at 2900 ms");
    assert_eq!(down[4], 1900, "the step at 3000 ms, when the lease ran out");
    assert_eq!(*down.last().unwrap(), 0);
    let t = read_telemetry(&mut node, at(6000));
    assert!(matches!(t.lease, LeaseStatus::Lapsed { .. }));
    assert_eq!(t.output_w, 0);
    assert_eq!(t.battery, link::Battery::Simulated);
    assert_eq!(t.plc, link::Plc::Absent);
    assert_eq!(t.boot_nonce, NONCE);
    // About 1.7 Wh out of the simulated 10 kWh: the state of charge the
    // controller steps with has gone down from its 50.0 %.
    assert_eq!(t.soc.map(|soc| soc.permille()), Some(499));
}

#[test]
fn a_lease_turned_down_is_answered_with_exception_3_and_reported_in_the_telemetry() {
    let mut node = Runtime::new(&simulated(), NONCE, BootRecord::SIMULATED, at(0)).unwrap();
    let wrong = Lease {
        issuer: IssuerId(9),
        ..lease(1, 1000, 3000)
    };
    let Response::Exception(e) = offer(&mut node, &wrong, at(0)) else {
        panic!("a lease from another issuer was taken");
    };
    assert_eq!(e.code, governor_modbus::ExceptionCode::IllegalDataValue);
    let t = read_telemetry(&mut node, at(10));
    assert_eq!(t.last_offer, Some(Err(Rejected::WrongIssuer)));
    assert_eq!(t.lease, LeaseStatus::NeverHeld);
    run(&mut node, 100, 1000);
    assert_eq!(node.output(), (0, 0));
}

#[test]
fn frames_for_another_unit_get_no_reply_and_offer_nothing() {
    let mut node = Runtime::new(&simulated(), NONCE, BootRecord::SIMULATED, at(0)).unwrap();
    let words = link::encode_lease(&lease(1, 1000, 3000));
    let request = Request::WriteMultipleRegisters {
        address: link::LEASE,
        values: Registers::Words(&words),
    };
    assert_eq!(ask(&mut node, 2, &request, at(0)), None);
    assert_eq!(read_telemetry(&mut node, at(1)).last_offer, None);
}

#[test]
fn the_heartbeat_moves_once_a_control_step_and_only_then() {
    let mut node = Runtime::new(&simulated(), NONCE, BootRecord::SIMULATED, at(0)).unwrap();
    assert_eq!(node.beat(), 0);
    let mut out = [0; field::MAX_FRAME];
    // Nothing else moves it: frames, telemetry, a field poll.
    read_telemetry(&mut node, at(5));
    assert_eq!(node.field_poll(at(5), &mut out), None);
    assert_eq!(node.beat(), 0);
    node.step(at(100));
    node.step(at(200));
    assert_eq!(node.beat(), 2);
}

#[test]
fn the_widest_step_gap_shows_a_stall_for_a_second_or_two_then_drops_it() {
    let mut node = Runtime::new(&simulated(), NONCE, BootRecord::SIMULATED, at(0)).unwrap();
    run(&mut node, 100, 900);
    assert_eq!(node.widest_step(), Duration::from_millis(100));
    // A 450 ms stall.
    node.step(at(1350));
    assert_eq!(node.widest_step(), Duration::from_millis(450));
    assert_eq!(
        read_telemetry(&mut node, at(1360)).widest_step_ms,
        450,
        "the telemetry reports it"
    );
    // Still there through the next window, gone after it.
    run(&mut node, 1450, 2350);
    assert_eq!(node.widest_step(), Duration::from_millis(450));
    run(&mut node, 2450, 3550);
    assert_eq!(node.widest_step(), Duration::from_millis(100));
    // A stall longer than two windows is the widest on its own.
    node.step(at(6000));
    assert_eq!(node.widest_step(), Duration::from_millis(2450));
}

/// The PLC on the field bus: its heartbeat register and its state block,
/// answering whatever the node asks of them.
struct Plc {
    heartbeat: Vec<u16>,
    status: [u16; 4],
}

impl Plc {
    fn answer(&mut self, request: &[u8], out: &mut [u8; MAX_ADU]) -> usize {
        let (unit, pdu) = rtu::split(request).unwrap();
        assert_eq!(unit, 1, "only the PLC is on this bus");
        let response = match Request::decode(pdu).unwrap() {
            Request::WriteMultipleRegisters { address, values } => {
                assert_eq!(address, plc::HEARTBEAT);
                let mut word = [0];
                values.copy_to(&mut word).unwrap();
                self.heartbeat.push(word[0]);
                Response::WriteMultipleRegisters {
                    address,
                    quantity: 1,
                }
            }
            Request::ReadHoldingRegisters { address, quantity } => {
                assert_eq!(
                    (address, quantity),
                    (plc::STATE_BLOCK, plc::STATE_BLOCK_LEN)
                );
                let words = self.status;
                return rtu::encode(
                    out,
                    1,
                    &Response::ReadHoldingRegisters {
                        values: Registers::Words(&words),
                    },
                )
                .unwrap();
            }
            other => panic!("the node asked the PLC for {other:?}"),
        };
        rtu::encode(out, 1, &response).unwrap()
    }
}

/// Polls the field bus until the next control step is due, answering at
/// once (a quick PLC, so the test is about the beat, not the timing).
fn poll_until(node: &mut Runtime, plc: &mut Plc, from: u64, until: u64) {
    let mut now = from;
    let mut out = [0; field::MAX_FRAME];
    let mut reply = [0; MAX_ADU];
    while now < until {
        match node.field_poll(at(now), &mut out).unwrap() {
            Action::Send(n) => {
                now += 5;
                let m = plc.answer(&out[..n], &mut reply);
                let (address, pdu) = rtu::split(&reply[..m]).unwrap();
                node.field_frame(address, pdu, at(now));
                now += 5;
            }
            Action::Wait(next) => now = next.since_start().as_millis() as u64,
        }
    }
}

#[test]
fn the_plc_is_written_the_beat_each_cycle_and_read_back_into_the_telemetry() {
    let mut node = Runtime::new(&with_plc(), NONCE, BootRecord::SIMULATED, at(0)).unwrap();
    let mut plc = Plc {
        heartbeat: Vec::new(),
        status: [Trip::Running.code(), 1, 1, 1],
    };
    for step in 1..=10 {
        poll_until(
            &mut node,
            &mut plc,
            (step - 1) * PERIOD_MS,
            step * PERIOD_MS,
        );
        node.step(at(step * PERIOD_MS));
    }
    // A cycle a period, each writing the beat the last step left.
    assert_eq!(plc.heartbeat, (0..10).collect::<Vec<u16>>());
    let t = read_telemetry(&mut node, at(1000));
    assert!(matches!(t.plc, link::Plc::Fresh(s) if s.trip == Trip::Running));
    assert!(t.cycle_ms > 0);
    // With the control step stopped, the field bus still runs, and writes
    // the same beat each cycle: the PLC sees its heartbeat stop.
    poll_until(&mut node, &mut plc, 1000, 1500);
    assert!(plc.heartbeat.len() > 12);
    assert!(plc.heartbeat[10..].iter().all(|&b| b == 10));
}

#[test]
fn a_battery_on_a_field_bus_the_node_lacks_is_refused() {
    let profile = crate::profile::Profile::decode(SAMPLE_PROFILE).unwrap();
    let config = Config {
        battery: Wired::Field { unit: 2, profile },
        ..simulated()
    };
    assert_eq!(
        Runtime::new(&config, NONCE, BootRecord::SIMULATED, at(0)).err(),
        Some(Unusable::NoFieldBus)
    );
}

/// The profile config's tests use: whole W, var and per mille in plain
/// holding registers.
const SAMPLE_PROFILE: &[u8] = &[
    b'G', b'P', b'R', b'F', 1, 2, 0, 0, //
    0, 10, 0, 0, 0, 0, //
    0, 11, 0, 0, 0, 0, //
    0, 12, 1, 0, 0, 0, //
    0, 20, 0, 0, 0, 0, //
    0, 21, 0, 0, 0, 0, //
    0, 22, 1, 0, 0, 0, //
    0, 23, 1, 0, 0, 0, //
];
