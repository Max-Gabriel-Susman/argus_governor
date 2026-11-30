//! Property tests for the Sparkplug rules. proptest generates random
//! payloads and random sequences of session events, and checks:
//!
//! 1. The codec: any payload reads back as itself, unknown fields mixed in
//!    change nothing, and no input whatever makes it panic.
//! 2. The session, run beside a plain model of its phases: seq goes up by
//!    one, mod 256, across the NBIRTH and the NDATA after it; the bdSeq in
//!    each NDEATH, published or registered as the will, is the one in the
//!    NBIRTH before it on that connection; nothing but an NBIRTH comes first
//!    on a connection; no NBIRTH while a configured primary host is offline;
//!    a born node that leaves on its own publishes its NDEATH first; every
//!    NBIRTH carries the boot nonce and the last lease the controller took;
//!    and a lease is applied only from an NCMD that holds all of it.
//!
//! When a property fails, proptest shrinks the case, prints it, and saves its
//! seed in `properties.proptest-regressions` next to this file. Commit that
//! file: proptest runs the saved cases first, every time.

use governor_sparkplug::codec::{Metric, Payload, Value};
use governor_sparkplug::metrics::{self, Lease, Telemetry};
use governor_sparkplug::session::{Action, Config, Event, Session};
use governor_sparkplug::state::State;
use governor_sparkplug::topic::{Id, Kind, Topic};
use governor_uplink::Sample;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const CASES: u32 = 1_000;
const MAX_EVENTS: usize = 120;
const NOW: u64 = 1_764_500_000_000;
const NCMD: &str = "spBv1.0/bench/NCMD/site-1";
const STATE_TOPIC: &str = "spBv1.0/STATE/host-a";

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

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<u32>().prop_map(Value::Int),
        any::<u64>().prop_map(Value::Long),
        any::<bool>().prop_map(Value::Boolean),
        ".{0,12}".prop_map(Value::String),
    ]
}

fn metric() -> impl Strategy<Value = Metric> {
    (
        proptest::option::of(".{0,24}"),
        proptest::option::of(any::<u64>()),
        proptest::option::of(any::<u64>()),
        proptest::option::of(any::<u32>()),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(value()),
    )
        .prop_map(
            |(name, alias, timestamp, datatype, is_historical, is_null, value)| Metric {
                name,
                alias,
                timestamp,
                datatype,
                is_historical,
                is_null,
                value,
            },
        )
}

fn payload() -> impl Strategy<Value = Payload> {
    (
        proptest::option::of(any::<u64>()),
        proptest::collection::vec(metric(), 0..6),
        proptest::option::of(any::<u64>()),
    )
        .prop_map(|(timestamp, metrics, seq)| Payload {
            timestamp,
            metrics,
            seq,
        })
}

/// One field the payload message doesn't use, encoded: a number from 4 up,
/// with any of the four wire types that carry data.
fn unknown_field() -> impl Strategy<Value = Vec<u8>> {
    (
        4u64..5000,
        0u8..4,
        any::<u64>(),
        proptest::collection::vec(any::<u8>(), 0..10),
    )
        .prop_map(|(field, kind, number, bytes)| {
            let mut out = Vec::new();
            let wire = [0u64, 1, 2, 5][usize::from(kind)];
            governor_sparkplug::codec::put_varint(&mut out, (field << 3) | wire);
            match wire {
                0 => governor_sparkplug::codec::put_varint(&mut out, number),
                1 => out.extend(number.to_le_bytes()),
                2 => {
                    governor_sparkplug::codec::put_varint(&mut out, bytes.len() as u64);
                    out.extend(bytes);
                }
                _ => out.extend((number as u32).to_le_bytes()),
            }
            out
        })
}

/// The payload's top-level fields, each encoded on its own, in order.
fn fields(payload: &Payload) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(timestamp) = payload.timestamp {
        out.push(
            Payload {
                timestamp: Some(timestamp),
                ..Payload::default()
            }
            .encode(),
        );
    }
    for metric in &payload.metrics {
        out.push(
            Payload {
                metrics: vec![metric.clone()],
                ..Payload::default()
            }
            .encode(),
        );
    }
    if let Some(seq) = payload.seq {
        out.push(
            Payload {
                seq: Some(seq),
                ..Payload::default()
            }
            .encode(),
        );
    }
    out
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn any_payload_reads_back_as_itself(payload in payload()) {
        prop_assert_eq!(Payload::decode(&payload.encode()), Ok(payload));
    }

    #[test]
    fn unknown_fields_mixed_in_change_nothing(
        payload in payload(),
        unknown in proptest::collection::vec((any::<proptest::sample::Index>(), unknown_field()), 0..6),
    ) {
        let mut parts = fields(&payload);
        for (at, field) in unknown {
            let at = at.index(parts.len() + 1);
            parts.insert(at, field);
        }
        let bytes = parts.concat();
        prop_assert_eq!(Payload::decode(&bytes), Ok(payload));
    }

    #[test]
    fn no_input_makes_the_decoder_panic(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
        let _ = Payload::decode(&bytes);
    }

    #[test]
    fn a_damaged_payload_is_an_error_or_a_payload_never_a_panic(
        payload in payload(),
        cut in any::<proptest::sample::Index>(),
        flips in proptest::collection::vec((any::<proptest::sample::Index>(), any::<u8>()), 0..4),
    ) {
        let mut bytes = payload.encode();
        for (at, xor) in flips {
            if !bytes.is_empty() {
                let at = at.index(bytes.len());
                bytes[at] ^= xor;
            }
        }
        let cut = cut.index(bytes.len() + 1);
        let _ = Payload::decode(&bytes[..cut]);
    }
}

// ---- The session ----

#[derive(Clone, Debug)]
enum Step {
    Connect,
    Connected,
    Lost,
    /// The primary host's STATE, with a timestamp that may go backwards.
    State {
        online: bool,
        timestamp: u64,
    },
    Rebirth,
    /// The lease's six metrics, only those whose bit is set.
    Lease {
        lease: Lease,
        present: u8,
    },
    Ack(u64),
    /// This many records in a row.
    Send(u16),
    Shutdown,
    /// A message that isn't one: a bad payload on the NCMD or STATE topic.
    Junk {
        on_state: bool,
        bytes: Vec<u8>,
    },
}

fn lease() -> impl Strategy<Value = Lease> {
    (
        any::<u16>(),
        any::<u64>(),
        any::<u32>(),
        any::<i32>(),
        any::<i32>(),
        any::<u32>(),
    )
        .prop_map(
            |(issuer, boot_nonce, sequence, setpoint_w, setpoint_var, duration_ms)| Lease {
                issuer,
                boot_nonce,
                sequence,
                setpoint_w,
                setpoint_var,
                duration_ms,
            },
        )
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(Step::Connect),
        3 => Just(Step::Connected),
        1 => Just(Step::Lost),
        4 => (any::<bool>(), 0u64..40).prop_map(|(online, timestamp)| Step::State { online, timestamp }),
        1 => Just(Step::Rebirth),
        // A whole lease half the time.
        2 => (lease(), prop_oneof![Just(0b11_1111u8), 0u8..64])
            .prop_map(|(lease, present)| Step::Lease { lease, present }),
        1 => any::<u64>().prop_map(Step::Ack),
        6 => prop_oneof![1u16..4, 1u16..600].prop_map(Step::Send),
        1 => Just(Step::Shutdown),
        1 => (any::<bool>(), proptest::collection::vec(any::<u8>(), 0..12))
            .prop_map(|(on_state, bytes)| Step::Junk { on_state, bytes }),
    ]
}

/// The phases, stated plainly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Down,
    Connecting,
    Waiting,
    Born,
}

struct Model {
    primary: bool,
    phase: Phase,
    newest_state: Option<u64>,
}

impl Model {
    /// The phase after `step`, and whether the step's lease (if any) should
    /// be applied.
    fn step(&mut self, step: &Step) -> bool {
        use Phase::*;
        match (step, self.phase) {
            (Step::Connect, _) => self.phase = Connecting,
            (Step::Connected, Connecting) => self.phase = if self.primary { Waiting } else { Born },
            (Step::Lost, _) => self.phase = Down,
            (Step::Shutdown, _) => self.phase = Down,
            (Step::State { online, timestamp }, Waiting | Born) if self.primary => {
                if self.newest_state.is_none_or(|newest| *timestamp >= newest) {
                    self.newest_state = Some(*timestamp);
                    self.phase = match (online, self.phase) {
                        (true, Waiting) => Born,
                        (false, Born) => Down,
                        (_, phase) => phase,
                    };
                }
            }
            (Step::Lease { present, .. }, Born) => return *present == 0b11_1111,
            _ => {}
        }
        false
    }
}

fn record(sequence: u64) -> Telemetry {
    Telemetry {
        stream: 1,
        sequence,
        replay: sequence.is_multiple_of(3),
        lost: 0,
        sample: Sample {
            time_ms: NOW,
            output_w: 1000,
            output_var: -200,
            soc_permille: 500,
            lease_w: None,
            lease_var: None,
        },
    }
}

fn ncmd(metrics: Vec<Metric>) -> Vec<u8> {
    Payload {
        metrics,
        ..Payload::default()
    }
    .encode()
}

/// Runs one step through the session: the actions it gave, in order.
fn run(session: &mut Session, step: &Step, sent: &mut u64) -> Vec<Action> {
    let receive = |session: &mut Session, topic: &str, payload: &[u8]| {
        session.handle(NOW, Event::Received { topic, payload })
    };
    match step {
        Step::Connect => session.handle(NOW, Event::Connect),
        Step::Connected => session.handle(NOW, Event::Connected),
        Step::Lost => session.handle(NOW, Event::ConnectionLost),
        Step::Shutdown => session.handle(NOW, Event::Shutdown),
        Step::State { online, timestamp } => {
            let state = State {
                online: *online,
                timestamp: *timestamp,
            };
            receive(session, STATE_TOPIC, &state.encode())
        }
        Step::Rebirth => {
            let rebirth = Metric {
                name: Some("Node Control/Rebirth".into()),
                value: Some(Value::Boolean(true)),
                ..Metric::default()
            };
            receive(session, NCMD, &ncmd(vec![rebirth]))
        }
        Step::Lease { lease, present } => {
            let metrics = metrics::lease_command(lease)
                .metrics
                .into_iter()
                .enumerate()
                .filter(|(n, _)| present & (1 << n) != 0)
                .map(|(_, m)| m)
                .collect();
            receive(session, NCMD, &ncmd(metrics))
        }
        Step::Ack(through) => {
            let ack = Metric {
                alias: Some(2),
                value: Some(Value::Long(*through)),
                ..Metric::default()
            };
            receive(session, NCMD, &ncmd(vec![ack]))
        }
        Step::Send(n) => {
            let mut actions = Vec::new();
            for _ in 0..*n {
                // The gateway sends only while born.
                if session.is_born() {
                    *sent += 1;
                    actions.extend(session.handle(NOW, Event::Send(&record(*sent))));
                }
            }
            actions
        }
        Step::Junk { on_state, bytes } => {
            receive(session, if *on_state { STATE_TOPIC } else { NCMD }, bytes)
        }
    }
}

/// What a published message was.
fn kind(topic: &str) -> Kind {
    match Topic::parse(topic) {
        Some(Topic::Node { kind, .. }) => kind,
        other => panic!("published on {topic}: {other:?}"),
    }
}

fn bd_seq(payload: &Payload) -> u64 {
    match payload
        .metrics
        .iter()
        .find(|m| m.name.as_deref() == Some("bdSeq"))
    {
        Some(Metric {
            value: Some(Value::Long(v)),
            ..
        }) => *v,
        other => panic!("no bdSeq: {other:?}"),
    }
}

/// What the checks remember about the current connection.
#[derive(Default)]
struct Connection {
    /// The bdSeq of the will registered with it.
    will: Option<u64>,
    /// The bdSeq of the last NBIRTH on it.
    born: Option<u64>,
    /// The seq of the last NBIRTH or NDATA on it.
    seq: Option<u64>,
    published: usize,
}

fn session_config(primary: bool) -> Config {
    Config {
        group: Id::new("bench").unwrap(),
        edge_node: Id::new("site-1").unwrap(),
        primary_host: primary.then(|| Id::new("host-a").unwrap()),
        boot_nonce: 99,
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_session_keeps_sparkplugs_rules(
        primary in any::<bool>(),
        first_bd_seq in any::<u8>(),
        steps in proptest::collection::vec(step(), 0..MAX_EVENTS),
    ) {
        let mut session = Session::new(session_config(primary), first_bd_seq);
        let mut model = Model { primary, phase: Phase::Down, newest_state: None };
        let mut connection = Connection::default();
        let mut last_will: Option<u64> = None;
        let mut sent = 0;
        let mut accepted: Option<u32> = None;
        for step in &steps {
            let born_before = model.phase == Phase::Born;
            let lease_expected = model.step(step);
            let actions = run(&mut session, step, &mut sent);
            prop_assert_eq!(session.is_born(), model.phase == Phase::Born, "after {:?}", step);

            for (n, action) in actions.iter().enumerate() {
                match action {
                    Action::Connect { will } => {
                        let will_bd_seq = bd_seq(&Payload::decode(&will.payload).unwrap());
                        // Each connection's bdSeq is one up from the last.
                        let expected = last_will.map_or(u64::from(first_bd_seq), |b| (b + 1) % 256);
                        prop_assert_eq!(will_bd_seq, expected);
                        prop_assert_eq!(kind(&will.topic), Kind::NDeath);
                        last_will = Some(will_bd_seq);
                        connection = Connection { will: Some(will_bd_seq), ..Connection::default() };
                    }
                    Action::Publish(message) => {
                        let payload = Payload::decode(&message.payload).unwrap();
                        let kind = kind(&message.topic);
                        // Nothing but an NBIRTH comes first on a connection.
                        if connection.published == 0 {
                            prop_assert_eq!(kind, Kind::NBirth, "first publish on a connection");
                        }
                        connection.published += 1;
                        match kind {
                            Kind::NBirth => {
                                // No NBIRTH while a primary host is offline:
                                // only a STATE online, or a rebirth while
                                // born, publishes one.
                                if primary {
                                    let online_state = matches!(step, Step::State { online: true, .. });
                                    let rebirth = matches!(step, Step::Rebirth) && born_before;
                                    prop_assert!(online_state || rebirth, "NBIRTH on {:?}", step);
                                }
                                prop_assert_eq!(Some(bd_seq(&payload)), connection.will);
                                prop_assert_eq!(payload.seq, Some(0));
                                prop_assert_eq!(actions.get(n + 1), Some(&Action::ResendUnacknowledged));
                                // It tells the host this run's boot nonce and
                                // the last lease the controller took.
                                let birth = metrics::read_birth(&payload).expect("an NBIRTH the host can read");
                                prop_assert_eq!(birth.boot_nonce, 99);
                                prop_assert_eq!(birth.last_lease_sequence, accepted);
                                connection.born = Some(bd_seq(&payload));
                                connection.seq = Some(0);
                            }
                            Kind::NData => {
                                // seq goes up by one, mod 256.
                                let last = connection.seq.expect("NDATA before NBIRTH");
                                prop_assert_eq!(payload.seq, Some((last + 1) % 256));
                                connection.seq = payload.seq;
                            }
                            Kind::NDeath => {
                                // The NDEATH's bdSeq is the NBIRTH's.
                                prop_assert!(connection.born.is_some(), "NDEATH without NBIRTH");
                                prop_assert_eq!(Some(bd_seq(&payload)), connection.born);
                                prop_assert_eq!(payload.seq, None);
                                prop_assert_eq!(actions.get(n + 1), Some(&Action::Disconnect));
                            }
                            Kind::NCmd => prop_assert!(false, "the node published an NCMD"),
                        }
                    }
                    Action::Lease(applied) => {
                        // Only from an NCMD that held the whole lease.
                        let Step::Lease { lease, present } = step else {
                            return Err(TestCaseError::fail(format!("a lease from {step:?}")));
                        };
                        prop_assert_eq!(*present, 0b11_1111);
                        prop_assert_eq!(applied, lease);
                    }
                    Action::Ack { .. } => prop_assert!(born_before && matches!(step, Step::Ack(_))),
                    _ => {}
                }
            }
            let leases = actions.iter().filter(|a| matches!(a, Action::Lease(_))).count();
            prop_assert_eq!(leases, usize::from(lease_expected), "leases from {:?}", step);
            // The controller takes every lease handed on, as the gateway
            // then tells the session.
            if let Some(Action::Lease(lease)) = actions.iter().find(|a| matches!(a, Action::Lease(_))) {
                accepted = Some(lease.sequence);
                session.set_last_lease_sequence(accepted);
            }
            // A born node that leaves on its own (a shutdown, or its host
            // going offline) publishes its NDEATH first, since the broker
            // publishes the will only when a connection drops.
            if born_before && model.phase == Phase::Down && !matches!(step, Step::Lost | Step::Connect) {
                let deaths = actions
                    .iter()
                    .filter(|a| matches!(a, Action::Publish(m) if kind(&m.topic) == Kind::NDeath))
                    .count();
                prop_assert_eq!(deaths, 1, "leaving on {:?}", step);
                prop_assert_eq!(actions.last(), Some(&Action::Disconnect));
            }
        }
    }
}
