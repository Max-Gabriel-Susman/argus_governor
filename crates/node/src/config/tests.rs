use std::vec::Vec;

use proptest::prelude::*;

use super::*;

fn encoded(config: &Config) -> Vec<u8> {
    let mut out = [0; MAX_ENCODED];
    let n = config.encode(&mut out).unwrap();
    out[..n].to_vec()
}

fn simulated() -> Config {
    Config {
        link: Serial::rtu(19_200),
        field: None,
        battery: Battery::Simulated,
    }
}

fn with_plc(plc: u8) -> Config {
    Config {
        field: Some(Field {
            serial: Serial::rtu(19_200),
            bus: field::Config::new(Format::rtu(19_200)),
            plc: Some(plc),
        }),
        ..simulated()
    }
}

#[test]
fn a_simulated_battery_and_nothing_on_com2_round_trips() {
    let config = simulated();
    let bytes = encoded(&config);
    assert_eq!(&bytes[..5], b"GNOD\x01");
    assert_eq!(Config::decode(&bytes), Ok(config));
}

#[test]
fn a_plc_on_the_field_bus_round_trips() {
    let config = with_plc(1);
    assert_eq!(Config::decode(&encoded(&config)), Ok(config));
}

#[cfg(feature = "json")]
#[test]
fn each_profile_in_profiles_round_trips_as_the_field_battery() {
    use crate::profile::json::parse;
    for json in [
        include_str!("../../../../profiles/sunspec.json"),
        include_str!("../../../../profiles/vendor-awkward.json"),
    ] {
        let profile = parse(json).unwrap().profile;
        let config = Config {
            battery: Battery::Field { unit: 2, profile },
            ..with_plc(1)
        };
        let bytes = encoded(&config);
        assert!(bytes.len() <= MAX_ENCODED);
        assert_eq!(Config::decode(&bytes), Ok(config));
    }
}

#[test]
fn a_field_battery_at_unit_0_or_past_247_is_refused() {
    let profile = Profile::decode(SAMPLE_PROFILE).unwrap();
    let config = Config {
        battery: Battery::Field { unit: 2, profile },
        ..with_plc(1)
    };
    let base = encoded(&config);
    // The battery's kind at 31, its unit at 32.
    assert_eq!(base[31..33], [1, 2]);
    for unit in [0, 248, 255] {
        let mut bytes = base.clone();
        bytes[32] = unit;
        recrc(&mut bytes);
        assert_eq!(Config::decode(&bytes), Err(Invalid::Unit(unit)));
    }
}

/// Rewrites the CRC after a change, so the check under test is the one
/// that fails rather than the CRC.
fn recrc(bytes: &mut [u8]) {
    let n = bytes.len() - 2;
    let crc = rtu::crc(&bytes[..n]);
    bytes[n..].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn each_field_is_checked() {
    let base = encoded(&with_plc(1));
    // Offsets: magic 0..4, version 4, link 5..12 (baud 5..9, parity 9,
    // stop 10, direction 11), field flag 12, field line 13..20, period
    // 20..22, timeout 22..24, turnaround 24..26, retries 26, heartbeat
    // 27..29, PLC 29, spare 30, battery 31.
    let cases: [(usize, &[u8], Invalid); 15] = [
        (0, b"X", Invalid::Magic),
        (4, &[2], Invalid::Version(2)),
        (5, &[0, 0, 0, 0], Invalid::Baud(0)),
        (5, &[0, 1, 0xC2, 0x01], Invalid::Baud(115_201)),
        (9, &[3], Invalid::Parity(3)),
        (10, &[0], Invalid::StopBits(0)),
        (11, &[2], Invalid::Direction(2)),
        (12, &[2], Invalid::Flag(2)),
        (20, &[0, 0], Invalid::Timing),
        (22, &[0, 0], Invalid::Timing),
        (27, &[0, 0], Invalid::Timing),
        (29, &[248], Invalid::Unit(248)),
        (30, &[1], Invalid::Flag(1)),
        (31, &[2], Invalid::BatteryKind(2)),
        (17, &[3], Invalid::Parity(3)),
    ];
    for (at, patch, problem) in cases {
        let mut bytes = base.clone();
        bytes[at..at + patch.len()].copy_from_slice(patch);
        recrc(&mut bytes);
        assert_eq!(Config::decode(&bytes), Err(problem), "patch at {at}");
    }
}

#[test]
fn a_battery_on_a_field_bus_the_node_lacks_is_refused() {
    // The field battery with no field bus: put it together by hand, since
    // encode() writes whatever it's given.
    let mut bytes = encoded(&simulated());
    let n = bytes.len() - 2;
    bytes.truncate(n - 1);
    bytes.extend_from_slice(&[1, 2]);
    let mut blob = [0; profile::MAX_ENCODED];
    let profile = Profile::decode(SAMPLE_PROFILE).unwrap();
    let len = profile.encode(&mut blob).unwrap();
    bytes.extend_from_slice(&(len as u16).to_be_bytes());
    bytes.extend_from_slice(&blob[..len]);
    bytes.extend_from_slice(&[0, 0]);
    recrc(&mut bytes);
    assert_eq!(Config::decode(&bytes), Err(Invalid::NoFieldBus));
}

/// A profile in binary: holding registers, high word first, every point
/// at a fixed scale of 0 (a battery that reads and writes whole W, var
/// and per mille), no gates and no write enable.
const SAMPLE_PROFILE: &[u8] = &[
    b'G', b'P', b'R', b'F', 1, 2, 0, 0, //
    0, 10, 0, 0, 0, 0, // W, int16
    0, 11, 0, 0, 0, 0, // var, int16
    0, 12, 1, 0, 0, 0, // SoC, uint16
    0, 20, 0, 0, 0, 0, // WSet, int16
    0, 21, 0, 0, 0, 0, // VarSet, int16
    0, 22, 1, 0, 0, 0, // heartbeat, uint16
    0, 23, 1, 0, 0, 0, // enable, uint16
];

#[test]
fn bytes_left_before_the_crc_are_refused() {
    let mut bytes = encoded(&simulated());
    let n = bytes.len() - 2;
    bytes.insert(n, 0);
    recrc(&mut bytes);
    assert_eq!(Config::decode(&bytes), Err(Invalid::Trailing));
}

fn any_serial() -> impl Strategy<Value = Serial> {
    (
        1u32..=MAX_BAUD,
        prop_oneof![Just(Parity::None), Just(Parity::Odd), Just(Parity::Even)],
        1u8..=2,
        any::<bool>(),
    )
        .prop_map(|(baud, parity, stop_bits, rts)| Serial {
            format: Format {
                baud,
                parity,
                stop_bits,
            },
            direction: if rts { Direction::Rts } else { Direction::Auto },
        })
}

fn any_config() -> impl Strategy<Value = Config> {
    let field = (
        any_serial(),
        1u64..=60_000,
        1u64..=60_000,
        0u64..=60_000,
        any::<u8>(),
        1u64..=60_000,
        proptest::option::of(1u8..=MAX_UNIT),
    )
        .prop_map(
            |(serial, period, timeout, turnaround, retries, heartbeat, plc)| Field {
                serial,
                bus: field::Config {
                    format: serial.format,
                    period: Duration::from_millis(period),
                    timeout: Duration::from_millis(timeout),
                    retries,
                    turnaround: Duration::from_millis(turnaround),
                    heartbeat_timeout: Duration::from_millis(heartbeat),
                },
                plc,
            },
        );
    let profile = Profile::decode(SAMPLE_PROFILE).unwrap();
    (
        any_serial(),
        proptest::option::of(field),
        proptest::option::of(1u8..=MAX_UNIT),
    )
        .prop_map(move |(link, field, unit)| Config {
            link,
            battery: match (field, unit) {
                (Some(_), Some(unit)) => Battery::Field { unit, profile },
                _ => Battery::Simulated,
            },
            field,
        })
}

proptest! {
    #[test]
    fn every_configuration_round_trips(config in any_config()) {
        prop_assert_eq!(Config::decode(&encoded(&config)), Ok(config));
    }

    /// A CRC-16 catches every burst of 16 bits or fewer, so any one byte
    /// changed is caught, whatever the byte and wherever it is.
    #[test]
    fn any_one_byte_changed_is_refused(config in any_config(), at in any::<prop::sample::Index>(), flip in 1u8..=255) {
        let mut bytes = encoded(&config);
        let i = at.index(bytes.len());
        bytes[i] ^= flip;
        prop_assert!(Config::decode(&bytes).is_err());
    }

    #[test]
    fn a_configuration_cut_short_is_refused(config in any_config(), at in any::<prop::sample::Index>()) {
        let bytes = encoded(&config);
        let n = at.index(bytes.len());
        prop_assert!(Config::decode(&bytes[..n]).is_err());
    }
}
