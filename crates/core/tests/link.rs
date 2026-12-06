//! Property tests for the link's session, `governor_core::link`. proptest
//! generates random sequences of time passing and of what the caller reports,
//! fitting or not, and the test plays a caller that wakes exactly at each
//! deadline the session gives. Beside it runs a model that states the rules
//! as plainly as possible, and after every step the test checks:
//!
//! 1. The session's state is the model's: connecting, birth, streaming or
//!    backing off, and events that don't fit change nothing.
//! 2. It connects at once at the start, and after each close no sooner than
//!    the retry time and no later than the retry time plus the jitter.
//! 3. An attempt with no answer is closed exactly at the connect timeout.
//! 4. Records and health reports are asked for only while streaming: the
//!    first send at the birth, then one every send period, never more than a
//!    burst; the first report with the first send, then one every health
//!    period.
//! 5. With an ack timeout, a connection is closed as silent exactly at the
//!    first send period by which records have been out that long with no
//!    acknowledgment making progress, and never otherwise.
//! 6. A failed attempt is logged once per outage, and the end of every
//!    connection that was up is logged.
//! 7. With nothing left to do, the next deadline is in the future, or absent
//!    only in the birth state, where only an event moves the session on.

use std::time::Duration;

use governor_core::link::{Action, Config, Event, Session, State, Why};
use governor_core::time::Instant;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const CASES: u32 = 2_000;
const MAX_STEPS: usize = 200;

#[derive(Clone, Copy, Debug)]
enum Step {
    /// Time passes, by this many milliseconds, the caller waking at each
    /// deadline on the way.
    Wait(u64),
    /// The caller reports something. `through` picks an acknowledgment
    /// relative to the highest record sent.
    Report(Kind),
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Connected,
    Unreachable,
    Born,
    Unborn,
    Sent,
    /// Acknowledges through the highest sent minus this, saturating.
    Acked(u64),
    Closed,
    Failed,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0u64..3_000).prop_map(Step::Wait),
        1 => (0u64..12_000).prop_map(Step::Wait),
        3 => Just(Step::Report(Kind::Connected)),
        1 => Just(Step::Report(Kind::Unreachable)),
        3 => Just(Step::Report(Kind::Born)),
        1 => Just(Step::Report(Kind::Unborn)),
        4 => Just(Step::Report(Kind::Sent)),
        2 => (0u64..3).prop_map(|behind| Step::Report(Kind::Acked(behind))),
        1 => Just(Step::Report(Kind::Closed)),
        1 => Just(Step::Report(Kind::Failed)),
    ]
}

fn config() -> impl Strategy<Value = Config> {
    (any::<bool>(), 0u64..=2_000).prop_map(|(ack, jitter_ms)| Config {
        ack_timeout: ack.then_some(Duration::from_secs(5)),
        max_jitter: Duration::from_millis(jitter_ms),
        ..Config::DEFAULT
    })
}

/// The model's view of the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Model {
    /// Not yet asked to connect.
    Start,
    /// Connecting since then.
    Attempt(Instant),
    /// Connected, born or not, and when the stream started if born.
    Up { born: Option<Instant> },
    /// Backing off since this close.
    Off(Instant),
}

impl Model {
    fn state(self) -> State {
        match self {
            Self::Start | Self::Attempt(_) => State::Connecting,
            Self::Up { born: None } => State::Birth,
            Self::Up { born: Some(_) } => State::Streaming,
            Self::Off(_) => State::BackingOff,
        }
    }
}

struct Run {
    config: Config,
    session: Session,
    model: Model,
    now: Instant,
    /// The highest sequence reported sent, ever.
    sequence: u64,
    /// On this stream: the highest sent and not acknowledged, and since
    /// when the link has waited for an acknowledgment.
    waiting: Option<(u64, Instant)>,
    /// When the last send and report were asked for on this stream.
    last_send: Option<Instant>,
    last_report: Option<Instant>,
    /// Whether this outage has been logged.
    outage_logged: bool,
    /// Set when a send period finds records out too long: the same poll
    /// must close the connection.
    silent_due: bool,
}

impl Run {
    fn new(config: Config, seed: u64) -> Self {
        Self {
            config,
            session: Session::new(config, seed),
            model: Model::Start,
            now: Instant::ZERO,
            sequence: 0,
            waiting: None,
            last_send: None,
            last_report: None,
            outage_logged: false,
            silent_due: false,
        }
    }

    fn close(&mut self, why: Why) {
        self.model = Model::Off(self.now);
        self.waiting = None;
        if !why.was_connected() {
            self.outage_logged = true;
        }
    }

    /// Takes every action due now, checking each against the model.
    fn drain(&mut self) -> Result<(), TestCaseError> {
        while let Some(action) = self.session.poll(self.now) {
            self.check(action)?;
        }
        prop_assert_eq!(self.session.state(), self.model.state());
        match self.session.deadline() {
            None => prop_assert_eq!(
                self.model.state(),
                State::Birth,
                "only the birth waits on an event"
            ),
            Some(deadline) => prop_assert!(
                deadline > self.now,
                "a deadline {:?} not after now {:?}",
                deadline,
                self.now
            ),
        }
        Ok(())
    }

    fn check(&mut self, action: Action) -> Result<(), TestCaseError> {
        let now = self.now;
        let c = self.config;
        match action {
            Action::Connect => {
                match self.model {
                    Model::Start => prop_assert_eq!(now, Instant::ZERO, "connects at once"),
                    Model::Off(closed) => {
                        let off = now.saturating_duration_since(closed);
                        prop_assert!(off >= c.retry, "connected again after {:?}", off);
                        prop_assert!(
                            off <= c.retry + c.max_jitter,
                            "connected again only after {:?}",
                            off
                        );
                    }
                    other => prop_assert!(false, "Connect while {:?}", other),
                }
                self.model = Model::Attempt(now);
            }
            Action::SendBirth => {
                prop_assert_eq!(self.model, Model::Up { born: None });
            }
            Action::Send { max } => {
                let Model::Up { born: Some(born) } = self.model else {
                    return Err(TestCaseError::fail(format!("Send while {:?}", self.model)));
                };
                prop_assert_eq!(max, c.send_burst);
                match self.last_send {
                    None => prop_assert_eq!(now, born, "the first send goes with the birth"),
                    Some(last) => {
                        prop_assert_eq!(now.saturating_duration_since(last), c.send_period)
                    }
                }
                self.last_send = Some(now);
            }
            Action::Report => {
                let Model::Up { born: Some(born) } = self.model else {
                    return Err(TestCaseError::fail(format!(
                        "Report while {:?}",
                        self.model
                    )));
                };
                prop_assert_eq!(self.last_send, Some(now), "a report follows a send");
                match self.last_report {
                    None => {
                        prop_assert_eq!(now, born, "the first report goes with the first sends")
                    }
                    Some(last) => {
                        prop_assert_eq!(now.saturating_duration_since(last), c.health_period)
                    }
                }
                self.last_report = Some(now);
            }
            Action::Close { why, log } => {
                match (why, self.model) {
                    (Why::ConnectTimedOut, Model::Attempt(started)) => {
                        prop_assert_eq!(now, started.saturating_add(c.connect_timeout));
                    }
                    (Why::Silent, Model::Up { born: Some(_) }) => {
                        let timeout = c.ack_timeout.expect("silent only with an ack timeout");
                        prop_assert_eq!(self.last_send, Some(now), "checked after a send");
                        let (_, since) = self.waiting.expect("silent with records out");
                        prop_assert!(now.saturating_duration_since(since) >= timeout);
                    }
                    (Why::Unreachable, Model::Attempt(_))
                    | (Why::Closed | Why::Failed, Model::Up { .. }) => {}
                    other => prop_assert!(false, "unexpected close {:?}", other),
                }
                let expected = why.was_connected() || !self.outage_logged;
                prop_assert_eq!(log, expected, "logging {:?}", why);
                self.close(why);
            }
        }
        // Rule 5's other half: a send period that ends with records out too
        // long must have closed.
        if let (Action::Send { .. }, Some(timeout), Some((_, since))) =
            (action, c.ack_timeout, self.waiting)
            && now.saturating_duration_since(since) >= timeout
        {
            // The close comes after the send (and any report) in the same
            // poll; `run` checks it once the drain is over.
            self.silent_due = true;
        }
        Ok(())
    }
}

fn run(config: Config, seed: u64, steps: Vec<Step>) -> Result<(), TestCaseError> {
    let mut run = Run::new(config, seed);
    run.drain()?;
    for step in steps {
        match step {
            Step::Wait(ms) => {
                let target = run.now.saturating_add(Duration::from_millis(ms));
                loop {
                    let next = run.session.deadline().filter(|d| *d <= target);
                    let Some(next) = next else { break };
                    run.now = next;
                    run.silent_due = false;
                    run.drain()?;
                    if run.silent_due {
                        prop_assert!(
                            matches!(run.model, Model::Off(closed) if closed == run.now),
                            "records out too long, and the connection wasn't closed"
                        );
                    }
                }
                run.now = target;
                run.drain()?;
            }
            Step::Report(kind) => {
                let now = run.now;
                let event = match kind {
                    Kind::Connected => Event::Connected,
                    Kind::Unreachable => Event::Unreachable,
                    Kind::Born => Event::Born,
                    Kind::Unborn => Event::Unborn,
                    Kind::Sent => {
                        run.sequence += 1;
                        Event::Sent {
                            sequence: run.sequence,
                        }
                    }
                    Kind::Acked(behind) => Event::Acked {
                        through: run.sequence.saturating_sub(behind),
                    },
                    Kind::Closed => Event::Closed,
                    Kind::Failed => Event::Failed,
                };
                // What the model makes of it.
                match (run.model, event) {
                    (Model::Attempt(_), Event::Connected) => {
                        run.model = Model::Up { born: None };
                        run.outage_logged = false;
                    }
                    (Model::Attempt(_), Event::Unreachable) => {}
                    (Model::Up { born: None }, Event::Born) => {
                        run.model = Model::Up { born: Some(now) };
                        run.waiting = None;
                        run.last_send = None;
                        run.last_report = None;
                    }
                    (Model::Up { born: Some(_) }, Event::Unborn) => {
                        run.model = Model::Up { born: None };
                    }
                    (Model::Up { born: Some(_) }, Event::Sent { sequence }) => {
                        if run.waiting.is_none() {
                            run.waiting = Some((sequence, now));
                        } else if let Some((sent, since)) = run.waiting {
                            run.waiting = Some((sent.max(sequence), since));
                        }
                    }
                    (Model::Up { born: Some(_) }, Event::Acked { through }) => {
                        if let Some((sent, _)) = run.waiting {
                            run.waiting = if through >= sent {
                                None
                            } else {
                                Some((sent, now))
                            };
                        }
                    }
                    (Model::Up { .. }, Event::Closed | Event::Failed) => {}
                    // Anything else doesn't fit, and changes nothing.
                    _ => {
                        let before = run.session.state();
                        run.session.handle(now, event);
                        prop_assert_eq!(
                            run.session.state(),
                            before,
                            "{:?} changed the state",
                            event
                        );
                        run.drain()?;
                        continue;
                    }
                }
                run.session.handle(now, event);
                run.drain()?;
            }
        }
    }
    Ok(())
}

fn proptest_config() -> ProptestConfig {
    ProptestConfig {
        cases: CASES,
        failure_persistence: Some(Box::new(FileFailurePersistence::SourceParallel(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(proptest_config())]

    #[test]
    fn the_link_keeps_its_timings(
        config in config(),
        seed in any::<u64>(),
        steps in prop::collection::vec(step(), 0..MAX_STEPS),
    ) {
        run(config, seed, steps)?;
    }
}
