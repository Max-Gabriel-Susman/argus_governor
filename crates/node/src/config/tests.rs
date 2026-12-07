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
            carrier: Carrier::Serial(Serial::rtu(19_200)),
            bus: field::Config::new(Format::rtu(19_200)),
            plc: Some(plc),
        }),
        ..simulated()
    }
}

/// The field network: the node at 192.168.50.10/24, the PLC at .20 and the
/// battery's controller at .30, both on port 502.
fn on_the_network() -> Config {
    let profile = Profile::decode(SAMPLE_PROFILE).unwrap();
    Config {
        field: Some(Field {
            carrier: Carrier::Network(Network {
                address: [192, 168, 50, 10],
                prefix: 24,
                plc: Some(Endpoint {
                    address: [192, 168, 50, 20],
                    port: 502,
                }),
                battery: Some(Endpoint {
                    address: [192, 168, 50, 30],
                    port: 502,
                }),
            }),
            bus: field::Config::tcp(),
            plc: Some(1),
        }),
        battery: Battery::Field { unit: 2, profile },
        ..simulated()
    }
}

#[test]
fn the_field_network_round_trips() {
    let config = on_the_network();
    let bytes = encoded(&config);
    assert!(bytes.len() <= MAX_ENCODED);
    assert_eq!(Config::decode(&bytes), Ok(config));
}

#[test]
fn each_field_of_the_network_is_checked() {
    let base = encoded(&on_the_network());
    // Offsets: field kind 12, address 13..17, prefix 17, period 18..20,
    // timeout 20..22, turnaround 22..24, retries 24, heartbeat 25..27,
    // PLC 27, its address 28..32 and port 32..34, the battery's address
    // 34..38 and port 38..40, spare 40, battery 41.
    assert_eq!(base[12], 2);
    assert_eq!(base[41..43], [1, 2]);
    let cases: [(usize, &[u8], Invalid); 17] = [
        (12, &[3], Invalid::Flag(3)),
        (17, &[7], Invalid::Address),
        (17, &[31], Invalid::Address),
        (13, &[192, 168, 50, 0], Invalid::Address),
        (13, &[192, 168, 50, 255], Invalid::Address),
        (13, &[127, 0, 0, 1], Invalid::Address),
        (18, &[0, 0], Invalid::Timing),
        (27, &[0], Invalid::Endpoints),
        (28, &[0, 0, 0, 0, 0, 0], Invalid::Endpoints),
        (28, &[192, 168, 51, 20], Invalid::Endpoint),
        (28, &[192, 168, 50, 10], Invalid::Endpoint),
        (28, &[192, 168, 50, 255], Invalid::Endpoint),
        (32, &[0, 0], Invalid::Endpoint),
        (34, &[0, 0, 0, 0], Invalid::Endpoint),
        (34, &[10, 0, 0, 30], Invalid::Endpoint),
        (40, &[1], Invalid::Flag(1)),
        (41, &[0], Invalid::Endpoints),
    ];
    for (at, patch, problem) in cases {
        let mut bytes = base.clone();
        bytes[at..at + patch.len()].copy_from_slice(patch);
        if at == 41 {
            // A simulated battery: the profile goes, and the battery's
            // address is left with nothing there.
            bytes.truncate(42);
            bytes.extend_from_slice(&[0, 0]);
        }
        recrc(&mut bytes);
        assert_eq!(Config::decode(&bytes), Err(problem), "patch at {at}");
    }
}

#[test]
fn on_link_means_a_host_on_the_nodes_subnet() {
    let Some(Field {
        carrier: Carrier::Network(network),
        ..
    }) = on_the_network().field
    else {
        unreachable!()
    };
    assert!(network.on_link([192, 168, 50, 1]));
    assert!(network.on_link([192, 168, 50, 254]));
    for off in [
        [192, 168, 50, 0],
        [192, 168, 50, 255],
        [192, 168, 49, 1],
        [10, 0, 0, 1],
    ] {
        assert!(!network.on_link(off), "{off:?}");
    }
    let wide = Network {
        prefix: 0,
        ..network
    };
    assert!(wide.on_link([10, 0, 0, 1]));
    let past = Network {
        prefix: 40,
        ..network
    };
    assert!(!past.on_link([192, 168, 50, 11]));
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
        (12, &[3], Invalid::Flag(3)),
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

/// The node's subnet 10.20.0.0/16 or 192.168.7.0/24, its address and two
/// more hosts on it.
fn any_network() -> impl Strategy<Value = (Network, Endpoint, Endpoint)> {
    (
        any::<bool>(),
        1u16..=200,
        201u16..=400,
        401u16..=600,
        any::<u16>(),
        any::<u16>(),
    )
        .prop_map(|(wide, me, plc, battery, p1, p2)| {
            let host = |n: u16| {
                if wide {
                    [10, 20, (n >> 8) as u8, n as u8]
                } else {
                    [192, 168, 7, (n % 254 + 1) as u8]
                }
            };
            let (plc, battery) = if wide {
                (plc, battery)
            } else {
                (me + 1, me + 2)
            };
            let me = if wide { me } else { me % 200 };
            let end = |n, port: u16| Endpoint {
                address: host(n),
                port: port.max(1),
            };
            (
                Network {
                    address: host(me),
                    prefix: if wide { 16 } else { 24 },
                    plc: None,
                    battery: None,
                },
                end(plc, p1),
                end(battery, p2),
            )
        })
}

fn any_config() -> impl Strategy<Value = Config> {
    let carrier = prop_oneof![
        any_serial().prop_map(|s| (Carrier::Serial(s), None)),
        any_network().prop_map(|(n, plc, battery)| (Carrier::Network(n), Some((plc, battery)))),
    ];
    let field = (
        carrier,
        1u64..=60_000,
        1u64..=60_000,
        0u64..=60_000,
        any::<u8>(),
        1u64..=60_000,
        proptest::option::of(1u8..=MAX_UNIT),
    )
        .prop_map(
            |((carrier, ends), period, timeout, turnaround, retries, heartbeat, plc)| {
                (
                    Field {
                        carrier,
                        bus: field::Config {
                            wire: match carrier {
                                Carrier::Serial(serial) => field::Wire::Rtu(serial.format),
                                Carrier::Network(_) => field::Wire::Tcp,
                            },
                            period: Duration::from_millis(period),
                            timeout: Duration::from_millis(timeout),
                            retries,
                            turnaround: Duration::from_millis(turnaround),
                            heartbeat_timeout: Duration::from_millis(heartbeat),
                        },
                        plc,
                    },
                    ends,
                )
            },
        );
    let profile = Profile::decode(SAMPLE_PROFILE).unwrap();
    (
        any_serial(),
        proptest::option::of(field),
        proptest::option::of(1u8..=MAX_UNIT),
    )
        .prop_map(move |(link, field, unit)| {
            let battery = match (field, unit) {
                (Some(_), Some(unit)) => Battery::Field { unit, profile },
                _ => Battery::Simulated,
            };
            // On the network, each slave there has an address.
            let field = field.map(|(mut field, ends)| {
                if let (Carrier::Network(network), Some((plc, at))) = (&mut field.carrier, ends) {
                    network.plc = field.plc.map(|_| plc);
                    network.battery = matches!(battery, Battery::Field { .. }).then_some(at);
                }
                field
            });
            Config {
                link,
                battery,
                field,
            }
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
