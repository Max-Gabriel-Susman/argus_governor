use std::vec::Vec;

use governor_core::controller::Controller;
use governor_core::dispatch::Limits;
use governor_core::lease::LeaseConfig;
use governor_modbus::Pdu;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

use super::*;
use crate::plc::Trip;

const NONCE: BootNonce = BootNonce(0x0012_3456_789A_BCDE);
const HOST: IssuerId = IssuerId(1);

fn lease(sequence: u32) -> Lease {
    Lease {
        issuer: HOST,
        boot_nonce: NONCE,
        sequence,
        setpoint: Watts(-3000),
        reactive: Vars(1500),
        duration: Duration::from_millis(6000),
    }
}

#[test]
fn a_lease_goes_in_13_registers_high_words_first() {
    let words = encode_lease(&lease(0x0001_0002));
    assert_eq!(
        words,
        [
            1,
            0x0012,
            0x3456,
            0x789A,
            0xBCDE,
            1,
            2,
            0xFFFF,
            (-3000_i16) as u16,
            0,
            1500,
            0,
            6000
        ]
    );
    assert_eq!(decode_lease(&words), Some(lease(0x0001_0002)));
    assert_eq!(decode_lease(&words[..12]), None);
    let mut long = words.to_vec();
    long.push(0);
    assert_eq!(decode_lease(&long), None);
}

#[test]
fn a_relayed_lease_loses_the_time_the_gateway_held_it() {
    let l = lease(1);
    let held = |ms| relayed(&l, Duration::from_millis(ms)).map(|l| l.duration);
    assert_eq!(held(0), Some(Duration::from_millis(6000)));
    assert_eq!(held(250), Some(Duration::from_millis(5750)));
    // Rounded down to the millisecond, never up.
    assert_eq!(
        relayed(&l, Duration::from_micros(250_400)).map(|l| l.duration),
        Some(Duration::from_millis(5749))
    );
    // Less than a millisecond left is nothing left.
    assert_eq!(relayed(&l, Duration::from_micros(5_999_500)), None);
    assert_eq!(held(6000), None);
    assert_eq!(held(9000), None);
    // Everything else is the lease as it came.
    let r = relayed(&l, Duration::from_millis(1)).unwrap();
    assert_eq!(
        Lease {
            duration: l.duration,
            ..r
        },
        l
    );
}

#[test]
fn whole_watts_round_halves_away_from_zero() {
    assert_eq!(whole(0), 0);
    assert_eq!(whole(499), 0);
    assert_eq!(whole(500), 1);
    assert_eq!(whole(-500), -1);
    assert_eq!(whole(-499), 0);
    assert_eq!(whole(2_999_500), 3000);
    assert_eq!(whole(i64::MAX), i32::MAX);
    assert_eq!(whole(i64::MIN), i32::MIN);
}

fn telemetry() -> Telemetry {
    Telemetry {
        boot_nonce: NONCE,
        lease: LeaseStatus::Valid {
            setpoint: Watts(-3000),
            reactive: Vars(1500),
            remaining: Duration::from_millis(4321),
        },
        last_sequence: Some(7),
        last_offer: Some(Err(Rejected::StaleSequence)),
        output_w: -2500,
        output_var: 1000,
        soc: Some(Soc::from_permille(497)),
        battery: Battery::Fresh {
            output_w: -2490,
            output_var: 1001,
        },
        plc: Plc::Fresh(Status {
            trip: Trip::Running,
            contactor: true,
            enable: true,
            feedback: true,
        }),
        widest_step_ms: 101,
        cycle_ms: 124,
        field_timeouts: 3,
        link_dropped: 1,
        field_dropped: 65535,
    }
}

#[test]
fn the_telemetry_block_reads_back_as_it_was_written() {
    let t = telemetry();
    let words = t.encode();
    assert_eq!(words[0], VERSION);
    assert_eq!(words[5], 1, "a lease in force");
    assert_eq!(&words[6..8], &[0, 4321]);
    assert_eq!(words[15], 4, "the last lease offered was stale");
    assert_eq!(words[20], 497);
    assert_eq!(&words[26..31], &[1, 2, 1, 1, 1]);
    assert_eq!(Telemetry::decode(&words), Ok(t));
    let quiet = Telemetry {
        lease: LeaseStatus::NeverHeld,
        last_sequence: None,
        last_offer: None,
        soc: None,
        battery: Battery::Silent,
        plc: Plc::Absent,
        ..t
    };
    assert_eq!(Telemetry::decode(&quiet.encode()), Ok(quiet));
    assert_eq!(quiet.encode()[20], 0xFFFF, "an unknown state of charge");
}

#[test]
fn a_telemetry_block_that_cant_mean_anything_is_refused() {
    let words = telemetry().encode();
    let with = |at: usize, value: u16| {
        let mut w = words;
        w[at] = value;
        Telemetry::decode(&w)
    };
    let odd = |at: usize, value: u16| {
        Err(Odd {
            address: TELEMETRY + at as u16,
            value,
        })
    };
    assert_eq!(with(0, 2), odd(0, 2), "another version");
    assert_eq!(with(5, 3), odd(5, 3));
    assert_eq!(with(12, 2), odd(12, 2));
    assert_eq!(with(15, 6), odd(15, 6));
    assert_eq!(with(20, 1001), odd(20, 1001));
    assert!(with(20, 1000).is_ok());
    assert_eq!(with(21, 3), odd(21, 3));
    assert_eq!(with(26, 3), odd(26, 3));
    assert_eq!(with(27, 4), odd(27, 4), "a trip state past 3");
    assert_eq!(with(29, 2), odd(29, 2), "a relay neither open nor closed");
    assert_eq!(Telemetry::decode(&words[..35]), odd(0, 35));
}

/// The node's side, with the core's own controller behind it.
struct Bench {
    controller: Controller,
    offers: Vec<(Lease, Instant)>,
    restarts: Vec<BootNonce>,
}

/// The boot record the bench serves: slot b, a fallback.
fn record() -> BootRecord {
    let mut version = [0; 32];
    version[..10].copy_from_slice(b"0.2.0-rc.1");
    BootRecord {
        source: BootSource::SlotB,
        fallback: true,
        version,
        security_version: 0x0001_0002,
        floor: 7,
    }
}

impl Bench {
    fn new() -> Self {
        let limits = Limits {
            max_discharge: 5_000,
            max_charge: 5_000,
            soc_floor: Soc::from_permille(100),
            soc_ceiling: Soc::from_permille(900),
            max_inject: 2_200,
            max_absorb: 2_200,
            max_apparent: 5_000,
            max_ramp: 1_000,
            max_step_interval: Duration::from_millis(200),
        };
        let leases = LeaseConfig {
            issuer: HOST,
            max_duration: Duration::from_secs(10),
        };
        Self {
            controller: Controller::new(leases, limits, NONCE, Instant::ZERO),
            offers: Vec::new(),
            restarts: Vec::new(),
        }
    }
}

impl Node for Bench {
    fn offer(&mut self, lease: &Lease, at: Instant) -> Result<Instant, Rejected> {
        self.offers.push((*lease, at));
        self.controller.offer(lease, at)
    }

    fn telemetry(&self, now: Instant) -> Telemetry {
        Telemetry {
            boot_nonce: self.controller.boot_nonce(),
            lease: self.controller.lease_status(now),
            last_sequence: self.controller.last_lease_sequence(),
            ..telemetry()
        }
    }

    fn boot(&self) -> BootRecord {
        record()
    }

    fn attestation(&self) -> Attestation {
        attested()
    }

    fn restart(&mut self, nonce: BootNonce) -> bool {
        self.restarts.push(nonce);
        nonce == self.controller.boot_nonce()
    }
}

/// A request through the slave, as the gateway would send it: framed with
/// its CRC, split again as the line hands it over, and the reply's PDU.
fn ask(bench: &mut Bench, unit: u8, request: &Request<'_>, at: Instant) -> Option<Vec<u8>> {
    let mut frame = [0; MAX_ADU];
    let len = rtu::encode(&mut frame, unit, request).unwrap();
    let (address, pdu) = rtu::split(&frame[..len]).unwrap();
    let mut out = [0; MAX_ADU];
    let n = Slave::new(UNIT).handle(bench, address, pdu, at, &mut out)?;
    let (from, reply) = rtu::split(&out[..n]).expect("a reply with a good CRC");
    assert_eq!(from, UNIT);
    Response::decode(reply)
        .unwrap()
        .answers(request)
        .expect("a reply that answers the request");
    Some(reply.to_vec())
}

fn write_lease(words: &[u16], address: u16) -> Request<'_> {
    Request::WriteMultipleRegisters {
        address,
        values: Registers::Words(words),
    }
}

fn exception_of(reply: &[u8]) -> Option<ExceptionCode> {
    match Response::decode(reply).unwrap() {
        Response::Exception(e) => Some(e.code),
        _ => None,
    }
}

#[test]
fn a_lease_written_whole_is_offered_once_stamped_with_its_arrival() {
    let mut bench = Bench::new();
    let at = Instant::from_millis(1234);
    let words = encode_lease(&lease(1));
    let reply = ask(&mut bench, UNIT, &write_lease(&words, LEASE), at).unwrap();
    assert_eq!(exception_of(&reply), None);
    assert_eq!(bench.offers, [(lease(1), at)]);
    assert!(matches!(
        bench.controller.lease_status(at),
        LeaseStatus::Valid { setpoint: Watts(-3000), remaining, .. } if remaining == Duration::from_secs(6)
    ));
}

#[test]
fn a_lease_the_controller_turns_down_is_answered_with_exception_3() {
    let mut bench = Bench::new();
    let at = Instant::from_millis(10);
    let words = encode_lease(&lease(5));
    ask(&mut bench, UNIT, &write_lease(&words, LEASE), at).unwrap();
    // The same sequence again, then another start's nonce, then a stranger.
    let stale = ask(&mut bench, UNIT, &write_lease(&words, LEASE), at).unwrap();
    assert_eq!(exception_of(&stale), Some(ExceptionCode::IllegalDataValue));
    let other_start = encode_lease(&Lease {
        boot_nonce: BootNonce(1),
        ..lease(6)
    });
    let reply = ask(&mut bench, UNIT, &write_lease(&other_start, LEASE), at).unwrap();
    assert_eq!(exception_of(&reply), Some(ExceptionCode::IllegalDataValue));
    assert_eq!(bench.offers.len(), 3);
    assert_eq!(bench.controller.last_lease_sequence(), Some(5));
}

#[test]
fn part_of_the_lease_block_or_another_register_is_refused_and_offers_nothing() {
    let mut bench = Bench::new();
    let words = encode_lease(&lease(1));
    for (address, len) in [
        (LEASE, 12),
        (LEASE + 1, 12),
        (LEASE + 1, 13),
        (12, 1),
        (100, 13),
    ] {
        let reply = ask(
            &mut bench,
            UNIT,
            &write_lease(&words[..len], address),
            Instant::ZERO,
        )
        .unwrap();
        assert_eq!(
            exception_of(&reply),
            Some(ExceptionCode::IllegalDataAddress),
            "{len} from {address}"
        );
    }
    let mut longer = words.to_vec();
    longer.push(0);
    let reply = ask(
        &mut bench,
        UNIT,
        &write_lease(&longer, LEASE),
        Instant::ZERO,
    )
    .unwrap();
    assert_eq!(
        exception_of(&reply),
        Some(ExceptionCode::IllegalDataAddress)
    );
    // Nothing is written one register at a time.
    let reply = ask(
        &mut bench,
        UNIT,
        &Request::WriteSingleRegister {
            address: 0,
            value: 1,
        },
        Instant::ZERO,
    )
    .unwrap();
    assert_eq!(exception_of(&reply), Some(ExceptionCode::IllegalFunction));
    assert!(bench.offers.is_empty());
}

#[test]
fn other_units_and_broadcasts_get_no_reply_and_change_nothing() {
    let mut bench = Bench::new();
    let words = encode_lease(&lease(1));
    for unit in [0, 2, 247] {
        assert_eq!(
            ask(&mut bench, unit, &write_lease(&words, LEASE), Instant::ZERO),
            None
        );
    }
    assert!(bench.offers.is_empty());
}

#[test]
fn the_telemetry_block_is_read_whole_or_in_part_and_nothing_else() {
    let mut bench = Bench::new();
    let at = Instant::from_millis(500);
    let read = |address, quantity| Request::ReadHoldingRegisters { address, quantity };
    let reply = ask(&mut bench, UNIT, &read(TELEMETRY, 36), at).unwrap();
    let Response::ReadHoldingRegisters { values } = Response::decode(&reply).unwrap() else {
        panic!("a read");
    };
    let mut words = [0; TELEMETRY_LEN];
    values.copy_to(&mut words).unwrap();
    let t = Telemetry::decode(&words).unwrap();
    assert_eq!(t.boot_nonce, NONCE);
    assert_eq!(t.lease, LeaseStatus::NeverHeld);
    // The last register alone, and the nonce alone.
    let reply = ask(&mut bench, UNIT, &read(135, 1), at).unwrap();
    assert_eq!(&reply[..2], &[3, 2]);
    let reply = ask(&mut bench, UNIT, &read(101, 4), at).unwrap();
    assert_eq!(
        &reply[2..],
        &[0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE]
    );
    for (address, quantity) in [
        (99, 1),
        (99, 2),
        (130, 7),
        (136, 1),
        (LEASE, 13),
        (0xFFFF, 1),
    ] {
        let reply = ask(&mut bench, UNIT, &read(address, quantity), at).unwrap();
        assert_eq!(
            exception_of(&reply),
            Some(ExceptionCode::IllegalDataAddress),
            "{quantity} from {address}"
        );
    }
}

#[test]
fn the_boot_record_goes_in_27_registers_and_reads_back() {
    let words = record().encode(NONCE);
    assert_eq!(
        &words[..11],
        &[
            1, 0x0012, 0x3456, 0x789A, 0xBCDE, 2, 1, 0x0001, 0x0002, 0, 7
        ]
    );
    // "0.2.0-rc.1", two bytes to a register, the first in the high byte.
    assert_eq!(&words[11..17], &[0x302E, 0x322E, 0x302D, 0x7263, 0x2E31, 0]);
    assert_eq!(BootRecord::decode(&words), Ok((NONCE, record())));
    assert_eq!(record().version(), "0.2.0-rc.1");
    assert_eq!(BootRecord::SIMULATED.version(), "simulated");
    assert_eq!(
        BootRecord::decode(&BootRecord::SIMULATED.encode(BootNonce(9))),
        Ok((BootNonce(9), BootRecord::SIMULATED))
    );
}

#[test]
fn a_boot_record_that_cant_mean_anything_is_refused() {
    let words = record().encode(NONCE);
    let with = |at: usize, value: u16| {
        let mut w = words;
        w[at] = value;
        BootRecord::decode(&w)
    };
    let odd = |offset: u16, value: u16| {
        Err(Odd {
            address: BOOT + offset,
            value,
        })
    };
    assert_eq!(with(0, 2), odd(0, 2), "another version");
    assert_eq!(with(5, 3), odd(5, 3), "a source past slot b");
    assert_eq!(with(6, 2), odd(6, 2), "a fallback flag past 1");
    assert_eq!(BootRecord::decode(&words[..26]), odd(0, 26));
    // A version that isn't UTF-8 still decodes, as no version.
    let mut bad = record();
    bad.version[0] = 0xFF;
    assert_eq!(
        BootRecord::decode(&bad.encode(NONCE)).unwrap().1.version(),
        ""
    );
}

#[test]
fn the_boot_record_is_read_whole_or_in_part_and_nothing_past_it() {
    let mut bench = Bench::new();
    let read = |address, quantity| Request::ReadHoldingRegisters { address, quantity };
    let reply = ask(&mut bench, UNIT, &read(BOOT, 27), Instant::ZERO).unwrap();
    let Response::ReadHoldingRegisters { values } = Response::decode(&reply).unwrap() else {
        panic!("a read");
    };
    let mut words = [0; BOOT_LEN];
    values.copy_to(&mut words).unwrap();
    assert_eq!(BootRecord::decode(&words), Ok((NONCE, record())));
    // The source alone.
    let reply = ask(&mut bench, UNIT, &read(205, 1), Instant::ZERO).unwrap();
    assert_eq!(&reply, &[3, 2, 0, 2]);
    // Between the blocks, across the end of either, and the restart block.
    for (address, quantity) in [(136, 64), (199, 1), (199, 2), (226, 2), (227, 1), (300, 5)] {
        let reply = ask(&mut bench, UNIT, &read(address, quantity), Instant::ZERO).unwrap();
        assert_eq!(
            exception_of(&reply),
            Some(ExceptionCode::IllegalDataAddress),
            "{quantity} from {address}"
        );
    }
}

/// The attestation the bench serves: a quoted start.
fn attested() -> Attestation {
    let mut a = Attestation {
        outcome: Outcome::Quoted,
        pcr7: core::array::from_fn(|i| i as u8),
        pcr12: core::array::from_fn(|i| 0x80 | i as u8),
        key: [0x4b; 64],
        signature: [0x51; 64],
        quote_len: 145,
        ..Attestation::NONE
    };
    a.quote[..145].fill(0xa7);
    a
}

#[test]
fn the_attestation_goes_in_two_parts_each_tied_to_the_start() {
    let words = attested().encode(NONCE);
    assert_eq!(words.len(), 208);
    for part in [&words[..104], &words[104..]] {
        assert_eq!(&part[..5], &[1, 0x0012, 0x3456, 0x789A, 0xBCDE]);
    }
    // Quoted, no step, no code, 145 bytes of quote, then PCR 7 from its
    // first byte.
    assert_eq!(&words[5..12], &[0, 0, 0, 0, 145, 0x0001, 0x0203]);
    // The quote starts at payload register 5 + 16 + 16 + 32 + 32 = 101, so
    // its last byte, byte 144, is the high byte of payload register 173:
    // in the second part, past its own 5.
    assert_eq!(words[104 + 5 + 173 - 99], 0xa700);
    assert_eq!(Attestation::decode(&words), Ok((NONCE, attested())));
    assert_eq!(attested().quote().len(), 145);
    for a in [
        Attestation::NONE,
        Attestation {
            outcome: Outcome::NoNonce,
            ..attested_unquoted()
        },
        Attestation {
            outcome: Outcome::Failed {
                step: 4,
                code: 0x8000_0007,
            },
            ..attested_unquoted()
        },
    ] {
        assert_eq!(
            Attestation::decode(&a.encode(BootNonce(9))),
            Ok((BootNonce(9), a))
        );
    }
}

fn attested_unquoted() -> Attestation {
    Attestation {
        quote: [0; QUOTE_MAX],
        quote_len: 0,
        ..attested()
    }
}

#[test]
fn an_attestation_that_cant_mean_anything_is_refused() {
    let words = attested().encode(NONCE);
    let with = |at: usize, value: u16| {
        let mut w = words;
        w[at] = value;
        Attestation::decode(&w)
    };
    let odd = |at: usize, value: u16| {
        Err(Odd {
            address: ATTEST + at as u16,
            value,
        })
    };
    assert_eq!(with(0, 2), odd(0, 2), "another version");
    assert_eq!(
        with(104, 2),
        odd(104, 2),
        "another version in the second part"
    );
    assert_eq!(with(108, 0xBCDF), odd(108, 0xBCDF), "parts of two starts");
    assert_eq!(with(5, 4), odd(5, 4), "an outcome past failed");
    assert_eq!(with(6, 1), odd(6, 1), "a step without a failure");
    assert_eq!(with(8, 1), odd(8, 1), "a code without a failure");
    assert_eq!(with(9, 193), odd(9, 193), "a quote longer than the block");
    assert_eq!(with(207, 1), odd(207, 1), "the spare register");
    // A byte of quote past its length.
    assert_eq!(with(9, 144), odd(104 + 5 + 173 - 99, 0xa700));
    // A quote on a start that wasn't quoted.
    let mut w = Attestation {
        outcome: Outcome::NoNonce,
        ..attested_unquoted()
    }
    .encode(NONCE);
    w[9] = 1;
    assert_eq!(Attestation::decode(&w), odd(9, 1));
    assert_eq!(Attestation::decode(&words[..207]), odd(0, 207));
}

#[test]
fn the_attestation_is_read_in_parts_and_nothing_past_it() {
    let mut bench = Bench::new();
    let read = |address, quantity| Request::ReadHoldingRegisters { address, quantity };
    let mut words = [0; ATTEST_LEN];
    for part in 0..ATTEST_PARTS {
        let address = ATTEST + (part * ATTEST_PART) as u16;
        let reply = ask(&mut bench, UNIT, &read(address, 104), Instant::ZERO).unwrap();
        let Response::ReadHoldingRegisters { values } = Response::decode(&reply).unwrap() else {
            panic!("a read");
        };
        values
            .copy_to(&mut words[part * ATTEST_PART..][..ATTEST_PART])
            .unwrap();
    }
    assert_eq!(Attestation::decode(&words), Ok((NONCE, attested())));
    // The outcome alone.
    let reply = ask(&mut bench, UNIT, &read(405, 1), Instant::ZERO).unwrap();
    assert_eq!(&reply, &[3, 2, 0, 0]);
    for (address, quantity) in [(399, 1), (500, 109), (600, 9), (608, 1), (700, 1)] {
        let reply = ask(&mut bench, UNIT, &read(address, quantity), Instant::ZERO).unwrap();
        assert_eq!(
            exception_of(&reply),
            Some(ExceptionCode::IllegalDataAddress),
            "{quantity} from {address}"
        );
    }
}

#[test]
fn a_restart_is_taken_only_for_this_start_and_only_written_whole() {
    let mut bench = Bench::new();
    let write = |words: &[u16; RESTART_LEN]| {
        let mut buf = [0; 32];
        let n = Request::WriteMultipleRegisters {
            address: RESTART,
            values: Registers::Words(words),
        }
        .encode(&mut buf)
        .unwrap();
        buf[..n].to_vec()
    };
    let mut out = [0; MAX_ADU];
    let mut through = |bench: &mut Bench, pdu: &[u8]| {
        let n = Slave::new(UNIT).handle(bench, UNIT, pdu, Instant::ZERO, &mut out)?;
        let (_, reply) = rtu::split(&out[..n]).unwrap();
        Some(reply.to_vec())
    };
    // Another start's nonce: exception 3, and the node was asked.
    let other = encode_restart(BootNonce(NONCE.0 + 1));
    let reply = through(&mut bench, &write(&other)).unwrap();
    assert_eq!(exception_of(&reply), Some(ExceptionCode::IllegalDataValue));
    // The right nonce with another last word: refused before the node is
    // asked.
    let mut wrong = encode_restart(NONCE);
    wrong[4] = 0x5254;
    let reply = through(&mut bench, &write(&wrong)).unwrap();
    assert_eq!(exception_of(&reply), Some(ExceptionCode::IllegalDataValue));
    assert_eq!(bench.restarts, [BootNonce(NONCE.0 + 1)]);
    // Part of the block: exception 2, and nothing asked.
    let words = encode_restart(NONCE);
    let mut buf = [0; 32];
    let n = Request::WriteMultipleRegisters {
        address: RESTART,
        values: Registers::Words(&words[..4]),
    }
    .encode(&mut buf)
    .unwrap();
    let reply = through(&mut bench, &buf[..n]).unwrap();
    assert_eq!(
        exception_of(&reply),
        Some(ExceptionCode::IllegalDataAddress)
    );
    assert_eq!(bench.restarts.len(), 1);
    // This start's: answered as a write.
    let reply = through(&mut bench, &write(&words)).unwrap();
    assert_eq!(&reply, &[16, 0x01, 0x2C, 0, 5]);
    assert_eq!(bench.restarts, [BootNonce(NONCE.0 + 1), NONCE]);
    assert_eq!(decode_restart(&words), Some(NONCE));
    assert!(bench.offers.is_empty());
}

#[test]
fn a_request_that_cant_be_decoded_gets_the_exception_the_specification_gives() {
    let mut bench = Bench::new();
    let mut out = [0; MAX_ADU];
    let slave = Slave::new(UNIT);
    let mut code = |pdu: &[u8]| {
        let n = slave.handle(&mut bench, UNIT, pdu, Instant::ZERO, &mut out)?;
        let (_, reply) = rtu::split(&out[..n]).unwrap();
        match Response::decode(reply).unwrap() {
            Response::Exception(e) => Some((e.function, e.code)),
            _ => None,
        }
    };
    // An unknown function, a read of no registers, and a write whose byte
    // count disagrees with its quantity.
    assert_eq!(
        code(&[0x2B, 0x0E, 0x01, 0x00]),
        Some((0x2B, ExceptionCode::IllegalFunction))
    );
    assert_eq!(
        code(&[3, 0, 100, 0, 0]),
        Some((3, ExceptionCode::IllegalDataValue))
    );
    assert_eq!(
        code(&[16, 0, 0, 0, 13, 24, 0, 0]),
        Some((16, ExceptionCode::IllegalDataValue))
    );
    // An empty PDU has no function to answer.
    assert_eq!(code(&[]), None);
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 2000,
        failure_persistence: Some(std::boxed::Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn any_lease() -> impl Strategy<Value = Lease> {
    (
        any::<u16>(),
        any::<u64>(),
        any::<u32>(),
        any::<i32>(),
        any::<i32>(),
        any::<u32>(),
    )
        .prop_map(|(issuer, nonce, sequence, w, var, ms)| Lease {
            issuer: IssuerId(issuer),
            boot_nonce: BootNonce(nonce),
            sequence,
            setpoint: Watts(w),
            reactive: Vars(var),
            duration: Duration::from_millis(u64::from(ms)),
        })
}

fn any_status() -> impl Strategy<Value = LeaseStatus> {
    prop_oneof![
        Just(LeaseStatus::NeverHeld),
        (any::<i32>(), any::<i32>(), any::<u32>()).prop_map(|(w, var, ms)| LeaseStatus::Valid {
            setpoint: Watts(w),
            reactive: Vars(var),
            remaining: Duration::from_millis(u64::from(ms)),
        }),
        any::<u32>().prop_map(|ms| LeaseStatus::Lapsed {
            since: Duration::from_millis(u64::from(ms))
        }),
    ]
}

fn any_telemetry() -> impl Strategy<Value = Telemetry> {
    let rejected = prop::sample::select(std::vec![
        Rejected::WrongIssuer,
        Rejected::WrongBootNonce,
        Rejected::StaleSequence,
        Rejected::ZeroDuration
    ]);
    let battery = prop_oneof![
        Just(Battery::Simulated),
        Just(Battery::Silent),
        (any::<i32>(), any::<i32>()).prop_map(|(output_w, output_var)| Battery::Fresh {
            output_w,
            output_var
        }),
    ];
    let plc = prop_oneof![
        Just(Plc::Absent),
        Just(Plc::Silent),
        (0_u16..4, any::<[bool; 3]>()).prop_map(|(trip, [contactor, enable, feedback])| {
            Plc::Fresh(Status {
                trip: Trip::from_code(trip).unwrap(),
                contactor,
                enable,
                feedback,
            })
        }),
    ];
    (
        (any::<u64>(), any_status(), any::<Option<u32>>()),
        prop::option::of(prop::result::maybe_err(Just(()), rejected)),
        (any::<i32>(), any::<i32>(), prop::option::of(0_u16..=1000)),
        (battery, plc),
        any::<[u16; 5]>(),
    )
        .prop_map(
            |(
                (nonce, lease, last_sequence),
                last_offer,
                (output_w, output_var, soc),
                (battery, plc),
                counts,
            )| Telemetry {
                boot_nonce: BootNonce(nonce),
                lease,
                last_sequence,
                last_offer,
                output_w,
                output_var,
                soc: soc.map(Soc::from_permille),
                battery,
                plc,
                widest_step_ms: counts[0],
                cycle_ms: counts[1],
                field_timeouts: counts[2],
                link_dropped: counts[3],
                field_dropped: counts[4],
            },
        )
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn any_lease_reads_back_as_it_was_written(lease in any_lease()) {
        prop_assert_eq!(decode_lease(&encode_lease(&lease)), Some(lease));
    }

    #[test]
    fn any_telemetry_reads_back_as_it_was_written(t in any_telemetry()) {
        prop_assert_eq!(Telemetry::decode(&t.encode()), Ok(t));
    }

    /// Any registers decode as telemetry or are refused, never a panic,
    /// and whatever decodes encodes back to the same registers, but for
    /// the setpoints of a lease that isn't in force, which mean nothing.
    #[test]
    fn any_registers_decode_as_telemetry_or_are_refused(
        words in prop::collection::vec(any::<u16>(), TELEMETRY_LEN),
        small in prop::collection::vec(0_u16..4, TELEMETRY_LEN),
    ) {
        // Small values get past the checks far more often.
        for w in [&words, &small] {
            let mut w = w.clone();
            w[0] = VERSION;
            if let Ok(t) = Telemetry::decode(&w) {
                let mut back = t.encode();
                if w[5] != 1 {
                    back[8..12].copy_from_slice(&w[8..12]);
                }
                if w[12] == 0 {
                    back[13..15].copy_from_slice(&w[13..15]);
                }
                if w[5] == 0 {
                    back[6..8].copy_from_slice(&w[6..8]);
                }
                if w[21] != 1 {
                    back[22..26].copy_from_slice(&w[22..26]);
                }
                if w[26] != 1 {
                    back[27..31].copy_from_slice(&w[27..31]);
                }
                prop_assert_eq!(&back[..], &w[..]);
            }
        }
    }

    /// Whatever PDU arrives, the slave answers it or stays silent, never a
    /// panic, and offers a lease only for a write of exactly the lease
    /// block, addressed to it.
    #[test]
    fn only_a_whole_lease_block_write_offers_a_lease(
        unit in prop_oneof![Just(UNIT), any::<u8>()],
        pdu in prop_oneof![
            prop::collection::vec(any::<u8>(), 0..40),
            // A function code 16 write, often of the lease block itself.
            (prop_oneof![Just(0_u16), 0_u16..20], prop_oneof![Just(13_usize), 1_usize..=13])
                .prop_map(|(address, len)| {
                    let words = encode_lease(&lease(1));
                    let mut buf = [0; 256];
                    let values = Registers::Words(&words[..len]);
                    let n = Request::WriteMultipleRegisters { address, values }.encode(&mut buf).unwrap();
                    buf[..n].to_vec()
                }),
        ],
    ) {
        let mut bench = Bench::new();
        let mut out = [0; MAX_ADU];
        let reply = Slave::new(UNIT).handle(&mut bench, unit, &pdu, Instant::ZERO, &mut out);
        let whole = unit == UNIT
            && matches!(
                Request::decode(&pdu),
                Ok(Request::WriteMultipleRegisters { address: LEASE, values }) if values.len() == LEASE_LEN
            );
        prop_assert_eq!(bench.offers.len(), usize::from(whole));
        if unit != UNIT {
            prop_assert!(reply.is_none());
        }
        if let Some(n) = reply {
            prop_assert!(rtu::split(&out[..n]).is_ok());
        }
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn any_boot_record_reads_back_as_it_was_written(
        source in prop_oneof![Just(BootSource::BuiltIn), Just(BootSource::SlotA), Just(BootSource::SlotB)],
        fallback in any::<bool>(),
        version in any::<[u8; 32]>(),
        security_version in any::<u32>(),
        floor in any::<u32>(),
        nonce in any::<u64>(),
    ) {
        let r = BootRecord { source, fallback, version, security_version, floor };
        prop_assert_eq!(BootRecord::decode(&r.encode(BootNonce(nonce))), Ok((BootNonce(nonce), r)));
    }

    #[test]
    fn any_attestation_reads_back_as_it_was_written(
        kind in 0_u8..4,
        step in any::<u16>(),
        code in any::<u32>(),
        pcr7 in any::<[u8; 32]>(),
        key in any::<[u8; 32]>(),
        len in 0_usize..=QUOTE_MAX,
        fill in any::<u8>(),
        nonce in any::<u64>(),
    ) {
        let outcome = match kind {
            0 => Outcome::Quoted,
            1 => Outcome::NoTpm,
            2 => Outcome::NoNonce,
            _ => Outcome::Failed { step, code },
        };
        let mut a = Attestation { outcome, pcr7, pcr12: key, ..Attestation::NONE };
        a.key[..32].copy_from_slice(&key);
        a.signature[32..].copy_from_slice(&pcr7);
        if outcome == Outcome::Quoted {
            a.quote[..len].fill(fill);
            a.quote_len = len as u16;
        }
        prop_assert_eq!(Attestation::decode(&a.encode(BootNonce(nonce))), Ok((BootNonce(nonce), a)));
    }

    #[test]
    fn no_block_decodes_into_a_panic(words in prop::collection::vec(any::<u16>(), 208)) {
        let _ = Attestation::decode(&words);
    }

    /// A restart request is only ever the five registers that name a
    /// nonce and end in the fixed word.
    #[test]
    fn only_the_fixed_word_makes_a_restart_request(
        words in prop::collection::vec(any::<u16>(), 0..8),
        nonce in any::<u64>(),
    ) {
        prop_assert_eq!(decode_restart(&encode_restart(BootNonce(nonce))), Some(BootNonce(nonce)));
        let decoded = decode_restart(&words);
        prop_assert_eq!(decoded.is_some(), words.len() == 5 && words[4] == RESTART_WORD);
    }
}
