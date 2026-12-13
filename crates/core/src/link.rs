//! The link to the primary host, as a state machine with no I/O: connecting,
//! the birth, streaming and backing off, with the link's timeouts.
//!
//! The caller does the talking. It takes the next action with
//! [`Session::poll`], does it, and reports what happened with
//! [`Session::handle`]. When `poll` has nothing to do, [`Session::deadline`]
//! says when to call it again if nothing happens first. Time is passed in,
//! and so is the randomness for the backoff's jitter, as a seed, so the same
//! rules run in the gateway, on the node and in tests on a made-up clock.
//!
//! | State | Leaves on | Next state |
//! | --- | --- | --- |
//! | Connecting | [`Event::Connected`] | Birth |
//! | | [`Event::Unreachable`], or the connect timeout | BackingOff |
//! | Birth | [`Event::Born`] | Streaming |
//! | | [`Event::Closed`] or [`Event::Failed`] | BackingOff |
//! | Streaming | [`Event::Unborn`] | Birth |
//! | | [`Event::Closed`], [`Event::Failed`], or the ack timeout | BackingOff |
//! | BackingOff | the retry time plus up to the jitter | Connecting |
//!
//! While streaming, every send period it asks for up to a burst of records
//! ([`Action::Send`]), then a health report if one is due ([`Action::Report`]):
//! the first with the first sends, then one every health period. With an ack
//! timeout set, records out and nothing acknowledged for that long end the
//! connection, and each acknowledgment that leaves records out starts the
//! wait afresh. A failed attempt to connect is logged once per outage; the
//! end of a connection that was up is always logged.
//!
//! What the records are, where they're kept and how they're written is the
//! caller's: the session only counts sequence numbers.

use core::time::Duration;

use crate::time::Instant;

/// The link's timings. [`Config::DEFAULT`] holds the ones the gateway's
/// README gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// How long connecting may take.
    pub connect_timeout: Duration,
    /// How long one write may take. The caller times each write with it and
    /// reports [`Event::Failed`] for one that takes longer, since only the
    /// caller can stop a write that's under way.
    pub write_timeout: Duration,
    /// How long to wait after a connection ends or an attempt fails, before
    /// the jitter.
    pub retry: Duration,
    /// The most jitter added to `retry`, so sites that lost the host together
    /// don't all come back at the same instant.
    pub max_jitter: Duration,
    /// How often records go up while streaming.
    pub send_period: Duration,
    /// The most records each time.
    pub send_burst: u16,
    /// How often a health report goes up while streaming, after the first.
    /// Health is for a person watching the fleet, and a lapse already shows
    /// within a second in each record's lease setpoints, so every 10 s keeps
    /// it to a few bytes a second.
    pub health_period: Duration,
    /// How long the host may leave records unacknowledged before the
    /// connection counts as dead, or `None` where something else notices a
    /// dead host (Sparkplug's STATE).
    pub ack_timeout: Option<Duration>,
}

impl Config {
    pub const DEFAULT: Self = Self {
        connect_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
        retry: Duration::from_secs(1),
        max_jitter: Duration::from_secs(1),
        send_period: Duration::from_millis(100),
        send_burst: 50,
        health_period: Duration::from_secs(10),
        ack_timeout: Some(Duration::from_secs(5)),
    };
}

/// Where the session stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Waiting to connect, or connecting.
    Connecting,
    /// Connected, before the birth has gone out (or, over Sparkplug, before
    /// the node is born).
    Birth,
    /// Records and health reports go up.
    Streaming,
    /// Waiting to try again.
    BackingOff,
}

/// What the caller reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The connection is up.
    Connected,
    /// The attempt to connect failed.
    Unreachable,
    /// The birth went out (over Sparkplug: the node is born).
    Born,
    /// Over Sparkplug: the node isn't born any more, though the connection
    /// is still up.
    Unborn,
    /// A record went up.
    Sent { sequence: u64 },
    /// The host acknowledged every record through `through`.
    Acked { through: u64 },
    /// The far end closed the connection.
    Closed,
    /// A read or a write failed, or a write took longer than the write
    /// timeout.
    Failed,
}

/// What the session asks the caller to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Connect, within [`Session::deadline`].
    Connect,
    /// Send the birth, then report [`Event::Born`]. Over Sparkplug the
    /// session there sends it, and this asks for nothing.
    SendBirth,
    /// Send up to `max` records, oldest first, reporting each.
    Send { max: u16 },
    /// Send a health report.
    Report,
    /// End the connection, if there is one. `log` says whether to log it:
    /// always for a connection that was up, and once per outage for attempts
    /// that never got that far.
    Close { why: Why, log: bool },
}

/// Why a connection ended, or an attempt failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The attempt to connect failed.
    Unreachable,
    /// No connection within the connect timeout.
    ConnectTimedOut,
    /// The far end closed the connection.
    Closed,
    /// A read or a write failed, or a write took too long.
    Failed,
    /// Records were out and nothing acknowledged them within the ack timeout.
    Silent,
}

impl Why {
    /// Whether the connection had been up.
    pub fn was_connected(self) -> bool {
        !matches!(self, Self::Unreachable | Self::ConnectTimedOut)
    }
}

/// Where a send period stands: the records go first, then the health report,
/// then the ack timeout is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tick {
    Waiting,
    Health,
    Ack,
}

/// The link's session. See the module's documentation.
#[derive(Clone, Debug)]
pub struct Session {
    config: Config,
    state: State,
    /// An action decided by an event, for the next poll.
    pending: Option<Action>,
    /// Connecting: when the attempt started, once `Connect` has been taken.
    attempt: Option<Instant>,
    /// Backing off: until when.
    until: Instant,
    /// Whether this outage has been logged.
    outage_logged: bool,
    /// Streaming: when the next send period starts, where this one stands,
    /// and when the next health report is due.
    next_send: Instant,
    tick: Tick,
    health_due: Instant,
    /// The highest record sent and not yet acknowledged, and since when the
    /// link has waited for an acknowledgment without one arriving.
    waiting: Option<(u64, Instant)>,
    /// xorshift64's state, for the jitter. Never 0.
    rng: u64,
}

impl Session {
    /// A session that connects at the first poll. `seed` is the randomness
    /// for the jitter: any value, from the caller's random source.
    pub fn new(config: Config, seed: u64) -> Self {
        Self {
            config,
            state: State::Connecting,
            pending: None,
            attempt: None,
            until: Instant::ZERO,
            outage_logged: false,
            next_send: Instant::ZERO,
            tick: Tick::Waiting,
            health_due: Instant::ZERO,
            waiting: None,
            // A splitmix step, so a seed of 0 or a small one still starts
            // the generator somewhere useful, and never at 0.
            rng: splitmix(seed) | 1,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// The next thing to do at `now`, or `None` until an event arrives or
    /// [`deadline`](Self::deadline) passes.
    pub fn poll(&mut self, now: Instant) -> Option<Action> {
        if let Some(action) = self.pending.take() {
            return Some(action);
        }
        match self.state {
            State::Connecting => match self.attempt {
                None => {
                    self.attempt = Some(now);
                    Some(Action::Connect)
                }
                Some(started) if now >= started.saturating_add(self.config.connect_timeout) => {
                    Some(self.close(now, Why::ConnectTimedOut))
                }
                Some(_) => None,
            },
            State::Birth => None,
            State::Streaming => self.poll_streaming(now),
            State::BackingOff if now >= self.until => {
                self.state = State::Connecting;
                self.attempt = Some(now);
                Some(Action::Connect)
            }
            State::BackingOff => None,
        }
    }

    fn poll_streaming(&mut self, now: Instant) -> Option<Action> {
        loop {
            match self.tick {
                Tick::Waiting if now >= self.next_send => {
                    self.tick = Tick::Health;
                    self.next_send = now.saturating_add(self.config.send_period);
                    return Some(Action::Send {
                        max: self.config.send_burst,
                    });
                }
                Tick::Waiting => return None,
                Tick::Health => {
                    self.tick = Tick::Ack;
                    if now >= self.health_due {
                        self.health_due = now.saturating_add(self.config.health_period);
                        return Some(Action::Report);
                    }
                }
                Tick::Ack => {
                    self.tick = Tick::Waiting;
                    if let (Some(timeout), Some((_, since))) =
                        (self.config.ack_timeout, self.waiting)
                        && now >= since.saturating_add(timeout)
                    {
                        return Some(self.close(now, Why::Silent));
                    }
                }
            }
        }
    }

    /// When to poll again if no event arrives first, or `None` if only an
    /// event can move the session on. Only meaningful once `poll` has
    /// returned `None`.
    pub fn deadline(&self) -> Option<Instant> {
        if self.pending.is_some() {
            return Some(Instant::ZERO);
        }
        match self.state {
            State::Connecting => Some(match self.attempt {
                Some(started) => started.saturating_add(self.config.connect_timeout),
                None => Instant::ZERO,
            }),
            State::Birth => None,
            State::Streaming => Some(match self.tick {
                Tick::Waiting => self.next_send,
                Tick::Health | Tick::Ack => Instant::ZERO,
            }),
            State::BackingOff => Some(self.until),
        }
    }

    /// Takes what the caller reports. An event that doesn't fit the state
    /// (a record sent while connecting, say) changes nothing.
    pub fn handle(&mut self, now: Instant, event: Event) {
        match (self.state, event) {
            (State::Connecting, Event::Connected) if self.attempt.is_some() => {
                self.state = State::Birth;
                self.outage_logged = false;
                self.pending = Some(Action::SendBirth);
            }
            (State::Connecting, Event::Unreachable) if self.attempt.is_some() => {
                self.pending = Some(self.close(now, Why::Unreachable));
            }
            (State::Birth, Event::Born) => {
                self.state = State::Streaming;
                self.pending = None;
                self.tick = Tick::Waiting;
                self.next_send = now;
                self.health_due = now;
                self.waiting = None;
            }
            (State::Streaming, Event::Unborn) => {
                self.state = State::Birth;
            }
            (State::Streaming, Event::Sent { sequence }) => {
                let since = self.waiting.map_or(now, |(_, since)| since);
                let highest = self
                    .waiting
                    .map_or(sequence, |(sent, _)| sent.max(sequence));
                self.waiting = Some((highest, since));
            }
            (State::Streaming, Event::Acked { through }) => {
                // An acknowledgment that covers everything out ends the
                // wait; one that leaves records out starts it afresh.
                self.waiting = match self.waiting {
                    Some((sent, _)) if through < sent => Some((sent, now)),
                    _ => None,
                };
            }
            (State::Birth | State::Streaming, Event::Closed) => {
                self.pending = Some(self.close(now, Why::Closed));
            }
            (State::Birth | State::Streaming, Event::Failed) => {
                self.pending = Some(self.close(now, Why::Failed));
            }
            _ => {}
        }
    }

    /// Ends the connection or the attempt, and backs off.
    fn close(&mut self, now: Instant, why: Why) -> Action {
        let log = if why.was_connected() {
            true
        } else {
            !core::mem::replace(&mut self.outage_logged, true)
        };
        self.state = State::BackingOff;
        self.attempt = None;
        self.until = now
            .saturating_add(self.config.retry)
            .saturating_add(self.jitter());
        Action::Close { why, log }
    }

    /// Up to `max_jitter`, at random.
    fn jitter(&mut self) -> Duration {
        // xorshift64 (Marsaglia, 2003).
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let max_us = u64::try_from(self.config.max_jitter.as_micros()).unwrap_or(u64::MAX);
        if max_us == 0 {
            return Duration::ZERO;
        }
        Duration::from_micros(self.rng % max_us)
    }
}

/// One step of splitmix64, to spread a seed's bits.
fn splitmix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn at(ms: u64) -> Instant {
        Instant::from_millis(ms)
    }

    /// A session that has connected and sent its birth at `now`.
    fn streaming(now: Instant) -> Session {
        let mut session = Session::new(Config::DEFAULT, 1);
        assert_eq!(session.poll(now), Some(Action::Connect));
        session.handle(now, Event::Connected);
        assert_eq!(session.poll(now), Some(Action::SendBirth));
        session.handle(now, Event::Born);
        session
    }

    /// Every action due at `now`, in order.
    fn drain(session: &mut Session, now: Instant) -> Vec<Action> {
        core::iter::from_fn(|| session.poll(now)).collect()
    }

    #[test]
    fn it_connects_at_once_then_sends_the_birth() {
        let mut session = Session::new(Config::DEFAULT, 0);
        assert_eq!(session.state(), State::Connecting);
        assert_eq!(session.poll(at(0)), Some(Action::Connect));
        assert_eq!(session.poll(at(0)), None);
        assert_eq!(session.deadline(), Some(at(2_000)));
        session.handle(at(500), Event::Connected);
        assert_eq!(session.state(), State::Birth);
        assert_eq!(session.poll(at(500)), Some(Action::SendBirth));
        assert_eq!(session.deadline(), None, "the birth waits on its write");
        session.handle(at(510), Event::Born);
        assert_eq!(session.state(), State::Streaming);
    }

    #[test]
    fn connecting_times_out_at_2_s_and_backs_off_1_to_2_s() {
        let mut session = Session::new(Config::DEFAULT, 7);
        session.poll(at(0));
        assert_eq!(session.poll(at(1_999)), None);
        assert_eq!(
            session.poll(at(2_000)),
            Some(Action::Close {
                why: Why::ConnectTimedOut,
                log: true
            })
        );
        assert_eq!(session.state(), State::BackingOff);
        let until = session.deadline().unwrap();
        assert!(until >= at(3_000) && until < at(4_000), "{until:?}");
        assert_eq!(session.poll(until), Some(Action::Connect));
    }

    #[test]
    fn an_outage_is_logged_once_until_a_connection_works() {
        let mut session = Session::new(Config::DEFAULT, 3);
        let mut now = at(0);
        let mut logged = Vec::new();
        for _ in 0..3 {
            assert_eq!(session.poll(now), Some(Action::Connect));
            session.handle(now, Event::Unreachable);
            match session.poll(now) {
                Some(Action::Close {
                    why: Why::Unreachable,
                    log,
                }) => logged.push(log),
                other => panic!("{other:?}"),
            }
            now = session.deadline().unwrap();
        }
        assert_eq!(logged, [true, false, false]);
        // A connection that works ends the outage; its end is logged, and so
        // is the next failed attempt.
        session.poll(now);
        session.handle(now, Event::Connected);
        session.poll(now);
        session.handle(now, Event::Closed);
        assert_eq!(
            session.poll(now),
            Some(Action::Close {
                why: Why::Closed,
                log: true
            })
        );
        now = session.deadline().unwrap();
        session.poll(now);
        session.handle(now, Event::Unreachable);
        assert_eq!(
            session.poll(now),
            Some(Action::Close {
                why: Why::Unreachable,
                log: true
            })
        );
    }

    #[test]
    fn streaming_sends_every_100_ms_and_reports_health_with_the_first_then_every_10_s() {
        let mut session = streaming(at(1_000));
        assert_eq!(
            drain(&mut session, at(1_000)),
            [Action::Send { max: 50 }, Action::Report]
        );
        assert_eq!(session.deadline(), Some(at(1_100)));
        assert_eq!(drain(&mut session, at(1_099)), []);
        assert_eq!(drain(&mut session, at(1_100)), [Action::Send { max: 50 }]);
        let mut now = at(1_100);
        let mut reports = Vec::new();
        while now < at(21_000) {
            now = session.deadline().unwrap();
            if drain(&mut session, now).contains(&Action::Report) {
                reports.push(now);
            }
        }
        assert_eq!(reports, [at(11_000), at(21_000)]);
    }

    #[test]
    fn a_silent_host_is_given_up_on_after_5_s() {
        let mut session = streaming(at(0));
        drain(&mut session, at(0));
        session.handle(at(0), Event::Sent { sequence: 1 });
        let now = loop {
            let now = session.deadline().unwrap();
            let actions = drain(&mut session, now);
            if let Some(Action::Close { why, log }) = actions.last() {
                assert_eq!((*why, *log), (Why::Silent, true));
                break now;
            }
        };
        assert_eq!(now, at(5_000));
        assert_eq!(session.state(), State::BackingOff);
    }

    #[test]
    fn an_ack_that_leaves_records_out_starts_the_wait_afresh() {
        let mut session = streaming(at(0));
        drain(&mut session, at(0));
        session.handle(at(0), Event::Sent { sequence: 1 });
        session.handle(at(0), Event::Sent { sequence: 2 });
        session.handle(at(4_000), Event::Acked { through: 1 });
        assert!(
            !drain(&mut session, at(8_900))
                .iter()
                .any(|a| matches!(a, Action::Close { .. }))
        );
        let actions = drain(&mut session, at(9_000));
        assert!(
            matches!(
                actions.last(),
                Some(Action::Close {
                    why: Why::Silent,
                    ..
                })
            ),
            "{actions:?}"
        );
    }

    #[test]
    fn with_everything_acknowledged_nothing_is_waited_for() {
        let mut session = streaming(at(0));
        drain(&mut session, at(0));
        session.handle(at(0), Event::Sent { sequence: 1 });
        session.handle(at(100), Event::Acked { through: 1 });
        let mut now = at(100);
        while now < at(60_000) {
            now = session.deadline().unwrap();
            assert!(
                !drain(&mut session, now)
                    .iter()
                    .any(|a| matches!(a, Action::Close { .. }))
            );
        }
    }

    #[test]
    fn without_an_ack_timeout_records_can_wait_forever() {
        let mut session = Session::new(
            Config {
                ack_timeout: None,
                ..Config::DEFAULT
            },
            1,
        );
        session.poll(at(0));
        session.handle(at(0), Event::Connected);
        session.poll(at(0));
        session.handle(at(0), Event::Born);
        drain(&mut session, at(0));
        session.handle(at(0), Event::Sent { sequence: 1 });
        assert_eq!(
            drain(&mut session, at(3_600_000)),
            [Action::Send { max: 50 }, Action::Report]
        );
        assert_eq!(session.state(), State::Streaming);
    }

    #[test]
    fn a_closed_or_failed_connection_backs_off_and_says_why() {
        for (event, why) in [(Event::Closed, Why::Closed), (Event::Failed, Why::Failed)] {
            let mut session = streaming(at(0));
            session.handle(at(50), event);
            assert_eq!(session.poll(at(50)), Some(Action::Close { why, log: true }));
            assert_eq!(session.state(), State::BackingOff);
            assert!(why.was_connected());
        }
        // During the birth, too.
        let mut session = Session::new(Config::DEFAULT, 1);
        session.poll(at(0));
        session.handle(at(0), Event::Connected);
        session.handle(at(0), Event::Failed);
        assert_eq!(
            session.poll(at(0)),
            Some(Action::Close {
                why: Why::Failed,
                log: true
            }),
            "the birth isn't asked for once its connection has failed"
        );
    }

    #[test]
    fn an_unborn_node_stops_streaming_and_a_new_birth_reports_health_at_once() {
        let mut session = streaming(at(0));
        drain(&mut session, at(0));
        session.handle(at(300), Event::Unborn);
        assert_eq!(session.state(), State::Birth);
        assert_eq!(drain(&mut session, at(5_000)), []);
        session.handle(at(5_000), Event::Born);
        assert_eq!(
            drain(&mut session, at(5_000)),
            [Action::Send { max: 50 }, Action::Report]
        );
    }

    #[test]
    fn events_out_of_place_change_nothing() {
        let mut session = Session::new(Config::DEFAULT, 1);
        let before = session.clone();
        for event in [
            Event::Connected,
            Event::Unreachable,
            Event::Born,
            Event::Unborn,
            Event::Sent { sequence: 1 },
            Event::Acked { through: 1 },
            Event::Closed,
            Event::Failed,
        ] {
            session.handle(at(0), event);
        }
        // Nothing was asked for yet, so nothing was going on to report.
        assert_eq!(session.state(), before.state());
        assert_eq!(session.poll(at(0)), Some(Action::Connect));
    }

    #[test]
    fn the_jitter_stays_under_its_maximum_and_varies() {
        let mut session = Session::new(Config::DEFAULT, 42);
        let draws: Vec<Duration> = (0..1_000).map(|_| session.jitter()).collect();
        assert!(draws.iter().all(|d| *d < Duration::from_secs(1)));
        assert!(draws.iter().any(|d| *d < Duration::from_millis(100)));
        assert!(draws.iter().any(|d| *d > Duration::from_millis(900)));
    }
}
