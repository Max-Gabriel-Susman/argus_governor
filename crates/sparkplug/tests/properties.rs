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
//!    a lease is applied only from an NCMD that holds all of it; and NBIRTH
//!    and NDATA go at QoS 0, an NDEATH and the will at QoS 1, none retained;
//!    and a health report goes up as an NDATA exactly when the node is born.
//! 3. The decoder adapter's node, as the primary host sees it: the host
//!    takes exactly the steps a plain model takes from everything heard so
//!    far, only from a born node and the latest birth's run, each run's in
//!    order, and the same NDATA again changes nothing. Its NBIRTH and its
//!    steps read back through the wire.
//! 4. The primary host's side of the site's session, beside a plain model
//!    of what it knows of each node: since each NBIRTH, the NDATA it passes
//!    on count up by one from the NBIRTH's seq, mod 256; an NDEATH passes
//!    only with the bdSeq of the NBIRTH before it; and it asks a node for a
//!    new NBIRTH at most once between births.
//! 5. The decoder adapter's session, beside the site's model of the phases:
//!    the same rules for bdSeq, seq, the will, the NBIRTH first, waiting for
//!    the primary host and the NDEATH; each command fired goes out exactly
//!    when the node is born, as the run's next sequence, and is dropped
//!    otherwise; each NBIRTH says the last sequence sent; and the host's
//!    `Steps`, handed everything published and the broker's wills, takes
//!    every step sent, once, and agrees with the node on whether it's born.
//! 6. The primary host with the adapter's node named, beside a site: it
//!    reads the site exactly as a host without the adapter's name does, and
//!    takes from the adapter exactly the steps a plain model takes (born, in
//!    order, the latest birth's run, above the last taken), never one twice.
//!
//! When a property fails, proptest shrinks the case, prints it, and saves its
//! seed in `properties.proptest-regressions` next to this file. Commit that
//! file: proptest runs the saved cases first, every time.

use governor_sparkplug::adapter;
use governor_sparkplug::codec::{Metric, Payload, Value};
use governor_sparkplug::input;
use governor_sparkplug::metrics::{self, Lease, Telemetry};
use governor_sparkplug::session::{Action, Config, Event, QoS, Session};
use governor_sparkplug::state::State;
use governor_sparkplug::topic::{Id, Kind, Topic};
use governor_uplink::{Health, LeaseState, Sample};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const CASES: u32 = 1_000;
const MAX_EVENTS: usize = 120;
const NOW: u64 = 1_764_500_000_000;
const NCMD: &str = "spBv1.0/bench/NCMD/site-1";
const STATE_TOPIC: &str = "spBv1.0/STATE/host-a";
/// The stream the session's store holds.
const STREAM: u64 = 7;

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

#[derive(Clone, Debug, PartialEq)]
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
    /// An acknowledgment through `through`, of `stream`, or with no
    /// `Telemetry/ack_stream` at all when that's None.
    Ack {
        through: u64,
        stream: Option<u64>,
    },
    /// This many records in a row.
    Send(u16),
    /// A health report, born or not: the session drops one that comes while
    /// it isn't.
    Report,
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
        // Mostly the store's stream, sometimes another or none.
        1 => (any::<u64>(), prop_oneof![
            4 => Just(Some(STREAM)),
            1 => any::<u64>().prop_map(Some),
            1 => Just(None),
        ])
            .prop_map(|(through, stream)| Step::Ack { through, stream }),
        6 => prop_oneof![1u16..4, 1u16..600].prop_map(Step::Send),
        2 => Just(Step::Report),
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
        historical: sequence.is_multiple_of(3),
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
            let metrics = metrics::lease_command(1_764_500_000_000, lease)
                .metrics
                .into_iter()
                .enumerate()
                .filter(|(n, _)| present & (1 << n) != 0)
                .map(|(_, m)| m)
                .collect();
            receive(session, NCMD, &ncmd(metrics))
        }
        Step::Ack { through, stream } => {
            let by_alias = |alias: u64, value: u64| Metric {
                alias: Some(alias),
                value: Some(Value::Long(value)),
                ..Metric::default()
            };
            let mut ack = vec![by_alias(2, *through)];
            ack.extend(stream.map(|stream| by_alias(5, stream)));
            receive(session, NCMD, &ncmd(ack))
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
        Step::Report => session.handle(NOW, Event::Report(&health())),
        Step::Junk { on_state, bytes } => {
            receive(session, if *on_state { STATE_TOPIC } else { NCMD }, bytes)
        }
    }
}

fn health() -> Health {
    Health {
        time_ms: NOW,
        lease: LeaseState::Valid,
        since_renewal_ms: Some(900),
        backlog: 2,
        oldest_unacked_ms: None,
        replay_per_s: 0,
        thinning: 1,
        plc: None,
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
        stream: STREAM,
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
        // The highest acknowledgment of the store's stream taken so far.
        let mut acked: Option<u64> = None;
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
                        prop_assert_eq!((will.qos, will.retain), (QoS::AtLeastOnce, false));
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
                        // NBIRTH and NDATA at QoS 0, an NDEATH at QoS 1 like
                        // its will, and nothing retained.
                        let qos = if kind == Kind::NDeath { QoS::AtLeastOnce } else { QoS::AtMostOnce };
                        prop_assert_eq!((message.qos, message.retain), (qos, false), "{:?}", kind);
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
                                // And the store's stream, with the highest
                                // acknowledgment taken for it.
                                prop_assert_eq!(birth.stream, STREAM);
                                prop_assert_eq!(birth.acked, acked);
                                connection.born = Some(bd_seq(&payload));
                                connection.seq = Some(0);
                            }
                            Kind::NData => {
                                // seq goes up by one, mod 256.
                                let last = connection.seq.expect("NDATA before NBIRTH");
                                prop_assert_eq!(payload.seq, Some((last + 1) % 256));
                                connection.seq = payload.seq;
                                // A report goes up as health, a record as a
                                // record.
                                if *step == Step::Report {
                                    prop_assert_eq!(metrics::read_health(&payload), Some(health()));
                                } else {
                                    prop_assert!(metrics::read_data(&payload).is_some());
                                }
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
                    Action::Ack { through } => {
                        // Only from a born node's ack of the store's stream.
                        prop_assert!(born_before);
                        prop_assert_eq!(
                            step,
                            &Step::Ack { through: *through, stream: Some(STREAM) }
                        );
                    }
                    _ => {}
                }
            }
            let leases = actions.iter().filter(|a| matches!(a, Action::Lease(_))).count();
            prop_assert_eq!(leases, usize::from(lease_expected), "leases from {:?}", step);
            // A report goes up exactly when the node is born.
            if *step == Step::Report {
                prop_assert_eq!(actions.len(), usize::from(born_before), "a report");
            }
            // A born node takes every ack of its store's stream, and refuses
            // one of another stream or with no stream.
            let acks = actions.iter().filter(|a| matches!(a, Action::Ack { .. })).count();
            let ack_expected = born_before && matches!(step, Step::Ack { stream: Some(STREAM), .. });
            prop_assert_eq!(acks, usize::from(ack_expected), "acks from {:?}", step);
            if let (true, Step::Ack { through, .. }) = (ack_expected, step) {
                acked = acked.max(Some(*through));
            }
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

// ---- The adapter's node, as the primary host sees it ----

/// What the host hears from the adapter's node.
#[derive(Clone, Debug)]
enum Heard {
    Birth { bd_seq: u8, birth: input::Birth },
    Death { bd_seq: u8 },
    Step(input::Step),
}

const COMMANDS: [&str; 4] = ["real-up", "real-down", "reactive-up", "reactive-down"];

fn heard() -> impl Strategy<Value = Heard> {
    // Few runs, bdSeqs and sequences, so repeats, late deaths, a run coming
    // back and steps from another run all come up often.
    prop_oneof![
        1 => (0u8..4, 0u64..3, proptest::option::of(0u64..20)).prop_map(
            |(bd_seq, run_nonce, last_sequence)| Heard::Birth {
                bd_seq,
                birth: input::Birth { run_nonce, last_sequence },
            }
        ),
        1 => (0u8..4).prop_map(|bd_seq| Heard::Death { bd_seq }),
        8 => (0u64..3, 0u64..25, proptest::sample::select(&COMMANDS[..])).prop_map(
            |(run_nonce, sequence, command)| Heard::Step(input::Step {
                run_nonce,
                sequence,
                command: command.into(),
            })
        ),
    ]
}

/// Whether the host should take the step at `at`, worked out from
/// everything heard before it rather than from a running state: the latest
/// NBIRTH must not have been ended by an NDEATH with its bdSeq, the step must
/// be from that birth's run, and its sequence must be above every sequence
/// the births of that run declared and every step taken from it, since the
/// run's births began (the latest birth of a different run ends them).
fn model_takes(heard: &[Heard], taken: &[bool], at: usize) -> bool {
    let Heard::Step(step) = &heard[at] else {
        return false;
    };
    let Some(last_birth) = heard[..at]
        .iter()
        .rposition(|h| matches!(h, Heard::Birth { .. }))
    else {
        return false;
    };
    let Heard::Birth { bd_seq, birth } = &heard[last_birth] else {
        unreachable!()
    };
    let ended = heard[last_birth..at]
        .iter()
        .any(|h| matches!(h, Heard::Death { bd_seq: b } if b == bd_seq));
    if ended || step.run_nonce != birth.run_nonce {
        return false;
    }
    // Where this run's births began.
    let since = heard[..last_birth]
        .iter()
        .rposition(|h| matches!(h, Heard::Birth { birth: b, .. } if b.run_nonce != birth.run_nonce))
        .map_or(0, |i| i + 1);
    let declared = heard[since..at].iter().filter_map(|h| match h {
        Heard::Birth { birth: b, .. } => b.last_sequence,
        _ => None,
    });
    let first_birth = heard[since..at]
        .iter()
        .position(|h| matches!(h, Heard::Birth { .. }))
        .map_or(at, |i| since + i);
    let taken_before = (first_birth..at)
        .filter(|&i| taken[i])
        .map(|i| match &heard[i] {
            Heard::Step(s) => s.sequence,
            _ => unreachable!(),
        });
    declared
        .chain(taken_before)
        .max()
        .is_none_or(|floor| step.sequence > floor)
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_host_takes_each_adapter_step_once_in_order(
        heard in proptest::collection::vec(heard(), 0..MAX_EVENTS),
    ) {
        let mut steps = input::Steps::new();
        let mut taken = vec![false; heard.len()];
        // The latest birth's run, and whether it's still born.
        let mut run: Option<u64> = None;
        let mut born = false;
        let mut bd = 0;
        let mut taken_in_run: Vec<u64> = Vec::new();
        for (at, h) in heard.iter().enumerate() {
            match h {
                Heard::Birth { bd_seq, birth } => {
                    steps.birth(*bd_seq, birth);
                    if run != Some(birth.run_nonce) {
                        taken_in_run.clear();
                    }
                    run = Some(birth.run_nonce);
                    born = true;
                    bd = *bd_seq;
                }
                Heard::Death { bd_seq } => {
                    let ended = steps.death(*bd_seq);
                    prop_assert_eq!(ended, born && *bd_seq == bd);
                    born &= !ended;
                }
                Heard::Step(step) => {
                    let result = steps.take(step);
                    taken[at] = result.is_ok();
                    prop_assert_eq!(taken[at], model_takes(&heard, &taken, at), "at {}", at);
                    match result {
                        Ok(()) => {
                            // Never while not born, never from another run,
                            // and each run's steps strictly in order.
                            prop_assert!(born);
                            prop_assert_eq!(run, Some(step.run_nonce));
                            prop_assert!(taken_in_run.last().is_none_or(|&l| step.sequence > l));
                            taken_in_run.push(step.sequence);
                            // The same NDATA again changes nothing.
                            let mut again = steps;
                            prop_assert!(
                                matches!(again.take(step), Err(input::Ignored::NotNew { .. })),
                                "a repeat of {:?} was taken",
                                step
                            );
                            prop_assert_eq!(again, steps);
                        }
                        Err(input::Ignored::NotBorn) => prop_assert!(!born),
                        Err(input::Ignored::OtherRun { born: b, step: s }) => {
                            prop_assert_eq!(Some(b), run);
                            prop_assert_eq!(s, step.run_nonce);
                        }
                        Err(input::Ignored::NotNew { step: s, .. }) => {
                            prop_assert_eq!(s, step.sequence);
                        }
                    }
                }
            }
            prop_assert_eq!(steps.is_born(), born);
        }
    }

    #[test]
    fn the_adapters_births_and_steps_read_back_through_the_wire(
        run_nonce in any::<u64>(),
        last_sequence in proptest::option::of(any::<u64>()),
        sequence in any::<u64>(),
        command in "[a-z-]{1,32}",
        bd_seq in any::<u8>(),
        seq in any::<u8>(),
        timestamp_ms in any::<u64>(),
    ) {
        let birth = input::Birth { run_nonce, last_sequence };
        let payload = Payload::decode(&input::birth(timestamp_ms, bd_seq, seq, &birth).encode()).unwrap();
        prop_assert_eq!(input::read_birth(&payload), Some(birth));
        prop_assert_eq!(metrics::read_bd_seq(&payload), Some(bd_seq));
        let step = input::Step { run_nonce, sequence, command };
        let payload = Payload::decode(&input::data(timestamp_ms, seq, &step).encode()).unwrap();
        prop_assert_eq!(payload.seq, Some(u64::from(seq)));
        prop_assert_eq!(input::read_step(&payload), Some(step));
    }
}

// ---- The primary host's side of the site's session ----

/// A message from one of three nodes. A data message's seq is the one its
/// node would send next, moved on by `skip`: 0 is in order, 1 and 2 lose
/// messages, and 255 repeats the last one.
#[derive(Clone, Debug)]
enum FromNode {
    Birth { node: usize, bd_seq: u8, seq: u8 },
    Data { node: usize, skip: u8 },
    Death { node: usize, bd_seq: u8 },
}

fn from_node() -> impl Strategy<Value = FromNode> {
    prop_oneof![
        1 => (0usize..3, 0u8..4, prop_oneof![Just(0u8), Just(255u8), any::<u8>()])
            .prop_map(|(node, bd_seq, seq)| FromNode::Birth { node, bd_seq, seq }),
        1 => (0usize..3, 0u8..4).prop_map(|(node, bd_seq)| FromNode::Death { node, bd_seq }),
        12 => (0usize..3, prop_oneof![20 => Just(0u8), 1 => Just(1u8), 1 => Just(2u8), 1 => Just(255u8)])
            .prop_map(|(node, skip)| FromNode::Data { node, skip }),
    ]
}

/// The plain model of what the host knows of one node.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Known {
    Unknown,
    Asked,
    Born { bd_seq: u8, next_seq: u8 },
}

const NODES: [&str; 3] = ["site-1", "site-2", "site-3"];

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_host_follows_each_nodes_births_seqs_and_deaths(
        messages in proptest::collection::vec(from_node(), 0..MAX_EVENTS * 2),
    ) {
        use governor_sparkplug::host::{Heard as Host, Ignored, Lost, Nodes};
        let birth_of = metrics::Birth { boot_nonce: 77, last_lease_sequence: None, acked: None, stream: 5 };
        let mut nodes = Nodes::new(Id::new("bench").unwrap());
        let mut known = [Known::Unknown; 3];
        // The seq each node would send next, and the record numbers sent.
        let mut sending = [0u8; 3];
        let mut sent = 0u64;
        // Since each node's latest birth: its seq, the seqs of the data passed
        // on, and the rebirths asked for.
        let mut since_birth: [(Option<u8>, Vec<u8>, u32); 3] = Default::default();
        for message in &messages {
            let (node, kind, payload) = match *message {
                FromNode::Birth { node, bd_seq, seq } => {
                    sending[node] = seq.wrapping_add(1);
                    (node, "NBIRTH", metrics::birth(NOW, bd_seq, seq, &birth_of))
                }
                FromNode::Data { node, skip } => {
                    let seq = sending[node].wrapping_add(skip);
                    sending[node] = seq.wrapping_add(1);
                    sent += 1;
                    (node, "NDATA", metrics::data(NOW, seq, &record(sent)))
                }
                FromNode::Death { node, bd_seq } => (node, "NDEATH", metrics::death(bd_seq)),
            };
            let id = Id::new(NODES[node]).unwrap();
            let topic = format!("spBv1.0/bench/{kind}/{}", NODES[node]);
            let heard = nodes.heard(&topic, &payload.encode());
            let seq = payload.seq.map(|s| s as u8);
            let model = match (message, known[node]) {
                (FromNode::Birth { bd_seq, .. }, _) => {
                    known[node] = Known::Born { bd_seq: *bd_seq, next_seq: seq.unwrap().wrapping_add(1) };
                    Host::Birth { node: id.clone(), bd_seq: *bd_seq, birth: birth_of }
                }
                (FromNode::Data { .. }, Known::Born { bd_seq, next_seq }) if seq == Some(next_seq) => {
                    known[node] = Known::Born { bd_seq, next_seq: next_seq.wrapping_add(1) };
                    Host::Data { node: id.clone(), record: record(sent) }
                }
                (FromNode::Data { .. }, Known::Born { next_seq, .. }) => {
                    known[node] = Known::Asked;
                    Host::Rebirth { node: id.clone(), why: Lost::OutOfOrder { expected: next_seq, got: seq.unwrap() } }
                }
                (FromNode::Data { .. }, Known::Unknown) => {
                    known[node] = Known::Asked;
                    Host::Rebirth { node: id.clone(), why: Lost::NotBorn }
                }
                (FromNode::Data { .. }, Known::Asked) => Host::Ignored(Ignored::StillNotBorn(id.clone())),
                (FromNode::Death { bd_seq, .. }, Known::Born { bd_seq: born, .. }) if *bd_seq == born => {
                    known[node] = Known::Unknown;
                    Host::Death { node: id.clone(), bd_seq: *bd_seq }
                }
                (FromNode::Death { bd_seq, .. }, k) => Host::Ignored(Ignored::StaleDeath {
                    node: id.clone(),
                    bd_seq: Some(*bd_seq),
                    born: match k { Known::Born { bd_seq, .. } => Some(bd_seq), _ => None },
                }),
            };
            prop_assert_eq!(&heard, &model, "{:?}", message);
            prop_assert_eq!(nodes.is_born(&id), matches!(known[node], Known::Born { .. }));

            // The same, without the model: since a birth, the data passed on
            // count up by one from its seq, mod 256, each the record sent;
            // a death passes only with the bdSeq of the birth before it; and
            // one rebirth at most is asked for between births.
            let since = &mut since_birth[node];
            match &heard {
                Host::Birth { .. } => *since = (seq, Vec::new(), 0),
                Host::Data { record: r, .. } => {
                    let first = since.0.expect("data passed on before any birth");
                    let expected = first.wrapping_add(since.1.len() as u8 + 1);
                    prop_assert_eq!(seq, Some(expected));
                    prop_assert_eq!(r.sequence, sent);
                    since.1.push(expected);
                }
                Host::Rebirth { .. } => {
                    since.2 += 1;
                    prop_assert!(since.2 <= 1, "asked twice for one rebirth");
                }
                Host::Death { bd_seq, .. } => {
                    let FromNode::Death { bd_seq: b, .. } = message else { unreachable!() };
                    prop_assert_eq!(bd_seq, b);
                    // Data after a death needs a new birth.
                    since.0 = None;
                }
                Host::InputBirth { .. } | Host::Step { .. } => {
                    prop_assert!(false, "an adapter's message from a host without one: {:?}", heard)
                }
                Host::Health { .. } => prop_assert!(false, "health from a node that sent none"),
                Host::Ignored(_) => {}
            }
        }
    }
}

// ---- The primary host with the adapter's node beside a site ----

/// A message from the site (node 0 of [`FromNode`]) or the adapter. The
/// adapter's steps come from one of two runs, with small sequences so that
/// repeats and older ones are common.
#[derive(Clone, Debug)]
enum Mixed {
    Site(FromNode),
    Birth {
        bd_seq: u8,
        seq: u8,
        run: u64,
        last: Option<u64>,
    },
    Data {
        skip: u8,
        run: u64,
        sequence: u64,
    },
    Death {
        bd_seq: u8,
    },
}

fn mixed() -> impl Strategy<Value = Mixed> {
    let skip = prop_oneof![20 => Just(0u8), 1 => Just(1u8), 1 => Just(255u8)];
    prop_oneof![
        6 => from_node().prop_map(|message| Mixed::Site(match message {
            FromNode::Birth { bd_seq, seq, .. } => FromNode::Birth { node: 0, bd_seq, seq },
            FromNode::Data { skip, .. } => FromNode::Data { node: 0, skip },
            FromNode::Death { bd_seq, .. } => FromNode::Death { node: 0, bd_seq },
        })),
        1 => (0u8..3, any::<u8>(), 0u64..2, proptest::option::of(0u64..8))
            .prop_map(|(bd_seq, seq, run, last)| Mixed::Birth { bd_seq, seq, run, last }),
        8 => (skip, 0u64..2, 0u64..12)
            .prop_map(|(skip, run, sequence)| Mixed::Data { skip, run, sequence }),
        1 => (0u8..3).prop_map(|bd_seq| Mixed::Death { bd_seq }),
    ]
}

proptest! {
    #![proptest_config(config())]

    /// With the adapter's node named, the host reads the site exactly as it
    /// does without it, and takes from the adapter exactly the steps a plain
    /// model takes: only while born and in order, only from the latest
    /// birth's run, each above the last taken from that run.
    #[test]
    fn the_host_takes_the_adapters_steps_and_reads_its_sites_as_before(
        messages in proptest::collection::vec(mixed(), 0..MAX_EVENTS * 2),
    ) {
        use governor_sparkplug::host::{Heard as Host, Ignored, Lost, Nodes};
        let group = Id::new("bench").unwrap();
        let adapter = Id::new("argus-input").unwrap();
        let mut nodes = Nodes::with_input(group.clone(), adapter.clone());
        let mut sites_only = Nodes::new(group);
        let birth_of = metrics::Birth { boot_nonce: 77, last_lease_sequence: None, acked: None, stream: 5 };
        let mut site_sending = 0u8;
        let mut sent = 0u64;
        // The model of the adapter: what the host knows of it, the run it
        // was last born as and the last step taken from that run.
        let mut known = Known::Unknown;
        let mut run_model: Option<(u64, Option<u64>)> = None;
        let mut adapter_sending = 0u8;
        let mut taken: Vec<(u64, u64)> = Vec::new();
        for message in &messages {
            if let Mixed::Site(message) = message {
                let (kind, payload) = match *message {
                    FromNode::Birth { bd_seq, seq, .. } => {
                        site_sending = seq.wrapping_add(1);
                        ("NBIRTH", metrics::birth(NOW, bd_seq, seq, &birth_of))
                    }
                    FromNode::Data { skip, .. } => {
                        let seq = site_sending.wrapping_add(skip);
                        site_sending = seq.wrapping_add(1);
                        sent += 1;
                        ("NDATA", metrics::data(NOW, seq, &record(sent)))
                    }
                    FromNode::Death { bd_seq, .. } => ("NDEATH", metrics::death(bd_seq)),
                };
                let topic = format!("spBv1.0/bench/{kind}/site-1");
                let payload = payload.encode();
                prop_assert_eq!(nodes.heard(&topic, &payload), sites_only.heard(&topic, &payload));
                continue;
            }
            let (kind, payload) = match *message {
                Mixed::Birth { bd_seq, seq, run, last } => {
                    adapter_sending = seq.wrapping_add(1);
                    let birth = input::Birth { run_nonce: ADAPTER_RUN + run, last_sequence: last };
                    ("NBIRTH", input::birth(NOW, bd_seq, seq, &birth))
                }
                Mixed::Data { skip, run, sequence } => {
                    let seq = adapter_sending.wrapping_add(skip);
                    adapter_sending = seq.wrapping_add(1);
                    let step = input::Step { run_nonce: ADAPTER_RUN + run, sequence, command: "real-up".into() };
                    ("NDATA", input::data(NOW, seq, &step))
                }
                Mixed::Death { bd_seq } => ("NDEATH", metrics::death(bd_seq)),
                Mixed::Site(_) => unreachable!(),
            };
            let seq = payload.seq.map(|s| s as u8);
            let heard = nodes.heard(&format!("spBv1.0/bench/{kind}/argus-input"), &payload.encode());
            let node = adapter.clone();
            let model = match (message, known) {
                (Mixed::Birth { bd_seq, run, last, .. }, _) => {
                    known = Known::Born { bd_seq: *bd_seq, next_seq: seq.unwrap().wrapping_add(1) };
                    let nonce = ADAPTER_RUN + run;
                    let kept = match run_model {
                        Some((n, l)) if n == nonce => l.max(*last),
                        _ => *last,
                    };
                    run_model = Some((nonce, kept));
                    Host::InputBirth {
                        node,
                        bd_seq: *bd_seq,
                        birth: input::Birth { run_nonce: nonce, last_sequence: *last },
                    }
                }
                (Mixed::Data { run, sequence, .. }, Known::Born { bd_seq, next_seq }) if seq == Some(next_seq) => {
                    known = Known::Born { bd_seq, next_seq: next_seq.wrapping_add(1) };
                    let step = input::Step { run_nonce: ADAPTER_RUN + run, sequence: *sequence, command: "real-up".into() };
                    let (born_run, last) = run_model.expect("born, so a run");
                    if step.run_nonce != born_run {
                        Host::Ignored(Ignored::StepRefused {
                            node,
                            why: input::Ignored::OtherRun { born: born_run, step: step.run_nonce },
                            step,
                        })
                    } else if let Some(last) = last.filter(|last| *sequence <= *last) {
                        Host::Ignored(Ignored::StepRefused {
                            node,
                            why: input::Ignored::NotNew { last, step: *sequence },
                            step,
                        })
                    } else {
                        run_model = Some((born_run, Some(*sequence)));
                        Host::Step { node, step }
                    }
                }
                (Mixed::Data { .. }, Known::Born { next_seq, .. }) => {
                    known = Known::Asked;
                    Host::Rebirth { node, why: Lost::OutOfOrder { expected: next_seq, got: seq.unwrap() } }
                }
                (Mixed::Data { .. }, Known::Unknown) => {
                    known = Known::Asked;
                    Host::Rebirth { node, why: Lost::NotBorn }
                }
                (Mixed::Data { .. }, Known::Asked) => Host::Ignored(Ignored::StillNotBorn(node)),
                (Mixed::Death { bd_seq }, Known::Born { bd_seq: born, .. }) if *bd_seq == born => {
                    known = Known::Unknown;
                    Host::Death { node, bd_seq: *bd_seq }
                }
                (Mixed::Death { bd_seq }, k) => Host::Ignored(Ignored::StaleDeath {
                    node,
                    bd_seq: Some(*bd_seq),
                    born: match k { Known::Born { bd_seq, .. } => Some(bd_seq), _ => None },
                }),
                (Mixed::Site(_), _) => unreachable!(),
            };
            prop_assert_eq!(&heard, &model, "{:?}", message);
            prop_assert_eq!(nodes.is_born(&adapter), matches!(known, Known::Born { .. }));
            // Without the model: while births keep to one run, no step is
            // taken twice and the steps are taken in rising order. (A run
            // born again after another one starts afresh, by design; a real
            // adapter never draws the same run nonce twice.)
            if let Host::InputBirth { birth, .. } = &heard
                && taken.last().is_some_and(|&(run, _)| run != birth.run_nonce)
            {
                taken.clear();
            }
            if let Host::Step { step, .. } = &heard {
                prop_assert!(
                    taken.iter().all(|&(run, sequence)| run != step.run_nonce || sequence < step.sequence),
                    "step {:?} after {:?}", step, taken
                );
                taken.push((step.run_nonce, step.sequence));
            }
        }
    }
}

// ---- The adapter's session ----

const ADAPTER_NCMD: &str = "spBv1.0/bench/NCMD/argus-input";
const ADAPTER_RUN: u64 = 0x0012_3456_789A_BCDE;

#[derive(Clone, Debug)]
enum AdapterStep {
    Connect,
    Connected,
    Lost,
    /// The primary host's STATE, with a timestamp that may go backwards.
    State {
        online: bool,
        timestamp: u64,
    },
    Rebirth,
    /// The filter fires: one of the four commands, or an empty name.
    Fire(Option<&'static str>),
    Shutdown,
    /// A bad payload on the NCMD or STATE topic.
    Junk {
        on_state: bool,
        bytes: Vec<u8>,
    },
}

fn adapter_step() -> impl Strategy<Value = AdapterStep> {
    prop_oneof![
        3 => Just(AdapterStep::Connect),
        3 => Just(AdapterStep::Connected),
        1 => Just(AdapterStep::Lost),
        4 => (any::<bool>(), 0u64..40)
            .prop_map(|(online, timestamp)| AdapterStep::State { online, timestamp }),
        1 => Just(AdapterStep::Rebirth),
        8 => proptest::option::weighted(0.95, proptest::sample::select(&COMMANDS[..]))
            .prop_map(AdapterStep::Fire),
        1 => Just(AdapterStep::Shutdown),
        1 => (any::<bool>(), proptest::collection::vec(any::<u8>(), 0..12))
            .prop_map(|(on_state, bytes)| AdapterStep::Junk { on_state, bytes }),
    ]
}

impl Model {
    /// The adapter's phase after `step`, by the same rules as the site's.
    fn adapter_step(&mut self, step: &AdapterStep) {
        let as_site = match step {
            AdapterStep::Connect => Step::Connect,
            AdapterStep::Connected => Step::Connected,
            AdapterStep::Lost => Step::Lost,
            AdapterStep::Shutdown => Step::Shutdown,
            AdapterStep::State { online, timestamp } => Step::State {
                online: *online,
                timestamp: *timestamp,
            },
            _ => return,
        };
        self.step(&as_site);
    }
}

fn adapter_run(session: &mut adapter::Session, step: &AdapterStep) -> Vec<adapter::Action> {
    let receive = |session: &mut adapter::Session, topic: &str, payload: &[u8]| {
        session.handle(NOW, adapter::Event::Received { topic, payload })
    };
    match step {
        AdapterStep::Connect => session.handle(NOW, adapter::Event::Connect),
        AdapterStep::Connected => session.handle(NOW, adapter::Event::Connected),
        AdapterStep::Lost => session.handle(NOW, adapter::Event::ConnectionLost),
        AdapterStep::Shutdown => session.handle(NOW, adapter::Event::Shutdown),
        AdapterStep::State { online, timestamp } => {
            let state = State {
                online: *online,
                timestamp: *timestamp,
            };
            receive(session, STATE_TOPIC, &state.encode())
        }
        AdapterStep::Rebirth => receive(
            session,
            ADAPTER_NCMD,
            &metrics::rebirth_command(1_764_500_000_000).encode(),
        ),
        AdapterStep::Fire(command) => {
            session.handle(NOW, adapter::Event::Fire(command.unwrap_or("")))
        }
        AdapterStep::Junk { on_state, bytes } => receive(
            session,
            if *on_state { STATE_TOPIC } else { ADAPTER_NCMD },
            bytes,
        ),
    }
}

proptest! {
    #![proptest_config(config())]

    /// The adapter's session beside the site's model of the phases, and
    /// everything it publishes, with the broker's will whenever a connection
    /// drops, handed to the host's `Steps` as a lossless broker would.
    #[test]
    fn the_adapters_session_keeps_sparkplugs_rules_and_the_host_takes_every_step_it_sends(
        primary in any::<bool>(),
        steps in proptest::collection::vec(adapter_step(), 0..MAX_EVENTS),
    ) {
        let config = adapter::Config {
            group: Id::new("bench").unwrap(),
            edge_node: Id::new("argus-input").unwrap(),
            primary_host: primary.then(|| Id::new("host-a").unwrap()),
            run_nonce: ADAPTER_RUN,
        };
        let mut session = adapter::Session::new(config);
        let mut model = Model { primary, phase: Phase::Down, newest_state: None };
        let mut host = input::Steps::new();
        let mut connection = Connection::default();
        // Whether a connection is open, so a drop publishes its will.
        let mut open = false;
        let mut last_will: Option<u64> = None;
        let mut sent: u64 = 0;
        for step in &steps {
            let born_before = model.phase == Phase::Born;
            model.adapter_step(step);
            // A connection that drops, or is replaced, leaves its will.
            if matches!(step, AdapterStep::Lost | AdapterStep::Connect) && open {
                host.death(connection.will.unwrap() as u8);
                open = false;
            }
            let actions = adapter_run(&mut session, step);
            prop_assert_eq!(session.is_born(), model.phase == Phase::Born, "after {:?}", step);

            let mut published_steps = 0;
            for (n, action) in actions.iter().enumerate() {
                match action {
                    adapter::Action::Connect { will } => {
                        let will_bd_seq = bd_seq(&Payload::decode(&will.payload).unwrap());
                        // From 0, each connection's bdSeq one up from the last.
                        prop_assert_eq!(will_bd_seq, last_will.map_or(0, |b| (b + 1) % 256));
                        prop_assert_eq!(kind(&will.topic), Kind::NDeath);
                        prop_assert_eq!((will.qos, will.retain), (QoS::AtLeastOnce, false));
                        last_will = Some(will_bd_seq);
                        connection = Connection { will: Some(will_bd_seq), ..Connection::default() };
                        open = true;
                    }
                    adapter::Action::Publish(message) => {
                        let payload = Payload::decode(&message.payload).unwrap();
                        let kind = kind(&message.topic);
                        if connection.published == 0 {
                            prop_assert_eq!(kind, Kind::NBirth, "first publish on a connection");
                        }
                        connection.published += 1;
                        let qos = if kind == Kind::NDeath { QoS::AtLeastOnce } else { QoS::AtMostOnce };
                        prop_assert_eq!((message.qos, message.retain), (qos, false), "{:?}", kind);
                        match kind {
                            Kind::NBirth => {
                                if primary {
                                    let online_state = matches!(step, AdapterStep::State { online: true, .. });
                                    let rebirth = matches!(step, AdapterStep::Rebirth) && born_before;
                                    prop_assert!(online_state || rebirth, "NBIRTH on {:?}", step);
                                }
                                prop_assert_eq!(Some(bd_seq(&payload)), connection.will);
                                prop_assert_eq!(payload.seq, Some(0));
                                // The run, and the last step sent before it.
                                let birth = input::read_birth(&payload).expect("an NBIRTH the host can read");
                                prop_assert_eq!(birth.run_nonce, ADAPTER_RUN);
                                prop_assert_eq!(birth.last_sequence, (sent > 0).then_some(sent));
                                connection.born = Some(bd_seq(&payload));
                                connection.seq = Some(0);
                                host.birth(bd_seq(&payload) as u8, &birth);
                            }
                            Kind::NData => {
                                let last = connection.seq.expect("NDATA before NBIRTH");
                                prop_assert_eq!(payload.seq, Some((last + 1) % 256));
                                connection.seq = payload.seq;
                                // Each step sent is the next of the run, and
                                // the host takes it, once.
                                let read = input::read_step(&payload).expect("a step the host can read");
                                sent += 1;
                                published_steps += 1;
                                prop_assert_eq!(read.run_nonce, ADAPTER_RUN);
                                prop_assert_eq!(read.sequence, sent);
                                prop_assert_eq!(Some(read.command.as_str()), match step {
                                    AdapterStep::Fire(command) => *command,
                                    _ => None,
                                });
                                prop_assert_eq!(actions.get(n + 1), Some(&adapter::Action::Stepped { sequence: sent }));
                                prop_assert_eq!(host.take(&read), Ok(()));
                                prop_assert!(host.take(&read).is_err(), "taken twice");
                            }
                            Kind::NDeath => {
                                prop_assert!(connection.born.is_some(), "NDEATH without NBIRTH");
                                prop_assert_eq!(Some(bd_seq(&payload)), connection.born);
                                prop_assert_eq!(payload.seq, None);
                                prop_assert_eq!(actions.get(n + 1), Some(&adapter::Action::Disconnect));
                                prop_assert!(host.death(bd_seq(&payload) as u8));
                            }
                            Kind::NCmd => prop_assert!(false, "the node published an NCMD"),
                        }
                    }
                    adapter::Action::Disconnect => open = false,
                    _ => {}
                }
            }
            // A command fired goes out exactly when the node is born and the
            // name is good, and is dropped otherwise, never kept.
            if let AdapterStep::Fire(command) = step {
                let expected = born_before && command.is_some();
                prop_assert_eq!(published_steps, usize::from(expected), "{:?}", step);
                if !expected {
                    prop_assert!(matches!(actions[..], [adapter::Action::Dropped(_)]), "{:?}", actions);
                }
            } else {
                prop_assert_eq!(published_steps, 0, "a step on {:?}", step);
            }
            prop_assert_eq!(session.last_sequence(), (sent > 0).then_some(sent));
            // The host and the node agree on whether it's born.
            prop_assert_eq!(host.is_born(), session.is_born(), "after {:?}", step);
        }
    }
}
