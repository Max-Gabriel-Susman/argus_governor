use std::boxed::Box;
use std::vec::Vec;

use governor_core::lease::{IssuerId, LeaseStatus};
use governor_core::units::{Vars, Watts};
use governor_modbus::Pdu;
use governor_modbus::rtu::line::Format;
use governor_modbus::{Exception, WRITE_MULTIPLE_REGISTERS};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

use super::*;
use crate::config::{Battery as Wired, Config as NodeConfig, Serial};
use crate::link::Outcome;
use crate::runtime::Runtime;
use crate::site;

const NONCE: BootNonce = BootNonce(0x0000_1234_5678_9ABC);

fn at(ms: u64) -> Instant {
    Instant::from_millis(ms)
}

fn config() -> Config {
    Config::new(Format::rtu(19_200))
}

fn node(now: Instant) -> Runtime {
    let wired = NodeConfig {
        link: Serial::rtu(19_200),
        field: None,
        battery: Wired::Simulated,
    };
    Runtime::new(&wired, NONCE, BootRecord::SIMULATED, now).unwrap()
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

/// The master's next frame at `now`, split, or where it waits.
fn next(master: &mut Master, now: Instant) -> Result<(u8, Vec<u8>), Instant> {
    let mut out = [0; MAX_ADU];
    match master.poll(now, &mut out) {
        Action::Send(len) => {
            let (address, pdu) = rtu::split(&out[..len]).unwrap();
            Ok((address, pdu.to_vec()))
        }
        Action::Wait(until) => Err(until),
    }
}

/// The node's reply to a frame, as the line would hand it to the master.
fn answer(node: &mut Runtime, frame: &(u8, Vec<u8>), now: Instant) -> Option<(u8, Vec<u8>)> {
    let mut out = [0; MAX_ADU];
    let n = node.link_frame(frame.0, &frame.1, now, &mut out)?;
    let (address, pdu) = rtu::split(&out[..n]).unwrap();
    Some((address, pdu.to_vec()))
}

fn events(master: &mut Master) -> Vec<Event> {
    core::iter::from_fn(|| master.next_event()).collect()
}

/// One whole exchange at `now`: the master's request, the node's reply,
/// and the events it left.
fn exchange(master: &mut Master, node: &mut Runtime, now: Instant) -> Vec<Event> {
    let frame = next(master, now).expect("a request to send");
    if let Some((address, pdu)) = answer(node, &frame, now) {
        master.received(address, &pdu);
    }
    events(master)
}

fn telemetry(events: &[Event]) -> Option<Telemetry> {
    events.iter().rev().find_map(|e| match e {
        Event::Telemetry(t) => Some(*t),
        _ => None,
    })
}

#[test]
fn it_reads_the_telemetry_at_once_and_then_once_a_period() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    let got = exchange(&mut master, &mut node, at(0));
    let t = telemetry(&got).expect("the telemetry");
    assert_eq!(t.boot_nonce, NONCE);
    assert_eq!(t.lease, LeaseStatus::NeverHeld);
    assert_eq!(master.boot_nonce(), Some(NONCE));
    // That start's boot record, once, before the next periodic read.
    assert_eq!(
        exchange(&mut master, &mut node, at(10)),
        [Event::Boot {
            nonce: NONCE,
            record: BootRecord::SIMULATED
        }]
    );
    assert_eq!(next(&mut master, at(20)), Err(at(200)));
    assert_eq!(next(&mut master, at(199)), Err(at(200)));
    assert!(telemetry(&exchange(&mut master, &mut node, at(200))).is_some());
    assert_eq!(next(&mut master, at(210)), Err(at(400)));
}

#[test]
fn a_lease_is_relayed_with_the_time_it_was_held_taken_off() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    master.offer(&lease(1, 2000, 6000), at(50));
    let frame = next(&mut master, at(80)).unwrap();
    assert_eq!(frame.0, UNIT);
    let Ok(Request::WriteMultipleRegisters { address, values }) = Request::decode(&frame.1) else {
        panic!("a write of the lease block, not {:?}", frame.1);
    };
    assert_eq!(address, LEASE);
    let mut words = [0; LEASE_LEN];
    values.copy_to(&mut words).unwrap();
    let sent = super::super::decode_lease(&words).unwrap();
    assert_eq!(sent.duration, Duration::from_millis(5970));
    let reply = answer(&mut node, &frame, at(80)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(events(&mut master), [Event::Accepted { sequence: 1 }]);
    // The node holds it 5970 ms from when it came off its wire: no longer
    // than the gateway would have.
    match node.telemetry(at(80)).lease {
        LeaseStatus::Valid { remaining, .. } => {
            assert_eq!(remaining, Duration::from_millis(5970))
        }
        other => panic!("a valid lease, not {other:?}"),
    }
}

#[test]
fn a_refused_lease_comes_with_the_controllers_reason_from_the_telemetry() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    master.offer(&lease(5, 2000, 6000), at(10));
    assert_eq!(
        exchange(&mut master, &mut node, at(10)),
        [Event::Accepted { sequence: 5 }]
    );
    // The same sequence again is stale: exception 3, then the read at once.
    master.offer(&lease(5, 2000, 6000), at(20));
    assert_eq!(exchange(&mut master, &mut node, at(20)), []);
    let got = exchange(&mut master, &mut node, at(21));
    assert_eq!(
        got[0],
        Event::Refused {
            sequence: 5,
            why: Some(Rejected::StaleSequence)
        }
    );
    assert!(telemetry(&got).is_some());
    // A lease quoting another nonce, and one from another issuer.
    for (sequence, wrong, why) in [
        (
            6,
            Lease {
                boot_nonce: BootNonce(7),
                ..lease(6, 1000, 6000)
            },
            Rejected::WrongBootNonce,
        ),
        (
            7,
            Lease {
                issuer: IssuerId(9),
                ..lease(7, 1000, 6000)
            },
            Rejected::WrongIssuer,
        ),
    ] {
        master.offer(&wrong, at(30));
        assert_eq!(exchange(&mut master, &mut node, at(30)), []);
        assert_eq!(
            exchange(&mut master, &mut node, at(31))[0],
            Event::Refused {
                sequence,
                why: Some(why)
            }
        );
    }
}

#[test]
fn a_write_refused_for_its_address_is_refused_without_a_reason() {
    let mut master = Master::new(config(), at(0));
    master.offer(&lease(1, 2000, 6000), at(0));
    next(&mut master, at(0)).unwrap();
    let mut pdu = [0; 2];
    Response::Exception(Exception {
        function: WRITE_MULTIPLE_REGISTERS,
        code: ExceptionCode::IllegalDataAddress,
    })
    .encode(&mut pdu)
    .unwrap();
    master.received(UNIT, &pdu);
    assert_eq!(
        events(&mut master),
        [Event::Refused {
            sequence: 1,
            why: None
        }]
    );
}

#[test]
fn a_lease_with_nothing_left_is_never_sent() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    master.offer(&lease(1, 2000, 300), at(10));
    // Held for 300 ms: nothing of it left, so the next request is the
    // periodic read.
    let frame = next(&mut master, at(310)).unwrap();
    assert!(matches!(
        Request::decode(&frame.1),
        Ok(Request::ReadHoldingRegisters { .. })
    ));
    assert_eq!(events(&mut master), [Event::Expired { sequence: 1 }]);
}

#[test]
fn a_write_whose_reply_was_lost_is_settled_by_the_telemetry() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    // The node takes the write, but its reply never arrives.
    master.offer(&lease(3, 2000, 6000), at(10));
    let frame = next(&mut master, at(10)).unwrap();
    assert!(answer(&mut node, &frame, at(10)).is_some());
    // 35 bytes at 19200 8E1 (about 20 ms) and then the 250 ms timeout.
    let Err(deadline) = next(&mut master, at(11)) else {
        panic!("waiting for the reply");
    };
    assert_eq!(
        deadline,
        at(10).saturating_add(Duration::from_nanos(35 * 572_917) + config().timeout)
    );
    let got = exchange(&mut master, &mut node, deadline);
    assert_eq!(got[0], Event::Accepted { sequence: 3 });
    assert_eq!(master.timeouts(), 1);
    // A write that never reached the node at all.
    master.offer(&lease(4, 2000, 6000), at(400));
    next(&mut master, at(400)).unwrap();
    let got = exchange(&mut master, &mut node, at(700));
    assert_eq!(got[0], Event::Unconfirmed { sequence: 4 });
    assert_eq!(master.timeouts(), 2);
}

#[test]
fn a_new_lease_waits_for_the_last_to_be_settled() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    master.offer(&lease(3, 2000, 6000), at(10));
    next(&mut master, at(10)).unwrap();
    master.offer(&lease(4, 2500, 6000), at(100));
    // The timeout passes: the read that settles lease 3 goes before lease 4.
    let frame = next(&mut master, at(300)).unwrap();
    assert!(matches!(
        Request::decode(&frame.1),
        Ok(Request::ReadHoldingRegisters { .. })
    ));
    let reply = answer(&mut node, &frame, at(300)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(events(&mut master)[0], Event::Unconfirmed { sequence: 3 });
    assert_eq!(
        exchange(&mut master, &mut node, at(301)),
        [Event::Accepted { sequence: 4 }]
    );
}

#[test]
fn a_new_boot_nonce_says_the_node_started_again() {
    let mut first = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut first, at(0));
    exchange(&mut master, &mut first, at(10));
    let wired = NodeConfig {
        link: Serial::rtu(19_200),
        field: None,
        battery: Wired::Simulated,
    };
    let mut second = Runtime::new(&wired, BootNonce(99), BootRecord::SIMULATED, at(150)).unwrap();
    assert_eq!(
        exchange(&mut master, &mut second, at(200)),
        [Event::Restarted {
            was: NONCE,
            now: BootNonce(99)
        }]
    );
    assert_eq!(master.boot_nonce(), Some(BootNonce(99)));
    // The new start's boot record follows.
    assert_eq!(
        exchange(&mut master, &mut second, at(210)),
        [Event::Boot {
            nonce: BootNonce(99),
            record: BootRecord::SIMULATED
        }]
    );
}

#[test]
fn an_unanswered_boot_read_is_asked_again_and_a_late_record_is_dropped() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    // The boot read goes unanswered: asked again at once after the timeout.
    let frame = next(&mut master, at(10)).unwrap();
    assert!(next(&mut master, at(400)).is_ok_and(|f| f == frame));
    // Answered by a node that has started again since: no record for the
    // old start, and the new start's read comes after its telemetry.
    let wired = NodeConfig {
        link: Serial::rtu(19_200),
        field: None,
        battery: Wired::Simulated,
    };
    let mut second = Runtime::new(&wired, BootNonce(7), BootRecord::SIMULATED, at(0)).unwrap();
    let reply = answer(&mut second, &frame, at(400)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(events(&mut master), []);
}

#[test]
fn a_restart_names_the_start_and_says_what_came_of_it() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    // Another start's nonce: refused, and the node carries on.
    master.restart(BootNonce(5));
    assert_eq!(
        exchange(&mut master, &mut node, at(20)),
        [Event::Restart {
            nonce: BootNonce(5),
            outcome: Restart::Refused(ExceptionCode::IllegalDataValue)
        }]
    );
    assert!(!node.restart_requested());
    // A lease waiting goes first.
    master.offer(&lease(1, 1000, 6000), at(30));
    master.restart(NONCE);
    assert_eq!(
        exchange(&mut master, &mut node, at(30)),
        [Event::Accepted { sequence: 1 }]
    );
    assert_eq!(
        exchange(&mut master, &mut node, at(40)),
        [Event::Restart {
            nonce: NONCE,
            outcome: Restart::Taken
        }]
    );
    assert!(node.restart_requested());
    // Unanswered, as when the node resets before its reply goes out: asked
    // again, the same request, until the tries run out.
    master.restart(NONCE);
    let first = next(&mut master, at(50)).unwrap();
    let mut t = 50;
    for _ in 1..RESTART_TRIES {
        t += 450;
        assert_eq!(next(&mut master, at(t)).unwrap(), first);
        assert_eq!(events(&mut master), []);
    }
    t += 450;
    let read = next(&mut master, at(t)).unwrap();
    assert_ne!(read, first, "a fourth try went out");
    assert_eq!(
        events(&mut master),
        [Event::Restart {
            nonce: NONCE,
            outcome: Restart::Unanswered
        }]
    );
}

#[test]
fn a_lost_restart_request_is_asked_again_and_the_second_try_is_taken() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    master.restart(NONCE);
    // The line drops the first try: the node never sees it.
    next(&mut master, at(20)).unwrap();
    assert!(!node.restart_requested());
    assert_eq!(
        exchange(&mut master, &mut node, at(500)),
        [Event::Restart {
            nonce: NONCE,
            outcome: Restart::Taken
        }]
    );
    assert!(node.restart_requested());
}

#[test]
fn a_restart_reply_that_makes_no_sense_is_asked_again() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    master.restart(NONCE);
    next(&mut master, at(20)).unwrap();
    // The answer to a write somewhere else.
    let mut pdu = [0; 5];
    let n = Response::WriteMultipleRegisters {
        address: LEASE,
        quantity: LEASE_LEN as u16,
    }
    .encode(&mut pdu)
    .unwrap();
    master.received(UNIT, &pdu[..n]);
    assert!(matches!(
        events(&mut master)[..],
        [Event::Fault(Fault::Protocol(_))]
    ));
    assert_eq!(
        exchange(&mut master, &mut node, at(30)),
        [Event::Restart {
            nonce: NONCE,
            outcome: Restart::Taken
        }]
    );
}

#[test]
fn a_restart_for_a_start_that_has_ended_isnt_asked_again() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    // The master has never seen this start: the first silence ends it.
    let other = BootNonce(NONCE.0 + 1);
    master.restart(other);
    next(&mut master, at(20)).unwrap();
    next(&mut master, at(500)).unwrap();
    assert_eq!(
        events(&mut master),
        [Event::Restart {
            nonce: other,
            outcome: Restart::Unanswered
        }]
    );
}

#[test]
fn frames_for_another_unit_or_unasked_for_are_strays() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    let frame = next(&mut master, at(0)).unwrap();
    let reply = answer(&mut node, &frame, at(0)).unwrap();
    master.received(UNIT + 1, &reply.1);
    assert_eq!(master.strays(), 1);
    master.received(reply.0, &reply.1);
    assert!(telemetry(&events(&mut master)).is_some());
    master.received(reply.0, &reply.1);
    assert_eq!(master.strays(), 2);
}

#[test]
fn a_reply_that_isnt_one_or_a_block_the_map_doesnt_allow_is_a_fault() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    // A write's answer to a read.
    next(&mut master, at(0)).unwrap();
    let mut pdu = [0; 5];
    let n = Response::WriteMultipleRegisters {
        address: LEASE,
        quantity: LEASE_LEN as u16,
    }
    .encode(&mut pdu)
    .unwrap();
    master.received(UNIT, &pdu[..n]);
    assert!(matches!(
        events(&mut master)[..],
        [Event::Fault(Fault::Protocol(_))]
    ));
    // A block of another version.
    let mut words = node.telemetry(at(0)).encode();
    words[0] = 2;
    next(&mut master, at(500)).unwrap();
    let mut pdu = [0; 2 + 2 * TELEMETRY_LEN];
    let n = Response::ReadHoldingRegisters {
        values: Registers::Words(&words),
    }
    .encode(&mut pdu)
    .unwrap();
    master.received(UNIT, &pdu[..n]);
    assert_eq!(
        events(&mut master),
        [Event::Fault(Fault::Odd(Odd {
            address: TELEMETRY,
            value: 2
        }))]
    );
    let _ = &mut node;
}

/// What each step of the random run does to the exchange in flight.
#[derive(Clone, Copy, Debug)]
enum Fate {
    /// The request and the reply both arrive.
    Through,
    /// The request is lost.
    LostRequest,
    /// The node acts on the request, and its reply is lost.
    LostReply,
}

fn fate() -> impl Strategy<Value = Fate> {
    prop_oneof![
        6 => Just(Fate::Through),
        1 => Just(Fate::LostRequest),
        1 => Just(Fate::LostReply),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        ..ProptestConfig::default()
    })]

    /// Leases offered at random, some stale, with requests and replies lost
    /// at random: no lease is settled more often than it was offered, the
    /// master says a lease was accepted only when the node's controller
    /// took it, and gives a reason for a refusal only when the node refused.
    #[test]
    fn every_lease_gets_one_true_outcome(
        steps in proptest::collection::vec((fate(), proptest::option::of(0_u32..12), 1_u64..120), 1..120),
    ) {
        let mut node = node(at(0));
        let mut master = Master::new(config(), at(0));
        let mut now = 0_u64;
        let mut offered: Vec<u32> = Vec::new();
        // The sequences the node's controller took, once for each time.
        let mut taken: Vec<u32> = Vec::new();
        let mut refusals = 0_u32;
        let mut settled: Vec<u32> = Vec::new();
        for (fate, offer, wait) in steps {
            now += wait;
            node.step(at(now));
            if let Some(sequence) = offer {
                master.offer(&lease(sequence, 1000, 6000), at(now));
                offered.push(sequence);
            }
            if let Ok(frame) = next(&mut master, at(now)) {
                let reply = match fate {
                    Fate::LostRequest => None,
                    Fate::Through | Fate::LostReply => answer(&mut node, &frame, at(now)),
                };
                let t = node.telemetry(at(now));
                if matches!(Request::decode(&frame.1), Ok(Request::WriteMultipleRegisters { .. }))
                    && !matches!(fate, Fate::LostRequest)
                {
                    match t.last_offer {
                        Some(Ok(())) => taken.push(t.last_sequence.unwrap()),
                        _ => refusals += 1,
                    }
                }
                if let (Fate::Through, Some((address, pdu))) = (fate, reply) {
                    master.received(address, &pdu);
                }
            }
            for event in events(&mut master) {
                match event {
                    Event::Accepted { sequence } => {
                        prop_assert!(taken.contains(&sequence), "{sequence} accepted but never taken: {taken:?}");
                        settled.push(sequence);
                    }
                    Event::Refused { sequence, why } => {
                        // A reason comes only from a refusal at the node.
                        prop_assert!(why.is_some(), "{sequence} refused with no reason");
                        prop_assert!(refusals > 0, "{sequence} refused, but the node refused nothing");
                        settled.push(sequence);
                    }
                    Event::Expired { sequence } | Event::Unconfirmed { sequence } => settled.push(sequence),
                    Event::Boot { nonce, record } => {
                        prop_assert_eq!(nonce, NONCE);
                        prop_assert_eq!(record, BootRecord::SIMULATED);
                    }
                    Event::Restarted { .. }
                    | Event::Restart { .. }
                    | Event::Attestation { .. }
                    | Event::Fault(_) => {
                        prop_assert!(false, "unexpected {event:?}");
                    }
                    Event::Telemetry(t) => prop_assert_eq!(t.boot_nonce, NONCE),
                }
            }
        }
        // No lease settled more often than it was offered. (A lease replaced
        // while it waited to go out is never sent, and settles nothing.)
        for sequence in &settled {
            let times = settled.iter().filter(|s| s == &sequence).count();
            let offers = offered.iter().filter(|s| s == &sequence).count();
            prop_assert!(times <= offers, "{sequence} settled {times} times for {offers} offers");
        }
    }
}

/// An attestation like a quoted start's.
fn quoted() -> Attestation {
    let mut a = Attestation {
        outcome: Outcome::Quoted,
        pcr7: [7; 32],
        pcr12: [12; 32],
        key: [0x4b; 64],
        signature: [0x51; 64],
        quote_len: 145,
        ..Attestation::NONE
    };
    a.quote[..145].fill(0xa7);
    a
}

fn attesting() -> Config {
    Config {
        attest: true,
        ..config()
    }
}

#[test]
fn with_attest_the_attestation_follows_the_boot_record_in_two_reads() {
    let mut node = node(at(0));
    node.attest(quoted());
    let mut master = Master::new(attesting(), at(0));
    exchange(&mut master, &mut node, at(0));
    assert!(matches!(
        exchange(&mut master, &mut node, at(10))[..],
        [Event::Boot { nonce: NONCE, .. }]
    ));
    // The first part: no event yet.
    let frame = next(&mut master, at(20)).unwrap();
    assert_eq!(&frame.1[..5], &[3, 0x01, 0x90, 0, 104]);
    let reply = answer(&mut node, &frame, at(20)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(events(&mut master), []);
    // The second, at 504: the whole attestation.
    let frame = next(&mut master, at(30)).unwrap();
    assert_eq!(&frame.1[..5], &[3, 0x01, 0xf8, 0, 104]);
    let reply = answer(&mut node, &frame, at(30)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(
        events(&mut master),
        [Event::Attestation {
            nonce: NONCE,
            attestation: quoted()
        }]
    );
    // Then only the periodic reads.
    assert_eq!(next(&mut master, at(40)), Err(at(200)));
}

#[test]
fn without_attest_no_attestation_is_read() {
    let mut node = node(at(0));
    let mut master = Master::new(config(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    assert_eq!(next(&mut master, at(20)), Err(at(200)));
}

#[test]
fn a_node_without_a_loader_attests_nothing() {
    let mut node = node(at(0));
    let mut master = Master::new(attesting(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    exchange(&mut master, &mut node, at(20));
    assert_eq!(
        exchange(&mut master, &mut node, at(30)),
        [Event::Attestation {
            nonce: NONCE,
            attestation: Attestation::NONE
        }]
    );
}

#[test]
fn an_unanswered_part_is_asked_again_and_parts_of_two_starts_never_meet() {
    let mut node = node(at(0));
    node.attest(quoted());
    let mut master = Master::new(attesting(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    exchange(&mut master, &mut node, at(20));
    // The second part goes unanswered and is asked for again.
    let frame = next(&mut master, at(30)).unwrap();
    assert!(next(&mut master, at(400)).is_ok_and(|f| f == frame));
    // Answered by a node that started again: dropped, no event.
    let wired = NodeConfig {
        link: Serial::rtu(19_200),
        field: None,
        battery: Wired::Simulated,
    };
    let mut second = Runtime::new(&wired, BootNonce(7), BootRecord::SIMULATED, at(0)).unwrap();
    second.attest(quoted());
    let reply = answer(&mut second, &frame, at(400)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(events(&mut master), []);
    // Its telemetry shows the new start, whose record and both parts are
    // read afresh.
    assert!(
        exchange(&mut master, &mut second, at(600))
            .iter()
            .any(|e| matches!(e, Event::Restarted { .. }))
    );
    exchange(&mut master, &mut second, at(610));
    let frame = next(&mut master, at(620)).unwrap();
    assert_eq!(&frame.1[..3], &[3, 0x01, 0x90]);
    let reply = answer(&mut second, &frame, at(620)).unwrap();
    master.received(reply.0, &reply.1);
    assert_eq!(
        exchange(&mut master, &mut second, at(630)),
        [Event::Attestation {
            nonce: BootNonce(7),
            attestation: quoted()
        }]
    );
}

#[test]
fn a_node_with_no_attestation_block_is_a_fault_and_not_asked_again() {
    // The node answers the first part with exception 2, as a node from
    // before the block does.
    let mut master = Master::new(attesting(), at(0));
    let mut node = node(at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    next(&mut master, at(20)).unwrap();
    master.received(UNIT, &[0x83, 0x02]);
    assert_eq!(
        events(&mut master),
        [Event::Fault(Fault::Exception(
            ExceptionCode::IllegalDataAddress
        ))]
    );
    assert_eq!(next(&mut master, at(30)), Err(at(200)));
}

#[test]
fn a_new_start_drops_what_was_left_to_read_of_the_old_ones_attestation() {
    let mut node = node(at(0));
    node.attest(quoted());
    let mut master = Master::new(attesting(), at(0));
    exchange(&mut master, &mut node, at(0));
    exchange(&mut master, &mut node, at(10));
    // The first part is read; the second waits behind a lease.
    exchange(&mut master, &mut node, at(20));
    master.offer(&lease(3, 2000, 6000), at(30));
    let frame = next(&mut master, at(30)).unwrap();
    assert_eq!(frame.1[0], WRITE_MULTIPLE_REGISTERS);
    // The write goes unanswered, so the telemetry is read, from a node
    // that started again.
    let wired = NodeConfig {
        link: Serial::rtu(19_200),
        field: None,
        battery: Wired::Simulated,
    };
    let mut second = Runtime::new(&wired, BootNonce(7), BootRecord::SIMULATED, at(0)).unwrap();
    assert!(
        exchange(&mut master, &mut second, at(400))
            .iter()
            .any(|e| matches!(e, Event::Restarted { .. }))
    );
    // Its boot record is refused, so nothing of the new start is read yet,
    // and nothing of the old start is read again.
    let frame = next(&mut master, at(410)).unwrap();
    assert_eq!(&frame.1[..3], &[3, 0x00, 0xc8]);
    master.received(UNIT, &[0x83, 0x02]);
    events(&mut master);
    assert!(
        next(&mut master, at(420)).is_err(),
        "the old start's second part was asked for"
    );
}
