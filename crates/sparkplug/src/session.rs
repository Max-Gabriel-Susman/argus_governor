//! The edge node's session rules, as a state machine with no I/O: the
//! gateway hands it events (the connection opening, a message arriving, a
//! record to send) and does what the actions it gets back say.
//!
//! | Phase | Event | Actions | Next phase |
//! | --- | --- | --- | --- |
//! | any | `Connect` | `Connect` with the will: an NDEATH with the next bdSeq, which then advances | Connecting |
//! | Connecting | `Connected`, no primary host | subscribe to NCMD, publish the NBIRTH, resend what's unacknowledged | Born |
//! | Connecting | `Connected`, a primary host | subscribe to NCMD and the host's STATE | Waiting for the host |
//! | Waiting for the host | the host's STATE, online | publish the NBIRTH, resend what's unacknowledged | Born |
//! | Born | a record to send | publish it as NDATA, seq one up | Born |
//! | Born | a health report | publish it as NDATA, seq one up | Born |
//! | Born | an NCMD | apply a whole lease, take an ack, or rebirth (a new NBIRTH, seq 0) | Born |
//! | Born | the host's STATE, offline | publish the NDEATH, disconnect | Down |
//! | Born | `Shutdown` | publish the NDEATH, disconnect | Down |
//! | Connecting or Waiting | `Shutdown` | disconnect | Down |
//! | any | `ConnectionLost` | none: the broker publishes the will | Down |
//!
//! The rules behind it, from Sparkplug 3.0:
//!
//! - bdSeq, 0 to 255, goes up by one for each new connection. The will
//!   registered with the connection and the NBIRTH published on it carry the
//!   same bdSeq, so a host can tell which birth a death ends. A rebirth on
//!   the same connection keeps it.
//! - seq, 0 to 255, is 0 in the NBIRTH and one up, wrapping, in each NDATA
//!   after it. The NDEATH has none.
//! - The node subscribes to NCMD, and to the primary host's STATE if there is
//!   one, before it publishes the NBIRTH. With a primary host, the NBIRTH
//!   waits for a STATE that says online on this connection; a STATE with an
//!   older timestamp than one already seen is ignored. While the node is
//!   born, the newest STATE seen is the online one it was born on, so this
//!   is the specification's rule that an offline STATE older than the last
//!   online one is ignored. When the host goes
//!   offline, the node publishes its NDEATH and disconnects, and its
//!   telemetry stays in the store until the host is back.
//! - After every NBIRTH, everything unacknowledged goes out again, oldest
//!   first, with its original timestamps, and everything stored before the
//!   birth is flagged `is_historical`. The gateway's outbox does the
//!   ordering and the flag; this machine says when.
//! - Commands count only while the node is born. A lease is applied only
//!   when a whole set of its metrics arrives in one NCMD.
//! - A clean shutdown publishes the NDEATH before disconnecting, since the
//!   broker publishes the will only when a connection ends uncleanly.

use crate::codec::{DecodeError, Payload};
use governor_uplink::Health;

use crate::metrics::{self, Birth, Command, Lease, Refusal, Telemetry};
use crate::state::State;
use crate::topic::{Id, Kind, Topic};

/// What the node needs to know about its place in the namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub group: Id,
    pub edge_node: Id,
    /// The host whose STATE gates the NBIRTH, if there is one.
    pub primary_host: Option<Id>,
    /// The nonce this run drew at its start, for every NBIRTH.
    pub boot_nonce: u64,
    /// The stream the store holds: every NBIRTH names it, and an
    /// acknowledgment for any other is refused.
    pub stream: u64,
}

/// MQTT's delivery levels, as far as Sparkplug uses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QoS {
    AtMostOnce,
    AtLeastOnce,
}

/// One MQTT message to publish, or to register as the will.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: QoS,
    pub retain: bool,
}

/// What happened, for the session to act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// The gateway is about to open a connection to the broker.
    Connect,
    /// The broker accepted the connection.
    Connected,
    /// The connection ended without a clean shutdown.
    ConnectionLost,
    /// A message on a topic the node subscribed to.
    Received { topic: &'a str, payload: &'a [u8] },
    /// A telemetry record to send. Only while born: see [`Session::is_born`].
    Send(&'a Telemetry),
    /// The site's health now. Only while born, like a record, but never
    /// stored: one that comes while the node isn't born is dropped.
    Report(&'a Health),
    /// The gateway is stopping.
    Shutdown,
}

/// What the gateway should do, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Open the connection with this will, and a clean session.
    Connect {
        will: Message,
    },
    Subscribe {
        topic: String,
        qos: QoS,
    },
    Publish(Message),
    /// Send every unacknowledged record again, oldest first, and treat
    /// everything stored now as history (the outbox's `reconnected`).
    ResendUnacknowledged,
    /// Hand this lease to the controller.
    Lease(Lease),
    /// Delete the records through this sequence (the outbox's `ack`).
    Ack {
        through: u64,
    },
    Disconnect,
    /// A message the node won't act on, for the log.
    Refused(Refused),
}

/// Why a received message, or part of one, was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A topic the node didn't subscribe to.
    Topic(String),
    /// An NCMD whose payload isn't protobuf.
    Payload(DecodeError),
    /// A STATE payload that isn't Sparkplug's JSON.
    State,
    /// A STATE older than one already seen.
    StaleState { timestamp: u64, newest: u64 },
    /// An NCMD before the NBIRTH, or after the host went offline.
    NotBorn,
    /// An acknowledgment for a stream other than the store's, as from a
    /// host that still has the store before this one in mind.
    AckForAnotherStream { stream: u64 },
    /// Part of an NCMD.
    Command(Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Down,
    Connecting { bd_seq: u8 },
    WaitingForHost { bd_seq: u8 },
    Born { bd_seq: u8, seq: u8 },
}

/// The edge node's session.
#[derive(Clone, Debug)]
pub struct Session {
    config: Config,
    next_bd_seq: u8,
    phase: Phase,
    /// The newest STATE timestamp seen, on any connection.
    newest_state: Option<u64>,
    /// The highest sequence the host has acknowledged, for the NBIRTH.
    acked: Option<u64>,
    /// The last lease sequence the controller accepted, for the NBIRTH.
    last_lease_sequence: Option<u32>,
}

impl Session {
    /// A session whose first connection uses `first_bd_seq`. A gateway that
    /// keeps bdSeq across restarts passes the one after its last; otherwise
    /// 0.
    pub fn new(config: Config, first_bd_seq: u8) -> Self {
        Self {
            config,
            next_bd_seq: first_bd_seq,
            phase: Phase::Down,
            newest_state: None,
            acked: None,
            last_lease_sequence: None,
        }
    }

    /// The last lease sequence the controller accepted, which the next
    /// NBIRTH carries. Only the controller knows whether it took a lease the
    /// session handed on, so the gateway says, before each event.
    pub fn set_last_lease_sequence(&mut self, sequence: Option<u32>) {
        self.last_lease_sequence = sequence;
    }

    /// Whether the NBIRTH is out on the current connection, so records may
    /// go up. While it's false they stay in the store.
    pub fn is_born(&self) -> bool {
        matches!(self.phase, Phase::Born { .. })
    }

    /// The bdSeq the next connection will use.
    pub fn next_bd_seq(&self) -> u8 {
        self.next_bd_seq
    }

    fn topic(&self, kind: Kind) -> String {
        Topic::Node {
            group: self.config.group.clone(),
            kind,
            edge_node: self.config.edge_node.clone(),
        }
        .to_string()
    }

    fn death(&self, bd_seq: u8) -> Message {
        Message {
            topic: self.topic(Kind::NDeath),
            payload: metrics::death(bd_seq).encode(),
            qos: QoS::AtLeastOnce,
            retain: false,
        }
    }

    /// Publishes the NBIRTH, seq 0, and asks for the replay.
    fn birth(&mut self, now_ms: u64, bd_seq: u8, actions: &mut Vec<Action>) {
        actions.push(Action::Publish(Message {
            topic: self.topic(Kind::NBirth),
            payload: metrics::birth(
                now_ms,
                bd_seq,
                0,
                &Birth {
                    boot_nonce: self.config.boot_nonce,
                    last_lease_sequence: self.last_lease_sequence,
                    acked: self.acked,
                    stream: self.config.stream,
                },
            )
            .encode(),
            qos: QoS::AtMostOnce,
            retain: false,
        }));
        actions.push(Action::ResendUnacknowledged);
        self.phase = Phase::Born { bd_seq, seq: 0 };
    }

    /// Acts on one event. `now_ms` is the time in milliseconds since the Unix
    /// epoch, for the timestamps of what the node publishes.
    pub fn handle(&mut self, now_ms: u64, event: Event<'_>) -> Vec<Action> {
        let mut actions = Vec::new();
        match (event, self.phase) {
            (Event::Connect, _) => {
                let bd_seq = self.next_bd_seq;
                self.next_bd_seq = bd_seq.wrapping_add(1);
                self.phase = Phase::Connecting { bd_seq };
                actions.push(Action::Connect {
                    will: self.death(bd_seq),
                });
            }
            (Event::Connected, Phase::Connecting { bd_seq }) => {
                actions.push(Action::Subscribe {
                    topic: self.topic(Kind::NCmd),
                    qos: QoS::AtLeastOnce,
                });
                match &self.config.primary_host {
                    None => self.birth(now_ms, bd_seq, &mut actions),
                    Some(host) => {
                        actions.push(Action::Subscribe {
                            topic: Topic::State { host: host.clone() }.to_string(),
                            qos: QoS::AtLeastOnce,
                        });
                        self.phase = Phase::WaitingForHost { bd_seq };
                    }
                }
            }
            (Event::Connected, _) => {}
            (Event::ConnectionLost, _) => self.phase = Phase::Down,
            (Event::Received { .. }, Phase::Down | Phase::Connecting { .. }) => {}
            (Event::Received { topic, payload }, _) => {
                self.received(now_ms, topic, payload, &mut actions);
            }
            (Event::Send(record), Phase::Born { bd_seq, seq }) => {
                let seq = seq.wrapping_add(1);
                self.phase = Phase::Born { bd_seq, seq };
                actions.push(self.ndata(metrics::data(now_ms, seq, record)));
            }
            (Event::Report(health), Phase::Born { bd_seq, seq }) => {
                let seq = seq.wrapping_add(1);
                self.phase = Phase::Born { bd_seq, seq };
                actions.push(self.ndata(metrics::health(now_ms, seq, health)));
            }
            (Event::Send(_) | Event::Report(_), _) => {}
            (Event::Shutdown, Phase::Born { bd_seq, .. }) => {
                actions.push(Action::Publish(self.death(bd_seq)));
                actions.push(Action::Disconnect);
                self.phase = Phase::Down;
            }
            (Event::Shutdown, Phase::Connecting { .. } | Phase::WaitingForHost { .. }) => {
                actions.push(Action::Disconnect);
                self.phase = Phase::Down;
            }
            (Event::Shutdown, Phase::Down) => {}
        }
        actions
    }

    fn ndata(&self, payload: Payload) -> Action {
        Action::Publish(Message {
            topic: self.topic(Kind::NData),
            payload: payload.encode(),
            qos: QoS::AtMostOnce,
            retain: false,
        })
    }

    fn received(&mut self, now_ms: u64, topic: &str, payload: &[u8], actions: &mut Vec<Action>) {
        match Topic::parse(topic) {
            Some(Topic::State { host }) if Some(&host) == self.config.primary_host.as_ref() => {
                self.state(now_ms, payload, actions);
            }
            Some(Topic::Node {
                group,
                kind: Kind::NCmd,
                edge_node,
            }) if group == self.config.group && edge_node == self.config.edge_node => {
                self.command(now_ms, payload, actions);
            }
            _ => actions.push(Action::Refused(Refused::Topic(topic.to_owned()))),
        }
    }

    fn state(&mut self, now_ms: u64, payload: &[u8], actions: &mut Vec<Action>) {
        let Some(state) = State::decode(payload) else {
            actions.push(Action::Refused(Refused::State));
            return;
        };
        if let Some(newest) = self.newest_state
            && state.timestamp < newest
        {
            actions.push(Action::Refused(Refused::StaleState {
                timestamp: state.timestamp,
                newest,
            }));
            return;
        }
        self.newest_state = Some(state.timestamp);
        match (state.online, self.phase) {
            (true, Phase::WaitingForHost { bd_seq }) => self.birth(now_ms, bd_seq, actions),
            (false, Phase::Born { bd_seq, .. }) => {
                actions.push(Action::Publish(self.death(bd_seq)));
                actions.push(Action::Disconnect);
                self.phase = Phase::Down;
            }
            _ => {}
        }
    }

    fn command(&mut self, now_ms: u64, payload: &[u8], actions: &mut Vec<Action>) {
        let payload = match Payload::decode(payload) {
            Ok(payload) => payload,
            Err(error) => {
                actions.push(Action::Refused(Refused::Payload(error)));
                return;
            }
        };
        let Phase::Born { bd_seq, .. } = self.phase else {
            actions.push(Action::Refused(Refused::NotBorn));
            return;
        };
        for command in metrics::commands(&payload) {
            match command {
                Command::Lease(lease) => actions.push(Action::Lease(lease)),
                Command::Ack { stream, through } if stream == self.config.stream => {
                    self.acked = self.acked.max(Some(through));
                    actions.push(Action::Ack { through });
                }
                Command::Ack { stream, .. } => {
                    actions.push(Action::Refused(Refused::AckForAnotherStream { stream }));
                }
                Command::Rebirth => self.birth(now_ms, bd_seq, actions),
                Command::Refused(refusal) => {
                    actions.push(Action::Refused(Refused::Command(refusal)));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Value;
    use crate::metrics::Name;
    use governor_uplink::Sample;

    const NOW: u64 = 1_764_500_000_000;
    const STREAM: u64 = 1;
    const NCMD: &str = "spBv1.0/bench/NCMD/site-1";
    const STATE: &str = "spBv1.0/STATE/host-a";
    const LEASE: Lease = Lease {
        issuer: 1,
        boot_nonce: 99,
        sequence: 5,
        setpoint_w: 3000,
        setpoint_var: 1500,
        duration_ms: 6000,
    };

    fn config(primary: bool) -> Config {
        Config {
            group: Id::new("bench").unwrap(),
            edge_node: Id::new("site-1").unwrap(),
            primary_host: primary.then(|| Id::new("host-a").unwrap()),
            boot_nonce: 99,
            stream: STREAM,
        }
    }

    fn record(sequence: u64) -> Telemetry {
        Telemetry {
            stream: STREAM,
            sequence,
            historical: false,
            lost: 0,
            sample: Sample {
                time_ms: NOW - 1000,
                output_w: 3000,
                output_var: 1500,
                soc_permille: 500,
                lease_w: Some(3000),
                lease_var: Some(1500),
            },
        }
    }

    fn state(online: bool, timestamp: u64) -> Vec<u8> {
        State { online, timestamp }.encode()
    }

    fn ncmd(metrics: Vec<crate::codec::Metric>) -> Vec<u8> {
        Payload {
            metrics,
            ..Payload::default()
        }
        .encode()
    }

    fn rebirth() -> Vec<u8> {
        ncmd(vec![crate::codec::Metric {
            name: Some("Node Control/Rebirth".into()),
            value: Some(Value::Boolean(true)),
            ..Default::default()
        }])
    }

    fn ack(through: u64) -> Vec<u8> {
        metrics::ack_command(NOW, STREAM, through).encode()
    }

    /// The published messages' topics and decoded payloads.
    fn published(actions: &[Action]) -> Vec<(String, Payload)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Publish(m) => Some((m.topic.clone(), Payload::decode(&m.payload).unwrap())),
                _ => None,
            })
            .collect()
    }

    fn bd_seq_of(payload: &Payload) -> Option<u64> {
        payload
            .metrics
            .iter()
            .find(|m| m.name.as_deref() == Some("bdSeq"))
            .and_then(|m| match m.value {
                Some(Value::Long(v)) => Some(v),
                _ => None,
            })
    }

    /// A session connected and, without a primary host, born.
    fn born() -> Session {
        let mut session = Session::new(config(false), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        assert!(session.is_born());
        session
    }

    fn receive(session: &mut Session, topic: &str, payload: &[u8]) -> Vec<Action> {
        session.handle(NOW, Event::Received { topic, payload })
    }

    #[test]
    fn each_connection_registers_an_ndeath_will_with_the_next_bdseq() {
        let mut session = Session::new(config(false), 254);
        for expected in [254, 255, 0, 1] {
            let actions = session.handle(NOW, Event::Connect);
            let [Action::Connect { will }] = &actions[..] else {
                panic!("{actions:?}");
            };
            assert_eq!(will.topic, "spBv1.0/bench/NDEATH/site-1");
            assert_eq!((will.qos, will.retain), (QoS::AtLeastOnce, false));
            let payload = Payload::decode(&will.payload).unwrap();
            assert_eq!(bd_seq_of(&payload), Some(expected));
            assert_eq!(payload.seq, None);
        }
        assert_eq!(session.next_bd_seq(), 2);
    }

    #[test]
    fn the_nbirth_carries_the_wills_bdseq_and_seq_0() {
        let mut session = Session::new(config(false), 7);
        session.handle(NOW, Event::Connect);
        let actions = session.handle(NOW, Event::Connected);
        let births = published(&actions);
        assert_eq!(births.len(), 1);
        let (topic, birth) = &births[0];
        assert_eq!(topic, "spBv1.0/bench/NBIRTH/site-1");
        assert_eq!(bd_seq_of(birth), Some(7));
        assert_eq!((birth.seq, birth.timestamp), (Some(0), Some(NOW)));
    }

    #[test]
    fn without_a_primary_host_the_node_subscribes_to_ncmd_then_is_born() {
        let mut session = Session::new(config(false), 0);
        session.handle(NOW, Event::Connect);
        let actions = session.handle(NOW, Event::Connected);
        assert_eq!(
            actions[0],
            Action::Subscribe {
                topic: NCMD.into(),
                qos: QoS::AtLeastOnce
            }
        );
        assert!(matches!(actions[1], Action::Publish(_)));
        assert_eq!(actions[2], Action::ResendUnacknowledged);
        assert_eq!(actions.len(), 3);
    }

    #[test]
    fn with_a_primary_host_the_node_subscribes_to_its_state_and_waits() {
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        let actions = session.handle(NOW, Event::Connected);
        assert_eq!(
            actions,
            [
                Action::Subscribe {
                    topic: NCMD.into(),
                    qos: QoS::AtLeastOnce
                },
                Action::Subscribe {
                    topic: STATE.into(),
                    qos: QoS::AtLeastOnce
                },
            ]
        );
        assert!(!session.is_born());
        assert_eq!(session.handle(NOW, Event::Send(&record(1))), []);
        assert_eq!(receive(&mut session, STATE, &state(false, 10)), []);
        assert!(!session.is_born());
        let actions = receive(&mut session, STATE, &state(true, 11));
        assert_eq!(published(&actions)[0].0, "spBv1.0/bench/NBIRTH/site-1");
        assert_eq!(actions[1], Action::ResendUnacknowledged);
        assert!(session.is_born());
    }

    /// The QoS and retain flag of every message published, by topic.
    fn delivery(actions: &[Action]) -> Vec<(String, QoS, bool)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Publish(m) => Some((m.topic.clone(), m.qos, m.retain)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_nbirth_and_ndata_goes_at_qos_0_and_not_retained() {
        // Sparkplug 3.0: tck-id-payloads-nbirth-qos, -nbirth-retain,
        // -ndata-qos and -ndata-retain.
        let birth = || {
            vec![(
                String::from("spBv1.0/bench/NBIRTH/site-1"),
                QoS::AtMostOnce,
                false,
            )]
        };
        let data = || {
            vec![(
                String::from("spBv1.0/bench/NDATA/site-1"),
                QoS::AtMostOnce,
                false,
            )]
        };
        // Without a primary host, born on the CONNACK.
        let mut session = Session::new(config(false), 0);
        session.handle(NOW, Event::Connect);
        assert_eq!(delivery(&session.handle(NOW, Event::Connected)), birth());
        // With one, born on its STATE.
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        let actions = receive(&mut session, STATE, &state(true, 1));
        assert_eq!(delivery(&actions), birth());
        // Born again on a rebirth.
        let actions = receive(&mut session, NCMD, &rebirth());
        assert_eq!(delivery(&actions), birth());
        // And each record, a replay among them.
        let mut replayed = record(2);
        replayed.historical = true;
        for record in [record(1), replayed] {
            let actions = session.handle(NOW, Event::Send(&record));
            assert_eq!(delivery(&actions), data());
        }
    }

    #[test]
    fn every_ndeath_the_node_publishes_goes_at_qos_1_and_not_retained() {
        // The same delivery as the will it stands in for.
        let death = || {
            vec![(
                String::from("spBv1.0/bench/NDEATH/site-1"),
                QoS::AtLeastOnce,
                false,
            )]
        };
        let mut session = born();
        assert_eq!(delivery(&session.handle(NOW, Event::Shutdown)), death());
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 1));
        let actions = receive(&mut session, STATE, &state(false, 2));
        assert_eq!(delivery(&actions), death());
    }

    #[test]
    fn each_ndata_is_one_seq_up_wrapping_after_255() {
        let mut session = born();
        for n in 1..=600u64 {
            let actions = session.handle(NOW, Event::Send(&record(n)));
            let sent = published(&actions);
            assert_eq!(sent[0].0, "spBv1.0/bench/NDATA/site-1");
            assert_eq!(sent[0].1.seq, Some(n % 256));
        }
    }

    #[test]
    fn a_record_goes_up_with_its_own_timestamps() {
        let mut session = born();
        let mut replayed = record(3);
        replayed.historical = true;
        let actions = session.handle(NOW, Event::Send(&replayed));
        let payload = &published(&actions)[0].1;
        assert_eq!(payload.timestamp, Some(NOW));
        assert_eq!(metrics::read_data(payload), Some(replayed));
        assert!(
            payload
                .metrics
                .iter()
                .all(|m| m.timestamp == Some(NOW - 1000))
        );
    }

    fn health() -> Health {
        Health {
            time_ms: NOW - 10,
            lease: governor_uplink::LeaseState::Valid,
            since_renewal_ms: Some(1500),
            backlog: 3,
            oldest_unacked_ms: Some(2000),
            replay_per_s: 0,
            thinning: 1,
            plc: None,
        }
    }

    #[test]
    fn health_goes_up_as_ndata_in_the_same_seq_as_records() {
        let mut session = born();
        let mut seqs = Vec::new();
        for n in 1..=300u64 {
            let actions = if n % 3 == 0 {
                session.handle(NOW, Event::Report(&health()))
            } else {
                session.handle(NOW, Event::Send(&record(n)))
            };
            let sent = published(&actions);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "spBv1.0/bench/NDATA/site-1");
            if n % 3 == 0 {
                assert_eq!(metrics::read_health(&sent[0].1), Some(health()));
            }
            seqs.push(sent[0].1.seq.unwrap());
        }
        let expected: Vec<u64> = (1..=300).map(|n| n % 256).collect();
        assert_eq!(seqs, expected);
    }

    #[test]
    fn health_is_dropped_while_the_node_isnt_born() {
        let mut session = Session::new(config(true), 0);
        assert_eq!(session.handle(NOW, Event::Report(&health())), []);
        session.handle(NOW, Event::Connect);
        assert_eq!(session.handle(NOW, Event::Report(&health())), []);
        session.handle(NOW, Event::Connected);
        // Waiting for the host's STATE.
        assert_eq!(session.handle(NOW, Event::Report(&health())), []);
        receive(&mut session, STATE, &state(true, 1));
        let sent = published(&session.handle(NOW, Event::Report(&health())));
        assert_eq!(sent[0].1.seq, Some(1));
        receive(&mut session, STATE, &state(false, 2));
        assert_eq!(session.handle(NOW, Event::Report(&health())), []);
    }

    #[test]
    fn records_wait_in_the_store_until_the_node_is_born() {
        let mut session = Session::new(config(false), 0);
        assert_eq!(session.handle(NOW, Event::Send(&record(1))), []);
        session.handle(NOW, Event::Connect);
        assert_eq!(session.handle(NOW, Event::Send(&record(1))), []);
        session.handle(NOW, Event::Connected);
        assert_eq!(
            published(&session.handle(NOW, Event::Send(&record(1)))).len(),
            1
        );
        session.handle(NOW, Event::ConnectionLost);
        assert!(!session.is_born());
        assert_eq!(session.handle(NOW, Event::Send(&record(2))), []);
    }

    #[test]
    fn a_rebirth_command_publishes_a_new_nbirth_with_the_same_bdseq_and_seq_0() {
        let mut session = born();
        for n in 1..=5 {
            session.handle(NOW, Event::Send(&record(n)));
        }
        let actions = receive(&mut session, NCMD, &rebirth());
        let sent = published(&actions);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "spBv1.0/bench/NBIRTH/site-1");
        assert_eq!((bd_seq_of(&sent[0].1), sent[0].1.seq), (Some(0), Some(0)));
        assert_eq!(actions[1], Action::ResendUnacknowledged);
        let next = session.handle(NOW, Event::Send(&record(6)));
        assert_eq!(published(&next)[0].1.seq, Some(1));
    }

    #[test]
    fn a_whole_lease_in_an_ncmd_reaches_the_controller() {
        let mut session = born();
        let actions = receive(
            &mut session,
            NCMD,
            &metrics::lease_command(NOW, &LEASE).encode(),
        );
        assert_eq!(actions, [Action::Lease(LEASE)]);
    }

    #[test]
    fn part_of_a_lease_reaches_nothing() {
        let mut session = born();
        let mut payload = metrics::lease_command(NOW, &LEASE);
        payload.metrics.pop();
        let actions = receive(&mut session, NCMD, &payload.encode());
        assert_eq!(
            actions,
            [Action::Refused(Refused::Command(
                Refusal::IncompleteLease {
                    missing: vec![Name::LeaseDurationMs]
                }
            ))]
        );
    }

    #[test]
    fn an_ack_deletes_through_its_sequence_and_the_next_nbirth_says_so() {
        let mut session = born();
        assert_eq!(
            receive(&mut session, NCMD, &ack(40)),
            [Action::Ack { through: 40 }]
        );
        // A lower one still goes to the outbox, which ignores it; the birth
        // keeps the highest.
        assert_eq!(
            receive(&mut session, NCMD, &ack(30)),
            [Action::Ack { through: 30 }]
        );
        let actions = receive(&mut session, NCMD, &rebirth());
        let birth = &published(&actions)[0].1;
        let ack_metric = birth
            .metrics
            .iter()
            .find(|m| m.name.as_deref() == Some("Telemetry/Ack"))
            .unwrap();
        assert_eq!(ack_metric.value, Some(Value::Long(40)));
    }

    #[test]
    fn an_ack_for_another_stream_is_refused_and_the_next_nbirth_names_the_stores() {
        let mut session = born();
        let other = metrics::ack_command(NOW, STREAM + 1, 40).encode();
        assert_eq!(
            receive(&mut session, NCMD, &other),
            [Action::Refused(Refused::AckForAnotherStream {
                stream: STREAM + 1
            })]
        );
        let actions = receive(&mut session, NCMD, &rebirth());
        let birth = metrics::read_birth(&published(&actions)[0].1).unwrap();
        assert_eq!((birth.stream, birth.acked), (STREAM, None), "nothing taken");
    }

    #[test]
    fn each_nbirth_carries_the_boot_nonce_and_the_last_lease_accepted() {
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        // The first birth: no lease yet.
        let actions = receive(&mut session, STATE, &state(true, 1));
        let birth = metrics::read_birth(&published(&actions)[0].1).unwrap();
        assert_eq!((birth.boot_nonce, birth.last_lease_sequence), (99, None));
        // A rebirth after the controller took lease 5.
        session.set_last_lease_sequence(Some(5));
        let actions = receive(&mut session, NCMD, &rebirth());
        let birth = metrics::read_birth(&published(&actions)[0].1).unwrap();
        assert_eq!((birth.boot_nonce, birth.last_lease_sequence), (99, Some(5)));
        // And on the next connection, after lease 6.
        session.set_last_lease_sequence(Some(6));
        session.handle(NOW, Event::ConnectionLost);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        let actions = receive(&mut session, STATE, &state(true, 1));
        let birth = metrics::read_birth(&published(&actions)[0].1).unwrap();
        assert_eq!((birth.boot_nonce, birth.last_lease_sequence), (99, Some(6)));
    }

    #[test]
    fn commands_before_the_nbirth_are_refused() {
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        for payload in [
            metrics::lease_command(NOW, &LEASE).encode(),
            ack(1),
            rebirth(),
        ] {
            assert_eq!(
                receive(&mut session, NCMD, &payload),
                [Action::Refused(Refused::NotBorn)]
            );
        }
    }

    #[test]
    fn messages_before_the_connection_is_up_are_ignored() {
        let mut session = Session::new(config(true), 0);
        assert_eq!(receive(&mut session, STATE, &state(true, 1)), []);
        session.handle(NOW, Event::Connect);
        assert_eq!(receive(&mut session, STATE, &state(true, 1)), []);
        assert_eq!(receive(&mut session, NCMD, &rebirth()), []);
        assert!(!session.is_born());
    }

    #[test]
    fn when_the_host_goes_offline_the_node_publishes_its_ndeath_and_disconnects() {
        let mut session = Session::new(config(true), 3);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 10));
        let actions = receive(&mut session, STATE, &state(false, 20));
        let sent = published(&actions);
        assert_eq!(sent[0].0, "spBv1.0/bench/NDEATH/site-1");
        assert_eq!(bd_seq_of(&sent[0].1), Some(3));
        assert_eq!(actions[1], Action::Disconnect);
        assert!(!session.is_born());
        // The next connection waits for the host again, under the next bdSeq.
        let actions = session.handle(NOW, Event::Connect);
        let [Action::Connect { will }] = &actions[..] else {
            panic!()
        };
        assert_eq!(bd_seq_of(&Payload::decode(&will.payload).unwrap()), Some(4));
        session.handle(NOW, Event::Connected);
        assert_eq!(receive(&mut session, STATE, &state(false, 20)), []);
        assert!(!session.is_born());
        receive(&mut session, STATE, &state(true, 30));
        assert!(session.is_born());
    }

    #[test]
    fn an_older_state_is_ignored_and_the_same_one_again_is_not() {
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 100));
        assert!(session.is_born());
        let actions = receive(&mut session, STATE, &state(false, 99));
        assert_eq!(
            actions,
            [Action::Refused(Refused::StaleState {
                timestamp: 99,
                newest: 100
            })]
        );
        assert!(session.is_born());
        // After a reconnect, the broker hands back the same retained STATE.
        session.handle(NOW, Event::ConnectionLost);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 100));
        assert!(session.is_born());
    }

    #[test]
    fn only_an_offline_state_older_than_the_online_one_is_ignored() {
        // Sparkplug 3.0 (tck-id-operational-behavior-edge-node-termination-
        // host-offline-timestamp): an offline STATE older than the online
        // one the node was born on is ignored. One just as new is not.
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 100));
        receive(&mut session, STATE, &state(false, 1));
        assert!(session.is_born());
        let actions = receive(&mut session, STATE, &state(false, 100));
        assert_eq!(published(&actions)[0].0, "spBv1.0/bench/NDEATH/site-1");
        assert_eq!(actions[1], Action::Disconnect);
        assert!(!session.is_born());
    }

    #[test]
    fn a_clean_shutdown_publishes_the_ndeath_before_disconnecting() {
        let mut session = born();
        let actions = session.handle(NOW, Event::Shutdown);
        assert_eq!(published(&actions)[0].0, "spBv1.0/bench/NDEATH/site-1");
        assert_eq!(bd_seq_of(&published(&actions)[0].1), Some(0));
        assert_eq!(actions[1], Action::Disconnect);
        assert_eq!(actions.len(), 2);
        assert_eq!(session.handle(NOW, Event::Shutdown), []);
    }

    #[test]
    fn a_shutdown_before_the_nbirth_only_disconnects() {
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        assert_eq!(session.handle(NOW, Event::Shutdown), [Action::Disconnect]);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        assert_eq!(session.handle(NOW, Event::Shutdown), [Action::Disconnect]);
    }

    #[test]
    fn other_topics_and_bad_payloads_are_refused() {
        let mut session = Session::new(config(true), 0);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        for topic in [
            "spBv1.0/STATE/host-b",
            "spBv1.0/bench/NCMD/site-2",
            "spBv1.0/other/NCMD/site-1",
            "spBv1.0/bench/NDATA/site-1",
            "elsewhere",
        ] {
            assert_eq!(
                receive(&mut session, topic, &state(true, 1)),
                [Action::Refused(Refused::Topic(topic.into()))]
            );
        }
        assert!(!session.is_born());
        assert_eq!(
            receive(&mut session, STATE, b"online"),
            [Action::Refused(Refused::State)]
        );
        assert_eq!(
            receive(&mut session, NCMD, &[0x08]),
            [Action::Refused(Refused::Payload(DecodeError::Truncated))]
        );
    }

    #[test]
    fn a_state_topic_without_a_primary_host_is_refused() {
        let mut session = born();
        assert_eq!(
            receive(&mut session, STATE, &state(false, 1)),
            [Action::Refused(Refused::Topic(STATE.into()))]
        );
        assert!(session.is_born());
    }

    #[test]
    fn connected_without_a_connect_does_nothing() {
        let mut session = Session::new(config(false), 0);
        assert_eq!(session.handle(NOW, Event::Connected), []);
        let mut session = born();
        assert_eq!(session.handle(NOW, Event::Connected), []);
        assert!(session.is_born());
    }
}
