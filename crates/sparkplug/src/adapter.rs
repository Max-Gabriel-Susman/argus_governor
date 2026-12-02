//! The decoder adapter's session, as a state machine with no I/O: the
//! adapter hands it events (the connection opening, a message arriving, a
//! command the filter fired) and does what the actions it gets back say.
//! The metrics and payloads are [`crate::input`]'s.
//!
//! | Phase | Event | Actions | Next phase |
//! | --- | --- | --- | --- |
//! | any | `Connect` | `Connect` with the will: an NDEATH with the next bdSeq, which then advances | Connecting |
//! | Connecting | `Connected`, no primary host | subscribe to NCMD, publish the NBIRTH | Born |
//! | Connecting | `Connected`, a primary host | subscribe to NCMD and the host's STATE | Waiting for the host |
//! | Waiting for the host | the host's STATE, online | publish the NBIRTH | Born |
//! | Born | a command fired | publish it as NDATA, seq one up, the next sequence of the run | Born |
//! | not Born | a command fired | `Dropped`: never queued, and the sequence doesn't move | unchanged |
//! | Born | an NCMD writing `Node Control/Rebirth` true | a new NBIRTH, seq 0, the same bdSeq | Born |
//! | Born | the host's STATE, offline | publish the NDEATH, disconnect | Down |
//! | Born | `Shutdown` | publish the NDEATH, disconnect | Down |
//! | Connecting or Waiting | `Shutdown` | disconnect | Down |
//! | any | `ConnectionLost` | none: the broker publishes the will | Down |
//!
//! The Sparkplug rules are the site's, from [`crate::session`]: bdSeq one up
//! for each connection, carried by the will and the NBIRTH alike; seq 0 in
//! the NBIRTH and one up, wrapping, in each NDATA; NCMD and STATE subscribed
//! before the NBIRTH; with a primary host, the NBIRTH waits for its STATE to
//! say online, a STATE older than the newest seen is ignored, and an offline
//! one ends the birth with the NDEATH; a clean shutdown publishes the NDEATH
//! before disconnecting.
//!
//! What differs from the site: the adapter keeps nothing for later. A
//! command fired while the node isn't born is dropped and reported, since a
//! step that arrives late is worse than one that never arrives (the
//! adapter's rule from its command port). The run's sequence counts only
//! the steps published, from 1, and each NBIRTH says the last one, so a
//! host that takes the birth counts everything before it as taken.

use crate::codec::{DecodeError, Payload, Value};
use crate::input::{self, Birth, MAX_COMMAND_BYTES, Name, Step};
use crate::metrics;
use crate::session::{Message, QoS};
use crate::state::State;
use crate::topic::{Id, Kind, Topic};

/// What the adapter's node needs to know about its place in the namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub group: Id,
    pub edge_node: Id,
    /// The host whose STATE gates the NBIRTH, if there is one.
    pub primary_host: Option<Id>,
    /// The nonce this run of the adapter drew at its start.
    pub run_nonce: u64,
}

/// What happened, for the session to act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// The adapter is about to open a connection to the broker.
    Connect,
    /// The broker accepted the connection.
    Connected,
    /// The connection ended without a clean shutdown.
    ConnectionLost,
    /// A message on a topic the node subscribed to.
    Received { topic: &'a str, payload: &'a [u8] },
    /// The filter fired this command, by the host's name for it.
    Fire(&'a str),
    /// The adapter is stopping.
    Shutdown,
}

/// What the adapter should do, in order.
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
    Disconnect,
    /// The command just fired went out as this step's NDATA, the publish
    /// before this action.
    Stepped {
        sequence: u64,
    },
    /// The command just fired wasn't sent, and won't be.
    Dropped(Dropped),
    /// A message the node won't act on, for the log.
    Refused(Refused),
}

/// Why a command fired wasn't sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// The node isn't born: not connected, waiting for the host, or the
    /// host went offline.
    NotBorn,
    /// The command's name is empty or longer than [`MAX_COMMAND_BYTES`], so
    /// no host would read it.
    BadCommand,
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
    /// A metric in an NCMD other than `Node Control/Rebirth` written true:
    /// the host may write nothing else on this node.
    Metric {
        name: Option<String>,
        alias: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Down,
    Connecting { bd_seq: u8 },
    WaitingForHost { bd_seq: u8 },
    Born { bd_seq: u8, seq: u8 },
}

/// The decoder adapter's session.
#[derive(Clone, Debug)]
pub struct Session {
    config: Config,
    next_bd_seq: u8,
    phase: Phase,
    /// The newest STATE timestamp seen, on any connection.
    newest_state: Option<u64>,
    /// The last sequence published in this run.
    last_sequence: Option<u64>,
}

impl Session {
    /// A session whose first connection uses bdSeq 0. The adapter keeps
    /// nothing across restarts: a new run is a new nonce.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            next_bd_seq: 0,
            phase: Phase::Down,
            newest_state: None,
            last_sequence: None,
        }
    }

    /// Whether the NBIRTH is out on the current connection, so a command
    /// fired now would be sent.
    pub fn is_born(&self) -> bool {
        matches!(self.phase, Phase::Born { .. })
    }

    /// The last sequence this run has published, if any.
    pub fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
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

    /// Publishes the NBIRTH, seq 0, with the run nonce and the last
    /// sequence sent.
    fn birth(&mut self, now_ms: u64, bd_seq: u8, actions: &mut Vec<Action>) {
        let node = Birth {
            run_nonce: self.config.run_nonce,
            last_sequence: self.last_sequence,
        };
        actions.push(Action::Publish(Message {
            topic: self.topic(Kind::NBirth),
            payload: input::birth(now_ms, bd_seq, 0, &node).encode(),
            qos: QoS::AtMostOnce,
            retain: false,
        }));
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
            (Event::Fire(command), _)
                if command.is_empty() || command.len() > MAX_COMMAND_BYTES =>
            {
                actions.push(Action::Dropped(Dropped::BadCommand));
            }
            (Event::Fire(command), Phase::Born { bd_seq, seq }) => {
                let seq = seq.wrapping_add(1);
                let sequence = self.last_sequence.map_or(1, |last| last + 1);
                self.phase = Phase::Born { bd_seq, seq };
                self.last_sequence = Some(sequence);
                let step = Step {
                    run_nonce: self.config.run_nonce,
                    sequence,
                    command: command.to_owned(),
                };
                actions.push(Action::Publish(Message {
                    topic: self.topic(Kind::NData),
                    payload: input::data(now_ms, seq, &step).encode(),
                    qos: QoS::AtMostOnce,
                    retain: false,
                }));
                actions.push(Action::Stepped { sequence });
            }
            (Event::Fire(_), _) => actions.push(Action::Dropped(Dropped::NotBorn)),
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
        for metric in &payload.metrics {
            let rebirth = Name::Rebirth;
            let datatype_fits = metric
                .datatype
                .is_none_or(|d| d == rebirth.datatype() as u32);
            if metric.refers_to(rebirth.as_str(), rebirth.alias())
                && datatype_fits
                && !metric.is_null
                && metric.value == Some(Value::Boolean(true))
            {
                self.birth(now_ms, bd_seq, actions);
            } else {
                actions.push(Action::Refused(Refused::Metric {
                    name: metric.name.clone(),
                    alias: metric.alias,
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Metric;
    use crate::metrics::{DataType, read_bd_seq};

    const NOW: u64 = 1_764_500_000_000;
    const RUN: u64 = 0x00AB_CDEF_0123_4567;
    const NCMD: &str = "spBv1.0/bench/NCMD/argus-input";
    const STATE: &str = "spBv1.0/STATE/host-a";
    const NBIRTH: &str = "spBv1.0/bench/NBIRTH/argus-input";
    const NDATA: &str = "spBv1.0/bench/NDATA/argus-input";
    const NDEATH: &str = "spBv1.0/bench/NDEATH/argus-input";

    fn config(primary: bool) -> Config {
        Config {
            group: Id::new("bench").unwrap(),
            edge_node: Id::new("argus-input").unwrap(),
            primary_host: primary.then(|| Id::new("host-a").unwrap()),
            run_nonce: RUN,
        }
    }

    fn state(online: bool, timestamp: u64) -> Vec<u8> {
        State { online, timestamp }.encode()
    }

    fn ncmd(metrics: Vec<Metric>) -> Vec<u8> {
        Payload {
            metrics,
            ..Payload::default()
        }
        .encode()
    }

    fn rebirth() -> Vec<u8> {
        metrics::rebirth_command(NOW).encode()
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

    fn receive(session: &mut Session, topic: &str, payload: &[u8]) -> Vec<Action> {
        session.handle(NOW, Event::Received { topic, payload })
    }

    fn fire(session: &mut Session, command: &str) -> Vec<Action> {
        session.handle(NOW, Event::Fire(command))
    }

    /// A session connected and born, waiting for its host's STATE first if
    /// it has one.
    fn born(primary: bool) -> Session {
        let mut session = Session::new(config(primary));
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        if primary {
            receive(&mut session, STATE, &state(true, 10));
        }
        assert!(session.is_born());
        session
    }

    /// The step a fired command's NDATA carries, and its seq.
    fn stepped(actions: &[Action]) -> (Step, u64) {
        let sent = published(actions);
        assert_eq!(sent.len(), 1, "{actions:?}");
        assert_eq!(sent[0].0, NDATA);
        let step = input::read_step(&sent[0].1).expect("a step the host can read");
        (step, sent[0].1.seq.unwrap())
    }

    #[test]
    fn each_connection_registers_an_ndeath_will_with_the_next_bdseq() {
        let mut session = Session::new(config(false));
        for expected in 0..=257u64 {
            let actions = session.handle(NOW, Event::Connect);
            let [Action::Connect { will }] = &actions[..] else {
                panic!("{actions:?}");
            };
            assert_eq!(will.topic, NDEATH);
            assert_eq!((will.qos, will.retain), (QoS::AtLeastOnce, false));
            let payload = Payload::decode(&will.payload).unwrap();
            assert_eq!(read_bd_seq(&payload), Some((expected % 256) as u8));
            assert_eq!(payload.seq, None);
        }
    }

    #[test]
    fn without_a_primary_host_the_node_subscribes_to_ncmd_then_is_born() {
        let mut session = Session::new(config(false));
        session.handle(NOW, Event::Connect);
        let actions = session.handle(NOW, Event::Connected);
        assert_eq!(
            actions[0],
            Action::Subscribe {
                topic: NCMD.into(),
                qos: QoS::AtLeastOnce
            }
        );
        let births = published(&actions);
        assert_eq!(actions.len(), 2);
        assert_eq!(births[0].0, NBIRTH);
        let payload = &births[0].1;
        assert_eq!((payload.seq, payload.timestamp), (Some(0), Some(NOW)));
        assert_eq!(read_bd_seq(payload), Some(0));
        assert_eq!(
            input::read_birth(payload),
            Some(Birth {
                run_nonce: RUN,
                last_sequence: None
            })
        );
        assert!(session.is_born());
    }

    #[test]
    fn with_a_primary_host_the_node_waits_for_its_state_to_say_online() {
        let mut session = Session::new(config(true));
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
        assert_eq!(receive(&mut session, STATE, &state(false, 10)), []);
        assert!(!session.is_born());
        let actions = receive(&mut session, STATE, &state(true, 11));
        assert_eq!(published(&actions)[0].0, NBIRTH);
        assert!(session.is_born());
    }

    #[test]
    fn every_message_goes_with_sparkplugs_qos_and_none_retained() {
        let delivery = |actions: &[Action]| -> Vec<(String, QoS, bool)> {
            actions
                .iter()
                .filter_map(|a| match a {
                    Action::Publish(m) => Some((m.topic.clone(), m.qos, m.retain)),
                    _ => None,
                })
                .collect()
        };
        let mut session = Session::new(config(true));
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        let actions = receive(&mut session, STATE, &state(true, 1));
        assert_eq!(
            delivery(&actions),
            [(NBIRTH.into(), QoS::AtMostOnce, false)]
        );
        assert_eq!(
            delivery(&fire(&mut session, "real-up")),
            [(NDATA.into(), QoS::AtMostOnce, false)]
        );
        assert_eq!(
            delivery(&receive(&mut session, NCMD, &rebirth())),
            [(NBIRTH.into(), QoS::AtMostOnce, false)]
        );
        assert_eq!(
            delivery(&session.handle(NOW, Event::Shutdown)),
            [(NDEATH.into(), QoS::AtLeastOnce, false)]
        );
    }

    #[test]
    fn each_command_is_one_ndata_with_the_next_sequence_and_seq() {
        let mut session = born(false);
        let commands = ["real-up", "real-down", "reactive-up", "reactive-down"];
        for n in 1..=600u64 {
            let command = commands[n as usize % 4];
            let actions = fire(&mut session, command);
            let (step, seq) = stepped(&actions);
            assert_eq!(
                step,
                Step {
                    run_nonce: RUN,
                    sequence: n,
                    command: command.into()
                }
            );
            assert_eq!(seq, n % 256);
            assert_eq!(actions.last(), Some(&Action::Stepped { sequence: n }));
            assert_eq!(session.last_sequence(), Some(n));
        }
    }

    #[test]
    fn a_command_fired_while_not_born_is_dropped_and_the_sequence_stays() {
        let mut session = Session::new(config(true));
        let dropped = [Action::Dropped(Dropped::NotBorn)];
        // Before connecting, while connecting, and while waiting for the host.
        assert_eq!(fire(&mut session, "real-up"), dropped);
        session.handle(NOW, Event::Connect);
        assert_eq!(fire(&mut session, "real-up"), dropped);
        session.handle(NOW, Event::Connected);
        assert_eq!(fire(&mut session, "real-up"), dropped);
        // Born: the first one sent is sequence 1, and nothing dropped comes
        // out with it.
        let actions = receive(&mut session, STATE, &state(true, 1));
        assert_eq!(published(&actions).len(), 1, "the NBIRTH alone");
        assert_eq!(stepped(&fire(&mut session, "real-down")).0.sequence, 1);
        // After the host goes offline, and after the connection drops.
        receive(&mut session, STATE, &state(false, 2));
        assert_eq!(fire(&mut session, "real-up"), dropped);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 3));
        session.handle(NOW, Event::ConnectionLost);
        assert_eq!(fire(&mut session, "real-up"), dropped);
        assert_eq!(session.last_sequence(), Some(1));
    }

    #[test]
    fn a_command_no_host_could_read_is_dropped() {
        let mut session = born(false);
        let too_long = "x".repeat(MAX_COMMAND_BYTES + 1);
        for bad in ["", too_long.as_str()] {
            assert_eq!(
                fire(&mut session, bad),
                [Action::Dropped(Dropped::BadCommand)]
            );
        }
        let longest = "x".repeat(MAX_COMMAND_BYTES);
        assert_eq!(stepped(&fire(&mut session, &longest)).0.sequence, 1);
    }

    #[test]
    fn each_nbirth_says_the_last_sequence_sent() {
        let mut session = born(true);
        for _ in 0..3 {
            fire(&mut session, "reactive-up");
        }
        // A rebirth on the same connection: same bdSeq, seq 0, and the NDATA
        // after it seq 1 and the next sequence.
        let actions = receive(&mut session, NCMD, &rebirth());
        let births = published(&actions);
        assert_eq!(births.len(), 1);
        assert_eq!(births[0].0, NBIRTH);
        let birth = &births[0].1;
        assert_eq!((read_bd_seq(birth), birth.seq), (Some(0), Some(0)));
        assert_eq!(
            input::read_birth(birth),
            Some(Birth {
                run_nonce: RUN,
                last_sequence: Some(3)
            })
        );
        assert_eq!(
            stepped(&fire(&mut session, "real-up")),
            (
                Step {
                    run_nonce: RUN,
                    sequence: 4,
                    command: "real-up".into()
                },
                1
            )
        );
        // A new connection: the next bdSeq, and the same run's last.
        session.handle(NOW, Event::ConnectionLost);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        let actions = receive(&mut session, STATE, &state(true, 10));
        let birth = &published(&actions)[0].1;
        assert_eq!(read_bd_seq(birth), Some(1));
        assert_eq!(input::read_birth(birth).unwrap().last_sequence, Some(4));
        assert_eq!(stepped(&fire(&mut session, "real-up")).0.sequence, 5);
    }

    #[test]
    fn the_host_may_write_only_the_rebirth() {
        let mut session = born(false);
        let by_alias = |alias, value| Metric {
            alias: Some(alias),
            value: Some(value),
            ..Metric::default()
        };
        let by_name = |name: &str, value| Metric {
            name: Some(name.into()),
            value: Some(value),
            ..Metric::default()
        };
        let refused = |metric: &Metric| {
            Action::Refused(Refused::Metric {
                name: metric.name.clone(),
                alias: metric.alias,
            })
        };
        let spoiled = [
            by_name("Node Control/Rebirth", Value::Boolean(false)),
            by_name("Node Control/Rebirth", Value::Long(1)),
            Metric {
                datatype: Some(DataType::Int64 as u32),
                ..by_name("Node Control/Rebirth", Value::Boolean(true))
            },
            Metric {
                is_null: true,
                value: None,
                ..by_name("Node Control/Rebirth", Value::Boolean(true))
            },
            by_alias(2, Value::Long(5)),
            by_name("Input/command", Value::String("real-up".into())),
            by_name("Input/sequence", Value::Long(9)),
            by_name("Telemetry/Ack", Value::Long(9)),
            // A name with the rebirth's alias is the name's metric.
            Metric {
                alias: Some(1),
                ..by_name("Input/sequence", Value::Boolean(true))
            },
        ];
        for metric in &spoiled {
            assert_eq!(
                receive(&mut session, NCMD, &ncmd(vec![metric.clone()])),
                [refused(metric)],
                "{metric:?}"
            );
        }
        // The rebirth by alias works as well as by name, and an NCMD with a
        // rebirth beside a refused metric does both.
        let actions = receive(
            &mut session,
            NCMD,
            &ncmd(vec![spoiled[4].clone(), by_alias(1, Value::Boolean(true))]),
        );
        assert_eq!(actions[0], refused(&spoiled[4]));
        assert_eq!(published(&actions)[0].0, NBIRTH);
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn commands_from_the_host_before_the_nbirth_are_refused() {
        let mut session = Session::new(config(true));
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        assert_eq!(
            receive(&mut session, NCMD, &rebirth()),
            [Action::Refused(Refused::NotBorn)]
        );
        assert!(!session.is_born());
    }

    #[test]
    fn messages_before_the_connection_is_up_are_ignored() {
        let mut session = Session::new(config(true));
        assert_eq!(receive(&mut session, STATE, &state(true, 1)), []);
        session.handle(NOW, Event::Connect);
        assert_eq!(receive(&mut session, STATE, &state(true, 1)), []);
        assert_eq!(receive(&mut session, NCMD, &rebirth()), []);
        assert!(!session.is_born());
    }

    #[test]
    fn when_the_host_goes_offline_the_node_publishes_its_ndeath_and_disconnects() {
        let mut session = born(true);
        let actions = receive(&mut session, STATE, &state(false, 20));
        let sent = published(&actions);
        assert_eq!(sent[0].0, NDEATH);
        assert_eq!(read_bd_seq(&sent[0].1), Some(0));
        assert_eq!(actions[1], Action::Disconnect);
        assert_eq!(actions.len(), 2);
        assert!(!session.is_born());
    }

    #[test]
    fn an_older_state_is_ignored_and_the_same_one_again_is_not() {
        let mut session = born(true);
        assert_eq!(
            receive(&mut session, STATE, &state(false, 9)),
            [Action::Refused(Refused::StaleState {
                timestamp: 9,
                newest: 10
            })]
        );
        assert!(session.is_born());
        // After a reconnect, the broker hands back the same retained STATE.
        session.handle(NOW, Event::ConnectionLost);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        receive(&mut session, STATE, &state(true, 10));
        assert!(session.is_born());
    }

    #[test]
    fn a_clean_shutdown_publishes_the_ndeath_before_disconnecting() {
        let mut session = born(false);
        let actions = session.handle(NOW, Event::Shutdown);
        assert_eq!(published(&actions)[0].0, NDEATH);
        assert_eq!(read_bd_seq(&published(&actions)[0].1), Some(0));
        assert_eq!(actions[1], Action::Disconnect);
        assert_eq!(actions.len(), 2);
        assert_eq!(session.handle(NOW, Event::Shutdown), []);
        // Before the NBIRTH, a shutdown only disconnects.
        let mut session = Session::new(config(true));
        session.handle(NOW, Event::Connect);
        assert_eq!(session.handle(NOW, Event::Shutdown), [Action::Disconnect]);
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        assert_eq!(session.handle(NOW, Event::Shutdown), [Action::Disconnect]);
    }

    #[test]
    fn other_topics_and_bad_payloads_are_refused() {
        let mut session = Session::new(config(true));
        session.handle(NOW, Event::Connect);
        session.handle(NOW, Event::Connected);
        for topic in [
            "spBv1.0/STATE/host-b",
            "spBv1.0/bench/NCMD/site-1",
            "spBv1.0/other/NCMD/argus-input",
            NDATA,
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
        receive(&mut session, STATE, &state(true, 1));
        assert_eq!(
            receive(&mut session, NCMD, &[0x08]),
            [Action::Refused(Refused::Payload(DecodeError::Truncated))]
        );
        // Without a primary host, a STATE is just another topic.
        let mut session = born(false);
        assert_eq!(
            receive(&mut session, STATE, &state(false, 1)),
            [Action::Refused(Refused::Topic(STATE.into()))]
        );
        assert!(session.is_born());
    }
}
