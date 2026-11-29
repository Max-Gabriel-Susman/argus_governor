//! The link to the primary host: connect, send the birth, hand leases to the
//! control loop, send telemetry and take acknowledgments, and connect again
//! whenever the link drops or the host stops answering.

use std::io;
use std::time::Duration;

use governor_core::lease::{BootNonce, IssuerId, Lease};
use governor_core::units::Watts;
use governor_uplink::{FromHost, FromSite, Receiver, Sample};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tracing::{info, warn};

use crate::telemetry::Telemetry;

/// How long to wait before connecting again, before the jitter.
const RETRY: Duration = Duration::from_secs(1);

/// How long connecting, or one write, may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the host may leave records unacknowledged before the link counts
/// as dead. A host that has hung keeps the connection open, so only its
/// silence gives it away.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the link sends, and the most records each time: at most 500 a
/// second, so a backlog after an outage doesn't flood the host.
const SEND_PERIOD: Duration = Duration::from_millis(100);
const SEND_BURST: usize = 50;

pub struct Link {
    pub upstream: String,
    pub site: String,
    pub boot_nonce: BootNonce,
    /// The last lease sequence the controller accepted, for each birth.
    pub last_sequence: watch::Receiver<Option<u32>>,
    pub leases: mpsc::Sender<Lease>,
    pub samples: mpsc::Receiver<Sample>,
}

impl Link {
    /// Keeps the link up for as long as the gateway runs, and the telemetry
    /// with it. Each outage is logged once, not once per attempt.
    pub async fn run(mut self, mut telemetry: Telemetry) {
        let mut outage_logged = false;
        loop {
            match timeout(CONNECT_TIMEOUT, TcpStream::connect(&self.upstream)).await {
                Ok(Ok(stream)) => {
                    outage_logged = false;
                    let (read, write) = stream.into_split();
                    match self.session(read, write, &mut telemetry).await {
                        Ok(()) => warn!("the host closed the link"),
                        Err(e) => warn!("lost the link: {e}"),
                    }
                    telemetry.reconnected();
                }
                Ok(Err(e)) if !outage_logged => {
                    warn!(upstream = %self.upstream, "can't reach the host, trying every second or two: {e}");
                    outage_logged = true;
                }
                Err(_) if !outage_logged => {
                    warn!(upstream = %self.upstream, "can't reach the host: connecting timed out");
                    outage_logged = true;
                }
                _ => {}
            }
            // Wait before trying again, still keeping every sample.
            let retry = tokio::time::sleep(RETRY + jitter());
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    _ = &mut retry => break,
                    sample = self.samples.recv() => match sample {
                        Some(sample) => telemetry.record(sample),
                        None => return,
                    },
                }
            }
        }
    }

    /// One connection, from the birth until it drops or the host goes quiet.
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
        // The telemetry stream's ID, for the birth, each record and each ack.
        let stream = telemetry.stream();
        let birth = FromSite::Birth {
            site: self.site.clone(),
            boot_nonce: self.boot_nonce.0,
            last_lease_sequence: *self.last_sequence.borrow(),
            stream,
        };
        send_within(&mut write, &birth).await?;
        info!(
            upstream = %self.upstream,
            unacknowledged = telemetry.pending(),
            "connected, birth sent"
        );

        let mut receiver = Receiver::new(BufReader::new(read));
        let mut tick = tokio::time::interval(SEND_PERIOD);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The highest record sent and not yet acknowledged, and since when the
        // link has waited for an acknowledgment without one arriving.
        let mut waiting: Option<(u64, Instant)> = None;
        loop {
            tokio::select! {
                sample = self.samples.recv() => match sample {
                    Some(sample) => telemetry.record(sample),
                    // The control loop has stopped.
                    None => return Ok(()),
                },
                message = receiver.next::<FromHost>() => match message {
                    Ok(Some(FromHost::Lease { issuer, boot_nonce, sequence, setpoint_w, duration_ms })) => {
                        let lease = Lease {
                            issuer: IssuerId(issuer),
                            boot_nonce: BootNonce(boot_nonce),
                            sequence,
                            setpoint: Watts(setpoint_w),
                            duration: Duration::from_millis(duration_ms.into()),
                        };
                        if self.leases.send(lease).await.is_err() {
                            return Ok(());
                        }
                    }
                    Ok(Some(FromHost::Ack { stream: acked, through })) if acked == stream => {
                        telemetry.ack(through);
                        // Progress: wait afresh for whatever is still unacknowledged.
                        waiting = match waiting {
                            Some((sent, _)) if telemetry.acked() < Some(sent) => Some((sent, Instant::now())),
                            _ => None,
                        };
                    }
                    Ok(Some(FromHost::Ack { stream: other, .. })) => {
                        warn!(stream = other, "skipped an acknowledgment for another stream");
                    }
                    Ok(None) => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        warn!("skipped a line from the host: {e}");
                    }
                    Err(e) => return Err(e),
                },
                _ = tick.tick() => {
                    for _ in 0..SEND_BURST {
                        let Some(out) = telemetry.next_to_send() else { break };
                        let record = FromSite::Telemetry {
                            stream,
                            sequence: out.record.sequence,
                            replay: out.replay,
                            sample: out.record.payload,
                        };
                        send_within(&mut write, &record).await?;
                        let since = waiting.map_or_else(Instant::now, |(_, since)| since);
                        waiting = Some((out.record.sequence, since));
                    }
                    if waiting.is_some_and(|(_, since)| since.elapsed() >= ACK_TIMEOUT) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "the host acknowledged nothing for 5 s",
                        ));
                    }
                }
            }
        }
    }
}

/// Sends one message, or fails if the write takes too long: a host that has
/// stopped reading fills the socket's buffers, and then writes block.
async fn send_within<W: AsyncWrite + Unpin>(write: &mut W, message: &FromSite) -> io::Result<()> {
    match timeout(SEND_TIMEOUT, governor_uplink::send(write, message)).await {
        Ok(sent) => sent,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "a write took over 2 s",
        )),
    }
}

/// Up to one more retry period, at random, so sites that lost the host
/// together don't all come back at the same instant.
fn jitter() -> Duration {
    let ms = getrandom::u32().unwrap_or(0) % 1000;
    Duration::from_millis(u64::from(ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use governor_uplink::send;
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex, split};

    const STREAM: u64 = 9;

    fn sample(output_w: i32) -> Sample {
        Sample {
            time_ms: 0,
            output_w,
            soc_permille: 500,
            lease_w: None,
        }
    }

    /// A link and its telemetry, with nothing connected yet, and the sender
    /// of its samples, which the test keeps so the link keeps running.
    fn link() -> (Link, Telemetry, mpsc::Sender<Sample>) {
        let (_, last_sequence) = watch::channel(None);
        let (leases, _) = mpsc::channel(16);
        let (samples_tx, samples) = mpsc::channel(16);
        let (waiting, _) = watch::channel(0);
        let link = Link {
            upstream: "test".into(),
            site: "bench-1".into(),
            boot_nonce: BootNonce(1),
            last_sequence,
            leases,
            samples,
        };
        let telemetry = Telemetry::new(Store::in_memory(16, STREAM), waiting);
        (link, telemetry, samples_tx)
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
                FromSite::Birth { .. } => {}
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn records_go_up_and_an_ack_deletes_them() {
        let (mut link, mut telemetry, _samples) = link();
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
        let (session, ()) = tokio::join!(link.session(read, write, &mut telemetry), host);
        session.unwrap();
        assert_eq!(telemetry.pending(), 0);
        assert_eq!(telemetry.acked(), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_host_is_given_up_on_and_nothing_is_lost() {
        let (mut link, mut telemetry, _samples) = link();
        telemetry.record(sample(1));
        // The host keeps the connection open but never answers, as if hung.
        let (read, write, _host) = connection();
        let started = Instant::now();
        let error = link.session(read, write, &mut telemetry).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= ACK_TIMEOUT);
        assert_eq!(
            telemetry.pending(),
            1,
            "the record waits for the next connection"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_reconnect_unacknowledged_records_go_up_again_as_replays() {
        let (mut link, mut telemetry, _samples) = link();
        telemetry.record(sample(1));

        // The first connection carries the record, then drops without an ack.
        let (read, write, host) = connection();
        let host = async move {
            let (host_read, _host_write) = split(host);
            let mut receiver = Receiver::new(BufReader::new(host_read));
            assert_eq!(next_record(&mut receiver).await, (1, false));
        };
        let (session, ()) = tokio::join!(link.session(read, write, &mut telemetry), host);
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
        let (session, ()) = tokio::join!(link.session(read, write, &mut telemetry), host);
        session.unwrap();
        assert_eq!(telemetry.pending(), 2, "nothing was acknowledged");
    }
}
