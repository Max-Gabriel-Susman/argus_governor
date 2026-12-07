//! The codec against payloads made by another implementation: Google's
//! protobuf runtime for Python, from the published Sparkplug B schema
//! (Eclipse Tahu's `sparkplug_b.proto`, compiled by grpcio-tools), by
//! `vectors/make_vectors.py`. Each vector is decoded and compared with what
//! this crate expects, and, unless it holds fields this crate doesn't use,
//! what this crate encodes for it must be the same bytes.

use governor_sparkplug::codec::{Metric, Payload, Value};
use governor_sparkplug::metrics::{self, Birth, Command, Lease, Telemetry};
use governor_uplink::{Health, LeaseState, PlcState, Sample};

const VECTORS: &str = include_str!("../vectors/payloads.txt");
const NOW: u64 = 1_764_500_000_000;
const SAMPLE_MS: u64 = NOW - 1000;

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex: {text}");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn vector(name: &str) -> Vec<u8> {
    let line = VECTORS
        .lines()
        .find(|line| line.split(' ').next() == Some(name))
        .unwrap_or_else(|| panic!("no vector named {name}"));
    unhex(line.split(' ').nth(1).unwrap_or(""))
}

/// Decodes to `expected`, and `expected` encodes to the same bytes.
fn both_ways(name: &str, expected: &Payload) {
    let bytes = vector(name);
    assert_eq!(
        Payload::decode(&bytes).as_ref(),
        Ok(expected),
        "decoding {name}"
    );
    assert_eq!(expected.encode(), bytes, "encoding {name}");
}

#[test]
fn every_vector_in_the_file_is_checked_here() {
    let names: Vec<_> = VECTORS
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.split(' ').next().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "empty",
            "death_bdseq_200",
            "birth_bdseq_4_acked_77_lease_41",
            "data_seq_17_leased",
            "data_seq_255_replay_unleased",
            "health_seq_1_lapsed",
            "lease_command",
            "rebirth_and_ack_command",
            "unused_fields_skipped",
            "widest_values",
            "value_types_skipped",
        ]
    );
}

#[test]
fn an_empty_payload_matches() {
    both_ways("empty", &Payload::default());
}

#[test]
fn the_death_matches() {
    both_ways("death_bdseq_200", &metrics::death(200));
}

#[test]
fn the_birth_matches() {
    let site = Birth {
        boot_nonce: 0xFEED_FACE_CAFE_0042,
        last_lease_sequence: Some(41),
        acked: Some(77),
        stream: 9,
    };
    let payload = metrics::birth(NOW, 4, 0, &site);
    assert_eq!(metrics::read_birth(&payload), Some(site));
    both_ways("birth_bdseq_4_acked_77_lease_41", &payload);
}

#[test]
fn a_live_records_data_matches() {
    let record = Telemetry {
        stream: 9,
        sequence: 1234,
        historical: false,
        lost: 3,
        sample: Sample {
            time_ms: SAMPLE_MS,
            output_w: -2500,
            output_var: 700,
            soc_permille: 512,
            lease_w: Some(-3000),
            lease_var: Some(1500),
        },
    };
    let payload = metrics::data(NOW, 17, &record);
    both_ways("data_seq_17_leased", &payload);
    assert_eq!(metrics::read_data(&payload), Some(record));
}

#[test]
fn a_replayed_records_data_matches() {
    let record = Telemetry {
        stream: u64::MAX,
        sequence: 1,
        historical: true,
        lost: 0,
        sample: Sample {
            time_ms: SAMPLE_MS,
            output_w: 0,
            output_var: -1,
            soc_permille: 1000,
            lease_w: None,
            lease_var: None,
        },
    };
    let payload = metrics::data(NOW, 255, &record);
    both_ways("data_seq_255_replay_unleased", &payload);
    assert_eq!(metrics::read_data(&payload), Some(record));
}

#[test]
fn a_health_report_matches() {
    let health = Health {
        time_ms: SAMPLE_MS,
        lease: LeaseState::Lapsed,
        since_renewal_ms: Some(12_500),
        backlog: 40,
        oldest_unacked_ms: None,
        replay_per_s: 3,
        thinning: 4,
        plc: Some(PlcState::Tripped),
    };
    let payload = metrics::health(NOW, 1, &health);
    both_ways("health_seq_1_lapsed", &payload);
    assert_eq!(metrics::read_health(&payload), Some(health));
    assert_eq!(metrics::read_data(&payload), None);
}

#[test]
fn a_lease_command_matches_and_reads_as_the_lease() {
    let lease = Lease {
        issuer: u16::MAX,
        boot_nonce: u64::MAX - 1,
        sequence: 42,
        setpoint_w: -5000,
        setpoint_var: -2200,
        duration_ms: 6000,
    };
    // The vector is a lease the way a host may send it: by name, with each
    // metric's datatype and no timestamp. The stand-in host's own leases
    // leave the datatypes out and carry a timestamp; otherwise they're the
    // same.
    let mut payload = metrics::lease_command(NOW, &lease);
    payload.timestamp = None;
    for (metric, name) in payload.metrics.iter_mut().zip(metrics::Name::LEASE) {
        metric.datatype = Some(name.datatype() as u32);
    }
    both_ways("lease_command", &payload);
    assert_eq!(metrics::commands(&payload), [Command::Lease(lease)]);
}

#[test]
fn a_hosts_rebirth_reads_as_a_command_and_an_ack_without_its_stream_is_refused() {
    let payload = Payload::decode(&vector("rebirth_and_ack_command")).unwrap();
    assert_eq!((payload.timestamp, payload.seq), (Some(NOW), Some(3)));
    // The vector's ack is `Telemetry/Ack` alone, by alias, as a host sent
    // it before an ack named its stream.
    assert_eq!(
        metrics::commands(&payload),
        [
            Command::Rebirth,
            Command::Refused(metrics::Refusal::IncompleteAck {
                missing: metrics::Name::AckStream
            })
        ]
    );
    assert_eq!(payload.encode(), vector("rebirth_and_ack_command"));
}

#[test]
fn fields_this_crate_doesnt_use_are_skipped() {
    let payload = Payload::decode(&vector("unused_fields_skipped")).unwrap();
    let named = |name: &str, datatype: Option<u32>, value: Option<Value>| Metric {
        name: Some(name.into()),
        datatype,
        value,
        ..Metric::default()
    };
    let expected = Payload {
        timestamp: Some(1),
        metrics: vec![
            Metric {
                alias: Some(5),
                ..named("kept", Some(3), Some(Value::Int(-7i32 as u32)))
            },
            named("a float", Some(9), None),
            named("a double", Some(10), None),
            named("some bytes", Some(17), None),
            named("Größe µ", None, Some(Value::String("ünïcode ✓".into()))),
        ],
        seq: Some(2),
    };
    assert_eq!(payload, expected);
}

#[test]
fn the_widest_values_match() {
    let expected = Payload {
        timestamp: Some(u64::MAX),
        metrics: vec![
            Metric {
                alias: Some(u64::MAX),
                timestamp: Some(u64::MAX),
                datatype: Some(u32::MAX),
                value: Some(Value::Int(u32::MAX)),
                ..Metric::default()
            },
            Metric {
                value: Some(Value::Long(u64::MAX)),
                ..Metric::default()
            },
        ],
        seq: Some(u64::MAX),
    };
    both_ways("widest_values", &expected);
}

#[test]
fn dataset_template_and_extension_values_are_skipped_whole() {
    let payload = Payload::decode(&vector("value_types_skipped")).unwrap();
    let named = |name: &str, datatype: Option<u32>| Metric {
        name: Some(name.into()),
        datatype,
        ..Metric::default()
    };
    let expected = Payload {
        seq: Some(9),
        metrics: vec![
            named("a dataset", Some(16)),
            named("a template", Some(19)),
            named("an extension", None),
            Metric {
                alias: Some(6),
                datatype: Some(11),
                value: Some(Value::Boolean(true)),
                ..Metric::default()
            },
        ],
        ..Payload::default()
    };
    assert_eq!(payload, expected);
}
