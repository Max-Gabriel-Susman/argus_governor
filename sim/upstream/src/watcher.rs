//! `governor_upstream watch`: a subscriber to a Sparkplug group's node
//! topics, for the outage drill's check 4. It's a client of its own, so it
//! stays connected while the host is stopped, frozen or restarted, and sees
//! what a site publishes whether or not a host is there to hear it. It
//! prints one line for each NBIRTH, NDATA and NDEATH, in the order the
//! broker delivered them, and judges nothing itself: the drill does. It
//! never connects again: if its one connection ends, it says so and exits
//! 1, since a watcher that may have missed messages can't vouch for their
//! order.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use governor_mqtt::client::{Config as MqttConfig, Event as MqttEvent};
use governor_mqtt::connection;
use governor_mqtt::packet::QoS;
use governor_mqtt::tls;
use governor_sparkplug::codec::Payload;
use governor_sparkplug::metrics;
use governor_sparkplug::topic::{Id, Kind, Topic};

use crate::sparkplug::mqtt_clock;

/// What `watch` was asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub broker: SocketAddr,
    /// The directory scripts/make-certs.sh made: ca.crt, and the watcher's
    /// certificate and key, named for its client ID.
    pub certs: PathBuf,
    /// Its MQTT client ID and the name of its certificate.
    pub client: Id,
    pub group: Id,
}

/// Watches until the connection ends: exit 1, or 2 if it never started.
pub async fn run(options: Options) -> ExitCode {
    let file = |name: &str| options.certs.join(name);
    let client = options.client.as_str();
    let config = match tls::client_config_from_files(
        &file("ca.crt"),
        &file(&format!("{client}.crt")),
        &file(&format!("{client}.key")),
    ) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("governor_upstream watch: --certs: {e}");
            return ExitCode::from(2);
        }
    };
    let address = options.broker;
    let stream = match tls::connect(address, &address.ip().to_string(), config).await {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("governor_upstream watch: can't reach the broker at {address}: {e}");
            return ExitCode::from(2);
        }
    };
    let (handle, mut events) =
        match connection::spawn(MqttConfig::new(client), stream, mqtt_clock()) {
            Ok(spawned) => spawned,
            Err(e) => {
                eprintln!("governor_upstream watch: can't connect to the broker: {e:?}");
                return ExitCode::from(2);
            }
        };
    let filter = format!("spBv1.0/{}/+/+", options.group);
    let mut out = io::stdout().lock();
    while let Some(event) = events.recv().await {
        match event {
            MqttEvent::Connected => {
                if handle
                    .subscribe(&[(&filter, QoS::AtLeastOnce)])
                    .await
                    .is_err()
                {
                    break;
                }
            }
            MqttEvent::Subscribed { results, .. } => {
                if results.iter().any(Option::is_none) {
                    say(
                        &mut out,
                        &format!("the broker refused the subscription to {filter}"),
                    );
                    return ExitCode::FAILURE;
                }
                say(&mut out, &format!("connected, subscribed to {filter}"));
            }
            MqttEvent::Message(publish) => {
                if let Some(line) = line(&publish.topic, &publish.payload) {
                    say(&mut out, &line);
                }
            }
            MqttEvent::Closed(why) => {
                say(&mut out, &format!("the connection ended: {why:?}"));
                return ExitCode::FAILURE;
            }
            _ => {}
        }
    }
    say(&mut out, "the connection ended");
    ExitCode::FAILURE
}

/// One line on stdout, at once, so the drill reads it as it happens.
fn say(out: &mut impl Write, line: &str) {
    let _ = writeln!(out, "watch: {line}");
    let _ = out.flush();
}

/// The line for one message: `NBIRTH node=N bd_seq=B seq=S`,
/// `NDATA node=N seq=S` or `NDEATH node=N bd_seq=B`, with `none` for a
/// bdSeq or seq the payload doesn't carry, and `undecodable` in place of
/// them for a payload that isn't one. None for anything else, such as an
/// NCMD or another group's topic.
pub fn line(topic: &str, payload: &[u8]) -> Option<String> {
    let Some(Topic::Node {
        kind, edge_node, ..
    }) = Topic::parse(topic)
    else {
        return None;
    };
    let name = match kind {
        Kind::NBirth | Kind::NData | Kind::NDeath => kind.as_str(),
        Kind::NCmd => return None,
    };
    let Ok(payload) = Payload::decode(payload) else {
        return Some(format!("{name} node={edge_node} undecodable"));
    };
    let bd_seq = metrics::read_bd_seq(&payload).map_or(String::from("none"), |b| b.to_string());
    let seq = payload.seq.map_or(String::from("none"), |s| s.to_string());
    Some(match kind {
        Kind::NBirth => format!("{name} node={edge_node} bd_seq={bd_seq} seq={seq}"),
        Kind::NData => format!("{name} node={edge_node} seq={seq}"),
        _ => format!("{name} node={edge_node} bd_seq={bd_seq}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_sparkplug::metrics::{Birth, Telemetry};
    use governor_uplink::Sample;

    fn record() -> Telemetry {
        Telemetry {
            stream: 9,
            sequence: 4,
            historical: false,
            lost: 0,
            sample: Sample {
                time_ms: 1_764_500_000_000,
                output_w: 3000,
                output_var: 0,
                soc_permille: 500,
                lease_w: None,
                lease_var: None,
            },
        }
    }

    #[test]
    fn each_node_message_reads_as_one_line_with_its_bd_seq_and_seq() {
        let birth = Birth {
            boot_nonce: 1,
            last_lease_sequence: None,
            acked: None,
            stream: 9,
        };
        let nbirth = metrics::birth(1_764_500_000_000, 3, 0, &birth).encode();
        assert_eq!(
            line("spBv1.0/bench/NBIRTH/bench-1", &nbirth).as_deref(),
            Some("NBIRTH node=bench-1 bd_seq=3 seq=0")
        );
        let ndata = metrics::data(1_764_500_000_000, 7, &record()).encode();
        assert_eq!(
            line("spBv1.0/bench/NDATA/bench-1", &ndata).as_deref(),
            Some("NDATA node=bench-1 seq=7")
        );
        let ndeath = metrics::death(3).encode();
        assert_eq!(
            line("spBv1.0/bench/NDEATH/bench-1", &ndeath).as_deref(),
            Some("NDEATH node=bench-1 bd_seq=3")
        );
    }

    #[test]
    fn a_command_or_another_topic_has_no_line_and_a_bad_payload_says_so() {
        let ncmd = metrics::rebirth_command(1).encode();
        assert_eq!(line("spBv1.0/bench/NCMD/bench-1", &ncmd), None);
        assert_eq!(line("spBv1.0/STATE/host", b"{}"), None);
        assert_eq!(line("elsewhere", b""), None);
        assert_eq!(
            line("spBv1.0/bench/NDATA/bench-1", &[0xFF]).as_deref(),
            Some("NDATA node=bench-1 undecodable")
        );
        // A death without its bdSeq, and a birth without either.
        let empty = Payload::default().encode();
        assert_eq!(
            line("spBv1.0/bench/NDEATH/bench-1", &empty).as_deref(),
            Some("NDEATH node=bench-1 bd_seq=none")
        );
        assert_eq!(
            line("spBv1.0/bench/NBIRTH/bench-1", &empty).as_deref(),
            Some("NBIRTH node=bench-1 bd_seq=none seq=none")
        );
    }
}
