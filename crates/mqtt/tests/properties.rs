//! Property tests for the MQTT client. proptest generates random packets,
//! random bytes and random sequences of what a session meets, and checks:
//!
//! 1. The codec: any packet reads back as itself, from its bytes whole or
//!    one prefix at a time, with whatever follows left alone; and no input
//!    whatever makes the decoder panic.
//! 2. The client, fed bytes that aren't packets: it never panics, and it
//!    ends the session rather than read on.
//! 3. The session, against a test broker and beside a plain model of what
//!    it should be holding: packet identifiers are never 0 and never one
//!    still waiting; every QoS 1 publish ends exactly once, acknowledged or
//!    reported undelivered, and all of them before the session's `Closed`;
//!    every incoming QoS 1 message gets exactly one PUBACK, with its
//!    identifier; while connected, the client never goes a keepalive
//!    without sending something, nor without hearing from the broker
//!    unless a PINGREQ is out; a PINGREQ left unanswered ends the
//!    session exactly `pingresp_timeout` later, and an answered one never
//!    does; and a CONNACK that doesn't come ends it `connack_timeout` after
//!    the CONNECT.
//!
//! When a property fails, proptest shrinks the case, prints it, and saves its
//! seed in `properties.proptest-regressions` next to this file. Commit that
//! file: proptest runs the saved cases first, every time.

use std::collections::BTreeMap;
use std::time::Duration;

use governor_core::time::Instant;
use governor_mqtt::client::{Client, Closed, Config, Error, Event};
use governor_mqtt::packet::{Connect, ConnectReturnCode, Packet, Publish, QoS, Will};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const CASES: u32 = 1_000;
const MAX_STEPS: usize = 120;
const LIMIT: usize = 1 << 16;
const KEEP_ALIVE_MS: u64 = 5_000;
const PINGRESP_TIMEOUT_MS: u64 = 2_000;
const CONNACK_TIMEOUT_MS: u64 = 3_000;
const MAX_IN_FLIGHT: usize = 8;

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: CASES,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

// ---- The codec ----

fn qos() -> impl Strategy<Value = QoS> {
    prop_oneof![Just(QoS::AtMostOnce), Just(QoS::AtLeastOnce)]
}

fn topic() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9/_. $\u{e9}\u{2603}]{1,24}"
}

fn filter() -> impl Strategy<Value = String> {
    (
        proptest::collection::vec(prop_oneof![Just("+".to_owned()), "[a-z0-9_]{0,6}"], 1..5),
        any::<bool>(),
    )
        .prop_map(|(mut levels, multi)| {
            if multi {
                levels.push("#".to_owned());
            }
            let filter = levels.join("/");
            if filter.is_empty() {
                "#".to_owned()
            } else {
                filter
            }
        })
}

fn bytes(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..max)
}

fn packet_id() -> impl Strategy<Value = u16> {
    1..=u16::MAX
}

fn publish() -> impl Strategy<Value = Publish> {
    (
        topic(),
        qos(),
        packet_id(),
        any::<bool>(),
        any::<bool>(),
        bytes(64),
    )
        .prop_map(|(topic, qos, id, retain, dup, payload)| {
            let at_least_once = qos == QoS::AtLeastOnce;
            Publish {
                topic,
                qos,
                packet_id: at_least_once.then_some(id),
                retain,
                dup: dup && at_least_once,
                payload,
            }
        })
}

fn connect() -> impl Strategy<Value = Connect> {
    (
        "[a-zA-Z0-9-]{0,23}",
        any::<bool>(),
        any::<u16>(),
        proptest::option::of((topic(), bytes(32), qos(), any::<bool>())),
        proptest::option::of(("[a-z]{0,8}", proptest::option::of(bytes(16)))),
    )
        .prop_map(
            |(client_id, clean_session, keep_alive_s, will, credentials)| {
                let (username, password) = match credentials {
                    Some((user, password)) => (Some(user), password),
                    None => (None, None),
                };
                Connect {
                    client_id,
                    clean_session,
                    keep_alive_s,
                    will: will.map(|(topic, message, qos, retain)| Will {
                        topic,
                        message,
                        qos,
                        retain,
                    }),
                    username,
                    password,
                }
            },
        )
}

fn return_code() -> impl Strategy<Value = ConnectReturnCode> {
    prop_oneof![
        Just(ConnectReturnCode::Accepted),
        Just(ConnectReturnCode::UnacceptableProtocolVersion),
        Just(ConnectReturnCode::IdentifierRejected),
        Just(ConnectReturnCode::ServerUnavailable),
        Just(ConnectReturnCode::BadUsernameOrPassword),
        Just(ConnectReturnCode::NotAuthorized),
    ]
}

fn packet() -> impl Strategy<Value = Packet> {
    prop_oneof![
        connect().prop_map(Packet::Connect),
        (any::<bool>(), return_code()).prop_map(|(session_present, code)| Packet::ConnAck {
            session_present,
            code
        }),
        publish().prop_map(Packet::Publish),
        packet_id().prop_map(|packet_id| Packet::PubAck { packet_id }),
        (
            packet_id(),
            proptest::collection::vec((filter(), qos()), 1..5)
        )
            .prop_map(|(packet_id, filters)| Packet::Subscribe { packet_id, filters }),
        (
            packet_id(),
            proptest::collection::vec(proptest::option::of(qos()), 1..5)
        )
            .prop_map(|(packet_id, results)| Packet::SubAck { packet_id, results }),
        (packet_id(), proptest::collection::vec(filter(), 1..5))
            .prop_map(|(packet_id, filters)| Packet::Unsubscribe { packet_id, filters }),
        packet_id().prop_map(|packet_id| Packet::UnsubAck { packet_id }),
        Just(Packet::PingReq),
        Just(Packet::PingResp),
        Just(Packet::Disconnect),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn any_packet_reads_back_as_itself(packet in packet(), after in packet()) {
        let bytes = packet.to_bytes().unwrap();
        for end in 0..bytes.len() {
            prop_assert_eq!(Packet::decode(&bytes[..end], LIMIT), Ok(None));
        }
        let mut two = bytes.clone();
        after.encode(&mut two).unwrap();
        prop_assert_eq!(
            Packet::decode(&two, LIMIT),
            Ok(Some((packet, bytes.len())))
        );
        prop_assert_eq!(
            Packet::decode(&two[bytes.len()..], LIMIT),
            Ok(Some((after, two.len() - bytes.len())))
        );
    }

    #[test]
    fn no_input_makes_the_decoder_panic(bytes in bytes(300), limit in 0usize..400) {
        let _ = Packet::decode(&bytes, limit);
    }

    #[test]
    fn a_damaged_packet_is_an_error_a_packet_or_incomplete_never_a_panic(
        packet in packet(),
        flips in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..4),
        cut in any::<prop::sample::Index>(),
    ) {
        let mut bytes = packet.to_bytes().unwrap();
        for (at, xor) in flips {
            let i = at.index(bytes.len());
            bytes[i] ^= xor;
        }
        let end = cut.index(bytes.len() + 1);
        let _ = Packet::decode(&bytes[..end], LIMIT);
    }

    #[test]
    fn no_input_makes_the_client_panic_and_bad_input_ends_the_session(
        accept_first in any::<bool>(),
        chunks in proptest::collection::vec(bytes(40), 0..10),
    ) {
        let mut client = Client::new(session_config());
        client.connect(at(0)).unwrap();
        if accept_first {
            let accepted = Packet::ConnAck {
                session_present: false,
                code: ConnectReturnCode::Accepted,
            };
            client.received(&accepted.to_bytes().unwrap(), at(0));
        }
        for chunk in &chunks {
            client.received(chunk, at(1));
            client.tick(at(1));
        }
        // Whatever came in, the session either read it all as packets, is
        // waiting for the rest of one, or has ended.
        let mut closed = false;
        while let Some(event) = client.next_event() {
            prop_assert!(!closed, "nothing after Closed");
            closed = matches!(event, Event::Closed(_));
        }
        prop_assert_eq!(closed, client.is_down());
    }
}

// ---- The session ----

fn at(ms: u64) -> Instant {
    Instant::from_millis(ms)
}

fn session_config() -> Config {
    let mut config = Config::new("site-1");
    config.keep_alive_s = (KEEP_ALIVE_MS / 1_000) as u16;
    config.pingresp_timeout = Duration::from_millis(PINGRESP_TIMEOUT_MS);
    config.connack_timeout = Duration::from_millis(CONNACK_TIMEOUT_MS);
    config.max_incoming = LIMIT;
    config.max_in_flight = MAX_IN_FLIGHT;
    config.will = Some(Will {
        topic: "spBv1.0/g/NDEATH/site-1".into(),
        message: vec![0],
        qos: QoS::AtLeastOnce,
        retain: false,
    });
    config
}

/// How the test broker answers a CONNECT.
#[derive(Clone, Copy, Debug)]
enum Answer {
    Accept,
    Refuse,
    Silent,
}

#[derive(Clone, Debug)]
enum Step {
    Connect(Answer),
    Publish {
        qos: QoS,
        retain: bool,
    },
    Subscribe {
        filters: usize,
    },
    Unsubscribe,
    /// The broker acknowledges one of the packets waiting, picked by index.
    Acknowledge(prop::sample::Index),
    /// The broker sends a message, with this identifier at QoS 1, and
    /// marked as a resend or not.
    Message {
        qos: QoS,
        packet_id: u16,
        dup: bool,
    },
    /// Time passes, with the timers run at each deadline on the way, the
    /// way the I/O task runs them.
    Wait {
        ms: u64,
    },
    /// From now on the broker answers PINGREQs, or doesn't.
    AnswerPings(bool),
    Lose,
    Disconnect,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        2 => prop_oneof![
            6 => Just(Answer::Accept),
            1 => Just(Answer::Refuse),
            1 => Just(Answer::Silent),
        ]
        .prop_map(Step::Connect),
        6 => (qos(), any::<bool>()).prop_map(|(qos, retain)| Step::Publish { qos, retain }),
        1 => (1usize..4).prop_map(|filters| Step::Subscribe { filters }),
        1 => Just(Step::Unsubscribe),
        5 => any::<prop::sample::Index>().prop_map(Step::Acknowledge),
        2 => (qos(), 1u16..20, any::<bool>()).prop_map(|(qos, packet_id, dup)| Step::Message {
            qos,
            packet_id,
            dup: dup && qos == QoS::AtLeastOnce,
        }),
        4 => (0u64..12_000).prop_map(|ms| Step::Wait { ms }),
        1 => any::<bool>().prop_map(Step::AnswerPings),
        1 => Just(Step::Lose),
        1 => Just(Step::Disconnect),
    ]
}

#[derive(Clone, Debug)]
enum Waiting {
    Publish(Publish),
    Subscribe { filters: usize },
    Unsubscribe,
}

/// What the session should be holding, worked out from what was asked of
/// it and what the broker said, never from the client's own state.
#[derive(Debug, Default)]
struct Model {
    /// The CONNECT is out and no CONNACK has come: when it went.
    connecting: Option<u64>,
    connected: bool,
    /// Everything the client sent that waits for the broker's answer.
    waiting: BTreeMap<u16, Waiting>,
    /// When the client last sent anything, while connected.
    last_sent: u64,
    /// When the broker last sent the client anything, while connected.
    last_heard: u64,
    /// The PINGREQ the broker hasn't answered: when it came.
    ping: Option<u64>,
    answers_pings: bool,
    /// How the next `Closed` should say the session ended.
    expect_close: Option<Closed>,
}

struct Run {
    client: Client,
    model: Model,
    now: u64,
}

impl Run {
    /// Reads what the client sent, checks it, and has the broker answer
    /// PINGREQs if it does.
    fn sent(&mut self) -> Result<Vec<Packet>, TestCaseError> {
        let bytes = self.client.take_outgoing();
        let mut rest = &bytes[..];
        let mut packets = Vec::new();
        while !rest.is_empty() {
            let (packet, used) = Packet::decode(rest, LIMIT)
                .map_err(|e| TestCaseError::fail(format!("the client sent a bad packet: {e}")))?
                .ok_or_else(|| TestCaseError::fail("the client sent part of a packet"))?;
            rest = &rest[used..];
            packets.push(packet);
        }
        if !packets.is_empty() && self.model.connected {
            self.model.last_sent = self.now;
        }
        for packet in &packets {
            if let Packet::PingReq = packet {
                prop_assert!(self.model.connected, "a PINGREQ while not connected");
                prop_assert!(
                    self.model.ping.is_none(),
                    "a second PINGREQ before the PINGRESP"
                );
                if self.model.answers_pings {
                    self.feed(&Packet::PingResp);
                } else {
                    self.model.ping = Some(self.now);
                }
            }
        }
        Ok(packets)
    }

    fn feed(&mut self, packet: &Packet) {
        if self.model.connected {
            self.model.last_heard = self.now;
        }
        self.client
            .received(&packet.to_bytes().unwrap(), at(self.now));
    }

    /// Takes the client's events, checking each against the model.
    fn events(&mut self) -> Result<(), TestCaseError> {
        while let Some(event) = self.client.next_event() {
            match event {
                Event::Connected => {
                    prop_assert!(self.model.connecting.take().is_some());
                    self.model.connected = true;
                    self.model.last_sent = self.now;
                    self.model.last_heard = self.now;
                }
                Event::Published { packet_id } => {
                    prop_assert!(
                        false,
                        "Published {packet_id} with no PUBACK fed in this step"
                    );
                }
                Event::Subscribed { .. } | Event::Unsubscribed { .. } | Event::Message(_) => {
                    prop_assert!(false, "an answer the step should have taken: {event:?}");
                }
                Event::Undelivered(publish) => {
                    let id = publish.packet_id.unwrap_or(0);
                    match self.model.waiting.remove(&id) {
                        Some(Waiting::Publish(held)) => prop_assert_eq!(held, publish),
                        other => prop_assert!(false, "Undelivered {id}, but waiting: {other:?}"),
                    }
                }
                Event::Closed(reason) => {
                    prop_assert!(
                        !self
                            .model
                            .waiting
                            .values()
                            .any(|w| matches!(w, Waiting::Publish(_))),
                        "Closed with publishes not yet reported: {:?}",
                        self.model.waiting
                    );
                    let expected = self.model.expect_close.take();
                    prop_assert_eq!(Some(reason), expected);
                    self.model.waiting.clear();
                    self.model.connecting = None;
                    self.model.connected = false;
                    self.model.ping = None;
                }
            }
        }
        prop_assert_eq!(&self.model.expect_close, &None, "a close that didn't come");
        prop_assert_eq!(self.client.is_connected(), self.model.connected);
        prop_assert_eq!(
            self.client.is_down(),
            !self.model.connected && self.model.connecting.is_none()
        );
        Ok(())
    }

    /// Moves the clock to `ms`, running the timers at each deadline on the
    /// way, and checks the timers did what the model says they should.
    fn wait_until(&mut self, ms: u64) -> Result<(), TestCaseError> {
        let mut last = None;
        loop {
            let next = self
                .client
                .next_deadline()
                .map(|d| d.since_start().as_millis() as u64)
                .filter(|&d| d <= ms);
            let Some(deadline) = next else { break };
            prop_assert!(deadline >= self.now, "a deadline in the past");
            prop_assert_ne!(
                Some(deadline),
                last,
                "a tick at its deadline left it where it was"
            );
            last = Some(deadline);
            self.now = deadline;
            self.expect_timer_close();
            self.client.tick(at(self.now));
            self.sent()?;
            self.events()?;
            self.check_timers()?;
        }
        self.now = ms;
        self.expect_timer_close();
        self.client.tick(at(self.now));
        self.sent()?;
        self.events()?;
        self.check_timers()
    }

    /// The close a timer due now should cause, worked out from the model.
    fn expect_timer_close(&mut self) {
        if let Some(sent) = self.model.connecting
            && self.now >= sent + CONNACK_TIMEOUT_MS
        {
            self.model.expect_close = Some(Closed::ConnAckTimeout);
        }
        if let Some(sent) = self.model.ping
            && self.now >= sent + PINGRESP_TIMEOUT_MS
        {
            self.model.expect_close = Some(Closed::PingTimeout);
        }
    }

    fn check_timers(&self) -> Result<(), TestCaseError> {
        if self.model.connected {
            prop_assert!(
                self.now - self.model.last_sent <= KEEP_ALIVE_MS,
                "quiet from {} to {}, past the keepalive",
                self.model.last_sent,
                self.now
            );
            prop_assert!(
                self.model.ping.is_some() || self.now - self.model.last_heard <= KEEP_ALIVE_MS,
                "heard nothing from {} to {} and sent no PINGREQ",
                self.model.last_heard,
                self.now
            );
            prop_assert!(self.model.expect_close.is_none());
        }
        Ok(())
    }

    fn step(&mut self, step: &Step) -> Result<(), TestCaseError> {
        match *step {
            Step::Connect(answer) => {
                let result = self.client.connect(at(self.now));
                if let Err(e) = result {
                    prop_assert_eq!(e, Error::AlreadyConnected);
                    prop_assert!(self.model.connected || self.model.connecting.is_some());
                    return Ok(());
                }
                let sent = self.sent()?;
                prop_assert_eq!(sent.len(), 1);
                let Packet::Connect(connect) = &sent[0] else {
                    return Err(TestCaseError::fail("the first packet isn't a CONNECT"));
                };
                prop_assert!(connect.clean_session);
                prop_assert_eq!(&connect.will, &session_config().will);
                self.model.connecting = Some(self.now);
                match answer {
                    Answer::Accept => self.feed(&Packet::ConnAck {
                        session_present: false,
                        code: ConnectReturnCode::Accepted,
                    }),
                    Answer::Refuse => {
                        self.model.expect_close =
                            Some(Closed::Refused(ConnectReturnCode::ServerUnavailable));
                        self.feed(&Packet::ConnAck {
                            session_present: false,
                            code: ConnectReturnCode::ServerUnavailable,
                        });
                    }
                    Answer::Silent => {}
                }
            }
            Step::Publish { qos, retain } => {
                let result =
                    self.client
                        .publish("spBv1.0/g/NDATA/site-1", b"x", qos, retain, at(self.now));
                if !self.model.connected {
                    prop_assert_eq!(result, Err(Error::NotConnected));
                    return Ok(());
                }
                if qos == QoS::AtLeastOnce && self.model.waiting.len() >= MAX_IN_FLIGHT {
                    prop_assert_eq!(result, Err(Error::TooManyInFlight));
                    return Ok(());
                }
                let packet_id = result.map_err(|e| TestCaseError::fail(e.to_string()))?;
                let sent = self.sent()?;
                prop_assert_eq!(sent.len(), 1);
                let Packet::Publish(publish) = &sent[0] else {
                    return Err(TestCaseError::fail("a publish that isn't a PUBLISH"));
                };
                prop_assert_eq!(publish.qos, qos);
                prop_assert_eq!(publish.retain, retain);
                prop_assert_eq!(publish.packet_id, packet_id);
                prop_assert!(!publish.dup);
                if let Some(id) = packet_id {
                    self.new_id(id)?;
                    self.model
                        .waiting
                        .insert(id, Waiting::Publish(publish.clone()));
                }
            }
            Step::Subscribe { filters } => {
                let list: Vec<(&str, QoS)> = ["a/#", "b/+", "c"][..filters]
                    .iter()
                    .map(|f| (*f, QoS::AtLeastOnce))
                    .collect();
                let result = self.client.subscribe(&list, at(self.now));
                if let Some(id) = self.waiting_kind(result)? {
                    self.sent()?;
                    self.model
                        .waiting
                        .insert(id, Waiting::Subscribe { filters });
                }
            }
            Step::Unsubscribe => {
                let result = self.client.unsubscribe(&["a/#"], at(self.now));
                if let Some(id) = self.waiting_kind(result)? {
                    self.sent()?;
                    self.model.waiting.insert(id, Waiting::Unsubscribe);
                }
            }
            Step::Acknowledge(index) => {
                if !self.model.connected || self.model.waiting.is_empty() {
                    return Ok(());
                }
                let ids: Vec<u16> = self.model.waiting.keys().copied().collect();
                let id = ids[index.index(ids.len())];
                let waiting = self.model.waiting.remove(&id).unwrap();
                let (ack, expected) = match waiting {
                    Waiting::Publish(_) => (
                        Packet::PubAck { packet_id: id },
                        Event::Published { packet_id: id },
                    ),
                    Waiting::Subscribe { filters } => {
                        let results = vec![Some(QoS::AtLeastOnce); filters];
                        (
                            Packet::SubAck {
                                packet_id: id,
                                results: results.clone(),
                            },
                            Event::Subscribed {
                                packet_id: id,
                                results,
                            },
                        )
                    }
                    Waiting::Unsubscribe => (
                        Packet::UnsubAck { packet_id: id },
                        Event::Unsubscribed { packet_id: id },
                    ),
                };
                self.feed(&ack);
                prop_assert_eq!(self.client.next_event(), Some(expected));
                prop_assert!(self.sent()?.is_empty());
            }
            Step::Message {
                qos,
                packet_id,
                dup,
            } => {
                if !self.model.connected {
                    return Ok(());
                }
                let message = Publish {
                    topic: "spBv1.0/g/NCMD/site-1".into(),
                    qos,
                    packet_id: (qos == QoS::AtLeastOnce).then_some(packet_id),
                    retain: false,
                    dup,
                    payload: vec![1, 2, 3],
                };
                self.feed(&Packet::Publish(message.clone()));
                prop_assert_eq!(self.client.next_event(), Some(Event::Message(message)));
                let sent = self.sent()?;
                match qos {
                    QoS::AtMostOnce => prop_assert!(sent.is_empty()),
                    QoS::AtLeastOnce => prop_assert_eq!(sent, vec![Packet::PubAck { packet_id }]),
                }
            }
            Step::Wait { ms } => self.wait_until(self.now + ms)?,
            Step::AnswerPings(answer) => {
                self.model.answers_pings = answer;
                if answer && self.model.ping.take().is_some() {
                    self.feed(&Packet::PingResp);
                }
            }
            Step::Lose => {
                if !self.client.is_down() {
                    self.model.expect_close = Some(Closed::Lost);
                }
                self.client.connection_lost();
            }
            Step::Disconnect => {
                let up = !self.client.is_down();
                if up {
                    self.model.expect_close = Some(Closed::Disconnected);
                }
                self.client.disconnect(at(self.now));
                let sent = self.sent()?;
                if up {
                    prop_assert_eq!(sent, vec![Packet::Disconnect]);
                } else {
                    prop_assert!(sent.is_empty());
                }
            }
        }
        self.events()?;
        self.check_timers()
    }

    /// The identifier a subscription or unsubscription got, checked, or
    /// None if the client was right to refuse it.
    fn waiting_kind(&mut self, result: Result<u16, Error>) -> Result<Option<u16>, TestCaseError> {
        if !self.model.connected {
            prop_assert_eq!(result, Err(Error::NotConnected));
            return Ok(None);
        }
        if self.model.waiting.len() >= MAX_IN_FLIGHT {
            prop_assert_eq!(result, Err(Error::TooManyInFlight));
            return Ok(None);
        }
        let id = result.map_err(|e| TestCaseError::fail(e.to_string()))?;
        self.new_id(id)?;
        Ok(Some(id))
    }

    fn new_id(&self, id: u16) -> Result<(), TestCaseError> {
        prop_assert_ne!(id, 0);
        prop_assert!(
            !self.model.waiting.contains_key(&id),
            "identifier {id} given out while still waiting"
        );
        Ok(())
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_session_holds_what_the_model_holds_and_keeps_its_timers(
        steps in proptest::collection::vec(step(), 1..MAX_STEPS),
    ) {
        let mut run = Run {
            client: Client::new(session_config()),
            model: Model { answers_pings: true, ..Model::default() },
            now: 0,
        };
        for step in &steps {
            run.step(step)?;
        }
        // However it ended, a disconnect leaves nothing unreported.
        run.step(&Step::Disconnect)?;
        prop_assert!(run.model.waiting.is_empty());
        prop_assert!(run.client.is_down());
    }
}
