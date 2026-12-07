//! The link to the primary host: connect, send the birth, hand leases to the
//! control loop with the time each arrived, send telemetry and take
//! acknowledgments, and connect again whenever the link drops or the host
//! stops answering.
//!
//! `governor_core::link` decides when to do each of these, and when a
//! connection is over; this module does the I/O it asks for.

use std::io;
use std::time::Duration;

use governor_core::lease::{BootNonce, IssuerId, Lease};
use governor_core::link::{self, Action, Event, Why};
use governor_core::units::{Vars, Watts};
use governor_uplink::{FromHost, FromSite, Receiver, Sample};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{timeout, timeout_at};
use tracing::{info, warn};

use crate::clock::Clock;
use crate::health::Meter;
use crate::telemetry::Telemetry;

/// The link's timings, as the README gives them.
pub const CONFIG: link::Config = link::Config::DEFAULT;

/// How long one write may take.
const SEND_TIMEOUT: Duration = CONFIG.write_timeout;

/// How long the host may leave records unacknowledged before the link counts
/// as dead. A host that has hung keeps the connection open, so only its
/// silence gives it away.
#[cfg(test)]
pub const ACK_TIMEOUT: Duration = match CONFIG.ack_timeout {
    Some(timeout) => timeout,
    None => Duration::ZERO,
};

/// How often the link sends, and the most records each time: at most 500 a
/// second, so a backlog after an outage doesn't flood the host.
#[cfg(test)]
pub const SEND_PERIOD: Duration = CONFIG.send_period;

/// A lease, and when the link received it. Its duration counts from then,
/// however long the control loop takes to get to it.
#[derive(Clone, Copy, Debug)]
pub struct Received {
    pub lease: Lease,
    pub at: governor_core::time::Instant,
}

pub struct Link {
    pub upstream: String,
    pub site: String,
    pub boot_nonce: BootNonce,
    /// The control loop's clock, to stamp each lease as it arrives, and the
    /// clock the session's timeouts count on.
    pub clock: Clock,
    /// The session's rules: when to connect, send and give up.
    pub rules: link::Session,
    /// The last lease sequence the controller accepted, for each birth.
    pub last_sequence: watch::Receiver<Option<u32>>,
    pub leases: mpsc::Sender<Received>,
    pub samples: mpsc::Receiver<Sample>,
    /// For the health reports: the lease from the control loop, and the
    /// replay rate.
    pub health: Meter,
}

impl Link {
    /// Keeps the link up for as long as the gateway runs, and the telemetry
    /// with it. Each outage is logged once, not once per attempt.
    pub async fn run(mut self, mut telemetry: Telemetry) {
        loop {
            match self.rules.poll(self.clock.now()) {
                Some(Action::Connect) => {
                    let deadline = self.rules.deadline().expect("connecting has a deadline");
                    let connect = TcpStream::connect(&self.upstream);
                    match timeout_at(tokio_deadline(&self.clock, deadline), connect).await {
                        Ok(Ok(stream)) => {
                            let (read, write) = stream.into_split();
                            match self.session(read, write, &mut telemetry).await {
                                Ok(()) => warn!("the host closed the link"),
                                Err(e) => warn!("lost the link: {e}"),
                            }
                            self.health.dropped();
                            telemetry.reconnected();
                        }
                        Ok(Err(e)) => {
                            let now = self.clock.now();
                            self.rules.handle(now, Event::Unreachable);
                            if let Some(Action::Close { log: true, .. }) = self.rules.poll(now) {
                                warn!(upstream = %self.upstream, "can't reach the host, trying every second or two: {e}");
                            }
                        }
                        Err(_) => {
                            let now = self.clock.now().max(deadline);
                            if let Some(Action::Close { log: true, .. }) = self.rules.poll(now) {
                                warn!(upstream = %self.upstream, "can't reach the host: connecting timed out");
                            }
                        }
                    }
                }
                // Only a connection asks for the rest, and `session` takes them.
                Some(_) => {}
                None => {
                    // Backing off: wait before trying again, still keeping
                    // every sample.
                    let deadline = self.rules.deadline();
                    tokio::select! {
                        biased;
                        _ = sleep_until(&self.clock, deadline) => {}
                        sample = self.samples.recv() => match sample {
                            Some(sample) => {
                                telemetry.record(sample);
                                settle().await;
                            }
                            None => return,
                        },
                    }
                }
            }
        }
    }

    /// One connection, from the birth until it drops or the host goes quiet:
    /// `Ok` if the host closed it or the gateway is stopping, and why
    /// otherwise.
    async fn session<R, W>(
        &mut self,
        read: R,
        mut write: W,
        telemetry: &mut Telemetry,
    ) -> io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        self.rules.handle(self.clock.now(), Event::Connected);
        // The telemetry stream's ID, for the birth, each record and each ack.
        let stream = telemetry.stream();
        let mut receiver = Receiver::new(BufReader::new(read));
        loop {
            // Everything the rules ask for now, in order.
            while let Some(action) = self.rules.poll(self.clock.now()) {
                match action {
                    Action::SendBirth => {
                        let birth = FromSite::Birth {
                            site: self.site.clone(),
                            boot_nonce: self.boot_nonce.0,
                            last_lease_sequence: *self.last_sequence.borrow(),
                            stream,
                            lost: telemetry.lost(),
                        };
                        if let Err(e) = send_within(&mut write, &birth).await {
                            return self.end(Event::Failed, Err(e));
                        }
                        info!(
                            upstream = %self.upstream,
                            unacknowledged = telemetry.pending(),
                            "connected, birth sent"
                        );
                        self.rules.handle(self.clock.now(), Event::Born);
                        self.health.connected();
                    }
                    Action::Send { max } => {
                        for _ in 0..max {
                            let Some(out) = telemetry.next_to_send() else {
                                break;
                            };
                            let record = FromSite::Telemetry {
                                stream,
                                sequence: out.record.sequence,
                                replay: out.replay,
                                lost: telemetry.lost(),
                                sample: out.record.payload,
                            };
                            if let Err(e) = send_within(&mut write, &record).await {
                                return self.end(Event::Failed, Err(e));
                            }
                            if out.replay {
                                self.health.replayed();
                            }
                            let sequence = out.record.sequence;
                            self.rules
                                .handle(self.clock.now(), Event::Sent { sequence });
                        }
                    }
                    Action::Report => {
                        let report = FromSite::Health(self.health.report(telemetry));
                        if let Err(e) = send_within(&mut write, &report).await {
                            return self.end(Event::Failed, Err(e));
                        }
                    }
                    Action::Close { why, .. } => return Err(close_error(why)),
                    Action::Connect => {}
                }
            }
            let deadline = self.rules.deadline();
            tokio::select! {
                // The host first, then sends, then new samples: when the
                // store is slow, it's telemetry that waits, not leases.
                biased;
                message = receiver.next::<FromHost>() => match message {
                    Ok(Some(FromHost::Lease { issuer, boot_nonce, sequence, setpoint_w, setpoint_var, duration_ms })) => {
                        // Stamped here, as it comes off the wire, and not when
                        // the control loop takes it from the channel: a loop
                        // that runs late mustn't stretch the lease.
                        let at = self.clock.now();
                        let lease = Lease {
                            issuer: IssuerId(issuer),
                            boot_nonce: BootNonce(boot_nonce),
                            sequence,
                            setpoint: Watts(setpoint_w),
                            reactive: Vars(setpoint_var),
                            duration: Duration::from_millis(duration_ms.into()),
                        };
                        if self.leases.send(Received { lease, at }).await.is_err() {
                            return self.end(Event::Closed, Ok(()));
                        }
                    }
                    Ok(Some(FromHost::Ack { stream: acked, through })) if acked == stream => {
                        telemetry.ack(through);
                        self.health.acked();
                        settle().await;
                        self.rules.handle(self.clock.now(), Event::Acked { through });
                    }
                    Ok(Some(FromHost::Ack { stream: other, .. })) => {
                        warn!(stream = other, "skipped an acknowledgment for another stream");
                    }
                    Ok(None) => return self.end(Event::Closed, Ok(())),
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        warn!("skipped a line from the host: {e}");
                    }
                    Err(e) => return self.end(Event::Failed, Err(e)),
                },
                _ = sleep_until(&self.clock, deadline) => {}
                sample = self.samples.recv() => match sample {
                    Some(sample) => {
                        telemetry.record(sample);
                        settle().await;
                    }
                    // The control loop has stopped.
                    None => return self.end(Event::Closed, Ok(())),
                },
            }
        }
    }

    /// Tells the rules the connection is over, takes the close they answer
    /// with, so the next poll backs off, and returns `result`.
    fn end(&mut self, event: Event, result: io::Result<()>) -> io::Result<()> {
        let now = self.clock.now();
        self.rules.handle(now, event);
        let _ = self.rules.poll(now);
        result
    }
}

/// What a close the rules decided on says in the log.
fn close_error(why: Why) -> io::Error {
    match why {
        Why::Silent => io::Error::new(
            io::ErrorKind::TimedOut,
            "the host acknowledged nothing for 5 s",
        ),
        other => io::Error::other(format!("{other:?}")),
    }
}

/// Called after each write to the store. A write blocks this thread until it's
/// on disk, and while it does, the runtime can't look at the socket or the
/// timers. Yielding lets it catch up before the next branch is chosen.
/// Without it, a slow disk with a sample always waiting kept the link storing
/// samples and never reading a lease: the runtime only looks for new I/O
/// when the task runs out of ready work, and with a sample ready after every
/// write, it never did.
pub async fn settle() {
    tokio::task::yield_now().await;
}

/// Sends one message, or fails if the write takes too long: a host that has
/// stopped reading fills the socket's buffers, and then writes block.
async fn send_within<W: AsyncWrite + Unpin>(write: &mut W, message: &FromSite) -> io::Result<()> {
    match timeout(SEND_TIMEOUT, governor_uplink::send(write, message)).await {
        Ok(sent) => sent.map(|_| ()),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "a write took over 2 s",
        )),
    }
}

/// The session's rules, with a seed for their jitter from the system's
/// random source.
pub fn rules(config: link::Config) -> link::Session {
    link::Session::new(config, getrandom::u64().unwrap_or(0))
}

/// When tokio's timers should wake for a deadline on `clock`.
pub fn tokio_deadline(
    clock: &Clock,
    deadline: governor_core::time::Instant,
) -> tokio::time::Instant {
    tokio::time::Instant::now() + deadline.saturating_duration_since(clock.now())
}

/// Sleeps until a deadline on `clock`, or forever without one.
pub async fn sleep_until(clock: &Clock, deadline: Option<governor_core::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio_deadline(clock, deadline)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::{self, ControlHealth};
    use crate::store::Store;
    use crate::telemetry::{Backlog, Behind};
    use governor_uplink::send;
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex, split};
    use tokio::time::Instant;

    const STREAM: u64 = 9;

    fn sample(output_w: i32) -> Sample {
        Sample {
            time_ms: 0,
            output_w,
            output_var: 0,
            soc_permille: 500,
            lease_w: None,
            lease_var: None,
        }
    }

    /// A link and its telemetry, with nothing connected yet, the sender of
    /// its samples, which the test keeps so the link keeps running, and the
    /// control loop's end of the lease channel.
    fn link() -> (
        Link,
        Telemetry,
        mpsc::Sender<Sample>,
        mpsc::Receiver<Received>,
    ) {
        let (_, last_sequence) = watch::channel(None);
        let (leases, leases_rx) = mpsc::channel(16);
        let (samples_tx, samples) = mpsc::channel(16);
        let link = Link {
            upstream: "test".into(),
            site: "bench-1".into(),
            boot_nonce: BootNonce(1),
            // Tokio's clock, which these tests pause.
            clock: Clock::tokio(),
            rules: rules(CONFIG),
            last_sequence,
            leases,
            samples,
            health: Meter::new(watch::channel(ControlHealth::default()).1, Clock::tokio()),
        };
        (link, telemetry(16), samples_tx, leases_rx)
    }

    /// The link with fresh rules that have just asked it to connect, as
    /// `run` has before each connection it hands to `session`.
    fn connecting(link: &mut Link) -> &mut Link {
        link.rules = rules(CONFIG);
        assert_eq!(link.rules.poll(link.clock.now()), Some(Action::Connect));
        link
    }

    /// Telemetry over a store in RAM with room for `capacity` samples.
    fn telemetry(capacity: usize) -> Telemetry {
        let (backlog, _) = watch::channel(Backlog::default());
        Telemetry::new(
            Store::in_memory(capacity, STREAM),
            backlog,
            Behind::default(),
        )
    }

    /// The site's ends of an in-memory connection, and the host's.
    fn connection() -> (
        ReadHalf<DuplexStream>,
        WriteHalf<DuplexStream>,
        DuplexStream,
    ) {
        let (site, host) = duplex(64 * 1024);
        let (read, write) = split(site);
        (read, write, host)
    }

    /// Reads from the host's end until a record arrives: (sequence, replay).
    async fn next_record(host: &mut Receiver<BufReader<ReadHalf<DuplexStream>>>) -> (u64, bool) {
        loop {
            match host.next::<FromSite>().await.unwrap().unwrap() {
                FromSite::Telemetry {
                    sequence, replay, ..
                } => return (sequence, replay),
                FromSite::Birth { .. } | FromSite::Health(_) => {}
            }
        }
    }

    /// Reads from the host's end until a health report arrives.
    async fn next_health(
        host: &mut Receiver<BufReader<ReadHalf<DuplexStream>>>,
    ) -> governor_uplink::Health {
        loop {
            if let FromSite::Health(health) = host.next::<FromSite>().await.unwrap().unwrap() {
                return health;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn health_goes_up_with_the_first_sends_then_every_10_s() {
        let (mut link, mut telemetry, _samples, _leases) = link();
        telemetry.record(sample(1));
        telemetry.record(sample(2));
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, mut host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            let start = Instant::now();
            assert_eq!(next_record(&mut receiver).await, (1, false));
            assert_eq!(next_record(&mut receiver).await, (2, false));
            let first = next_health(&mut receiver).await;
            assert!(start.elapsed() < SEND_PERIOD * 2);
            assert_eq!((first.backlog, first.replay_per_s), (2, 0));
            assert_eq!(first.lease, governor_uplink::LeaseState::NeverHeld);
            assert!(first.oldest_unacked_ms.is_some());
            let ack = FromHost::Ack {
                stream: STREAM,
                through: 2,
            };
            send(&mut host_write, &ack).await.unwrap();
            let second = next_health(&mut receiver).await;
            let gap = start.elapsed();
            assert!(
                gap >= health::PERIOD && gap < health::PERIOD + SEND_PERIOD * 2,
                "{gap:?}"
            );
            assert_eq!((second.backlog, second.oldest_unacked_ms), (0, None));
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn health_counts_the_replays_after_a_reconnect() {
        let (mut link, mut telemetry, _samples, _leases) = link();
        for n in 1..=3 {
            telemetry.record(sample(n));
        }
        // The first connection sends the three, then drops unacknowledged.
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, _host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_health(&mut receiver).await.replay_per_s, 0);
            // A while later, the connection drops.
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        let (_, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        telemetry.reconnected();
        // The second sends them again as replays, and says so, counted over
        // its own time rather than since the first connection's report.
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, _host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_record(&mut receiver).await, (1, true));
            assert_eq!(next_health(&mut receiver).await.replay_per_s, 3);
        };
        let (_, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
    }

    #[tokio::test(start_paused = true)]
    async fn records_go_up_and_an_ack_deletes_them() {
        let (mut link, mut telemetry, _samples, _leases) = link();
        telemetry.record(sample(1));
        telemetry.record(sample(2));
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, mut host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_record(&mut receiver).await, (1, false));
            assert_eq!(next_record(&mut receiver).await, (2, false));
            let ack = FromHost::Ack {
                stream: STREAM,
                through: 2,
            };
            send(&mut host_write, &ack).await.unwrap();
            // Then the host hangs up.
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
        assert_eq!(telemetry.pending(), 0);
        assert_eq!(telemetry.acked(), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_host_is_given_up_on_and_nothing_is_lost() {
        let (mut link, mut telemetry, _samples, _leases) = link();
        telemetry.record(sample(1));
        // The host keeps the connection open but never answers, as if hung.
        let (read, write, _host) = connection();
        let started = Instant::now();
        let error = connecting(&mut link)
            .session(read, write, &mut telemetry)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            error.to_string().contains("acknowledged nothing"),
            "given up for the silence, not for a stuck write: {error}"
        );
        // Given up on at the ack timeout, not long after for another reason.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= ACK_TIMEOUT && elapsed <= ACK_TIMEOUT + Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert_eq!(
            telemetry.pending(),
            1,
            "the record waits for the next connection"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_ack_for_another_stream_deletes_nothing_and_ends_no_wait() {
        let (mut link, mut telemetry, _samples, _leases) = link();
        telemetry.record(sample(1));
        let (read, write, host) = connection();
        let (host_read, mut host_write) = split(host);
        let host = async move {
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_record(&mut receiver).await, (1, false));
            let ack = FromHost::Ack {
                stream: STREAM + 1,
                through: 1,
            };
            send(&mut host_write, &ack).await.unwrap();
            // Keep both halves open so only the silence can end the session.
            (receiver, host_write)
        };
        let started = Instant::now();
        let (session, _host) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        let error = session.unwrap_err();
        assert!(
            error.to_string().contains("acknowledged nothing"),
            "{error}"
        );
        assert!(started.elapsed() <= ACK_TIMEOUT + Duration::from_secs(1));
        assert_eq!(telemetry.pending(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_reconnect_unacknowledged_records_go_up_again_as_replays() {
        let (mut link, mut telemetry, _samples, _leases) = link();
        telemetry.record(sample(1));

        // The first connection carries the record, then drops without an ack.
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, _host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_record(&mut receiver).await, (1, false));
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
        telemetry.reconnected();

        // On the next one it goes again, marked as a replay, and a new
        // record follows it, not marked.
        telemetry.record(sample(2));
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, _host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_record(&mut receiver).await, (1, true));
            assert_eq!(next_record(&mut receiver).await, (2, false));
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
        assert_eq!(telemetry.pending(), 2, "nothing was acknowledged");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_is_stamped_when_it_arrives_not_when_it_is_taken() {
        let (mut link, mut telemetry, _samples, mut leases) = link();
        let (read, write, host) = connection();
        let host = async move {
            let (_host_read, mut host_write) = split(host);
            tokio::time::sleep(Duration::from_secs(2)).await;
            let lease = FromHost::Lease {
                issuer: 1,
                boot_nonce: 1,
                sequence: 1,
                setpoint_w: 3000,
                setpoint_var: 0,
                duration_ms: 6000,
            };
            send(&mut host_write, &lease).await.unwrap();
            // The control loop doesn't get to it for another 3 s.
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
        let received = leases.try_recv().unwrap();
        assert_eq!(received.lease.sequence, 1);
        assert_eq!(
            received.at.since_start(),
            Duration::from_secs(2),
            "stamped on arrival, 3 s before the control loop took it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_reaches_the_control_loop_with_its_watts_and_vars() {
        let (mut link, mut telemetry, _samples, mut leases) = link();
        let (read, write, host) = connection();
        let host = async move {
            let (_host_read, mut host_write) = split(host);
            let lease = FromHost::Lease {
                issuer: 1,
                boot_nonce: 1,
                sequence: 4,
                setpoint_w: -2000,
                setpoint_var: -1100,
                duration_ms: 5000,
            };
            send(&mut host_write, &lease).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
        let lease = leases.try_recv().unwrap().lease;
        assert_eq!(lease.issuer, IssuerId(1));
        assert_eq!(lease.boot_nonce, BootNonce(1));
        assert_eq!(lease.sequence, 4);
        assert_eq!(lease.setpoint, Watts(-2000));
        assert_eq!(lease.reactive, Vars(-1100), "absorbing");
        assert_eq!(lease.duration, Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn the_birth_and_each_record_carry_the_loss_count() {
        let (mut link, _, _samples, _leases) = link();
        // Room for one sample: the second is refused, and counted as lost.
        let mut telemetry = telemetry(1);
        telemetry.record(sample(1));
        telemetry.record(sample(2));
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, _host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            match receiver.next::<FromSite>().await.unwrap().unwrap() {
                FromSite::Birth { lost, .. } => assert_eq!(lost, 1),
                other => panic!("expected the birth, got {other:?}"),
            }
            match receiver.next::<FromSite>().await.unwrap().unwrap() {
                FromSite::Telemetry { sequence, lost, .. } => assert_eq!((sequence, lost), (1, 1)),
                other => panic!("expected a record, got {other:?}"),
            }
        };
        let (session, ()) = tokio::join!(
            connecting(&mut link).session(read, write, &mut telemetry),
            host
        );
        session.unwrap();
    }

    /// Every write to the store blocks the thread for 200 ms, as a slow disk's
    /// flushes would, and a sample is always waiting: leases still get
    /// through. As in the gateway, the link runs on a thread and a runtime of
    /// its own, over a real connection, since what starved was the runtime's
    /// view of the socket.
    #[test]
    fn a_slow_store_doesnt_hold_up_leases() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (_, last_sequence) = watch::channel(None);
        let (leases, mut leases_rx) = mpsc::channel(16);
        let (samples_tx, samples) = mpsc::channel(2);
        let link = Link {
            upstream: listener.local_addr().unwrap().to_string(),
            site: "bench-1".into(),
            boot_nonce: BootNonce(1),
            clock: Clock::start().unwrap(),
            rules: rules(CONFIG),
            last_sequence,
            leases,
            samples,
            health: Meter::new(
                watch::channel(ControlHealth::default()).1,
                Clock::start().unwrap(),
            ),
        };
        let mut store = Store::in_memory(1000, STREAM);
        store.slow_writes(Duration::from_millis(200));
        let (backlog, _) = watch::channel(Backlog::default());
        let telemetry = Telemetry::new(store, backlog, Behind::default());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let thread = std::thread::spawn(move || runtime.block_on(link.run(telemetry)));

        let (mut host, _) = listener.accept().unwrap();
        let lease = r#"{"type":"lease","issuer":1,"boot_nonce":1,"sequence":1,"setpoint_w":1000,"duration_ms":6000}"#;
        let start = std::time::Instant::now();
        let mut first = None;
        while first.is_none() && start.elapsed() < Duration::from_secs(3) {
            // A sample always waiting, and the host renewing.
            let _ = samples_tx.try_send(sample(1));
            host.write_all(format!("{lease}\n").as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            if leases_rx.try_recv().is_ok() {
                first = Some(start.elapsed());
            }
        }
        // What the link needs to stop: the control loop's ends of both
        // channels, the connection and the listener.
        drop((samples_tx, leases_rx, host, listener));
        thread.join().unwrap();
        let first = first.expect("no lease got through in 3 s");
        assert!(
            first < Duration::from_secs(1),
            "the first lease took {first:?}"
        );
    }
}
