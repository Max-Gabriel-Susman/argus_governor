//! governor_upstream: a stand-in for the primary host, for development and
//! the outage drill. Simulated: it gives every site that connects the same
//! lease, stores their telemetry by logging it, and does nothing else.
//!
//!     cargo run -p governor_upstream -- [--listen ADDRESS] [--setpoint WATTS] [--duration MS]
//!
//! It renews each lease three times per duration, so one lost renewal doesn't
//! cost the site its power, and it numbers leases from just above the last one
//! the site's birth says it accepted. It keeps each telemetry record once, by
//! (site, stream, sequence), and acknowledges what it has kept once a second.

use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use governor_uplink::{FromHost, FromSite, Receiver, Sample};
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

/// The primary host's issuer ID, the only one a site takes leases from.
const ISSUER: u16 = 1;

/// How often the host acknowledges what it has stored.
const ACK_PERIOD: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_upstream [--listen ADDRESS] [--setpoint WATTS] [--duration MS]
  --listen    where to wait for sites (default 127.0.0.1:7420)
  --setpoint  watts to offer, positive to discharge (default 3000)
  --duration  each lease's duration in milliseconds, at least 300 (default 6000)";

/// The lease every site gets.
#[derive(Clone, Copy)]
struct Offer {
    setpoint_w: i32,
    duration_ms: u32,
}

/// What the host has stored of each telemetry stream: every record through
/// this sequence number, by (site, stream). A real host keeps this in its
/// database, with the records; this one forgets it when it stops.
#[derive(Default)]
struct Streams(HashMap<(String, u64), u64>);

/// What storing one record did.
#[derive(Debug, PartialEq, Eq)]
enum Stored {
    New,
    /// Stored already, by an earlier send: dropped.
    Duplicate,
    /// Past a record that hasn't arrived: dropped, since the site sends
    /// oldest first and will send the missing one again.
    Gap,
}

impl Streams {
    fn store(&mut self, site: &str, stream: u64, sequence: u64) -> Stored {
        // A stream the host hasn't seen starts at its first record: the site
        // sends its oldest unacknowledged record first.
        let through = self
            .0
            .entry((site.to_owned(), stream))
            .or_insert(sequence.saturating_sub(1));
        if sequence <= *through {
            Stored::Duplicate
        } else if sequence == *through + 1 {
            *through = sequence;
            Stored::New
        } else {
            Stored::Gap
        }
    }

    fn through(&self, site: &str, stream: u64) -> Option<u64> {
        self.0.get(&(site.to_owned(), stream)).copied()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let (listen, offer) = match parse(std::env::args().skip(1)) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("governor_upstream: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let listener = match TcpListener::bind(&listen).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("governor_upstream: can't listen on {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    info!(
        %listen,
        setpoint_w = offer.setpoint_w,
        duration_ms = offer.duration_ms,
        "waiting for sites"
    );
    let streams = Arc::new(Mutex::new(Streams::default()));
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                info!(%peer, "site connected");
                let streams = Arc::clone(&streams);
                tokio::spawn(async move {
                    match serve(stream, offer, &streams).await {
                        Ok(()) => info!(%peer, "site disconnected"),
                        Err(e) => warn!(%peer, "link: {e}"),
                    }
                });
            }
            Err(e) => warn!("accept: {e}"),
        }
    }
}

/// Serves one site: reads its birth, then leases it, stores its telemetry and
/// acknowledges it, until it goes away.
async fn serve(stream: TcpStream, offer: Offer, streams: &Mutex<Streams>) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut receiver = Receiver::new(BufReader::new(read));
    let Some(FromSite::Birth {
        site,
        boot_nonce,
        last_lease_sequence,
        stream: telemetry,
    }) = receiver.next().await?
    else {
        return Err(io::Error::other("the site didn't start with a birth"));
    };
    info!(
        site,
        boot_nonce,
        ?last_lease_sequence,
        stream = telemetry,
        "birth"
    );

    let exhausted = || io::Error::other("lease sequence numbers ran out");
    let mut sequence = match last_lease_sequence {
        Some(last) => last.checked_add(1).ok_or_else(exhausted)?,
        None => 1,
    };
    let mut renew = tokio::time::interval(Duration::from_millis(u64::from(offer.duration_ms / 3)));
    renew.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut ack = tokio::time::interval(ACK_PERIOD);
    ack.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // What this connection has acknowledged, and what arrived since the last
    // summary.
    let mut acked = None;
    let mut counts = Counts::default();
    loop {
        tokio::select! {
            _ = renew.tick() => {
                let lease = FromHost::Lease {
                    issuer: ISSUER,
                    boot_nonce,
                    sequence,
                    setpoint_w: offer.setpoint_w,
                    duration_ms: offer.duration_ms,
                };
                governor_uplink::send(&mut write, &lease).await?;
                info!(site, sequence, "lease sent");
                sequence = sequence.checked_add(1).ok_or_else(exhausted)?;
            }
            _ = ack.tick() => {
                let through = streams.lock().unwrap_or_else(PoisonError::into_inner).through(&site, telemetry);
                if through > acked {
                    if let Some(through) = through {
                        let message = FromHost::Ack { stream: telemetry, through };
                        governor_uplink::send(&mut write, &message).await?;
                    }
                    acked = through;
                }
                counts.log(&site, through);
            }
            message = receiver.next::<FromSite>() => match message {
                Ok(Some(FromSite::Telemetry { stream, sequence, replay, sample })) => {
                    if stream != telemetry {
                        warn!(site, stream, "skipped a record from another stream");
                        continue;
                    }
                    let stored = streams.lock().unwrap_or_else(PoisonError::into_inner).store(&site, stream, sequence);
                    counts.replays += u32::from(replay);
                    match stored {
                        Stored::New => {
                            counts.new += 1;
                            counts.last = Some(sample);
                        }
                        Stored::Duplicate => counts.duplicates += 1,
                        Stored::Gap => warn!(site, sequence, "dropped a record past a gap"),
                    }
                }
                Ok(Some(FromSite::Birth { .. })) => warn!(site, "skipped a second birth"),
                Ok(None) => {
                    let through = streams.lock().unwrap_or_else(PoisonError::into_inner).through(&site, telemetry);
                    counts.log(&site, through);
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => warn!(site, "skipped a line: {e}"),
                Err(e) => return Err(e),
            }
        }
    }
}

/// What arrived on one connection since its last summary line.
#[derive(Default)]
struct Counts {
    new: u32,
    replays: u32,
    duplicates: u32,
    /// The newest sample stored, if any arrived.
    last: Option<Sample>,
}

impl Counts {
    /// One line on what arrived, if anything did, and a fresh count.
    fn log(&mut self, site: &str, stored_through: Option<u64>) {
        if self.new + self.duplicates == 0 {
            return;
        }
        let last = self.last.map_or(String::from("no new sample"), |last| {
            let soc = f64::from(last.soc_permille) / 10.0;
            format!("last sample {} W, soc {soc:.1} %", last.output_w)
        });
        info!(
            site,
            stored_through,
            new = self.new,
            replays = self.replays,
            duplicates = self.duplicates,
            "telemetry: {last}"
        );
        *self = Self::default();
    }
}

/// The address to listen on and the offer, or `None` for --help.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<(String, Offer)>, String> {
    let mut listen = String::from("127.0.0.1:7420");
    let mut offer = Offer {
        setpoint_w: 3000,
        duration_ms: 6000,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--listen" => listen = value()?,
            "--setpoint" => {
                offer.setpoint_w = value()?.parse().map_err(|e| format!("--setpoint: {e}"))?
            }
            "--duration" => {
                offer.duration_ms = value()?.parse().map_err(|e| format!("--duration: {e}"))?
            }
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    if offer.duration_ms < 300 {
        return Err("--duration: at least 300 ms".into());
    }
    Ok(Some((listen, offer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_record_is_stored_once_and_in_order() {
        let mut streams = Streams::default();
        // A stream starts at the first record the host sees of it.
        assert_eq!(streams.store("bench-1", 9, 5), Stored::New);
        assert_eq!(streams.store("bench-1", 9, 6), Stored::New);
        assert_eq!(streams.store("bench-1", 9, 6), Stored::Duplicate);
        assert_eq!(streams.store("bench-1", 9, 5), Stored::Duplicate);
        assert_eq!(streams.store("bench-1", 9, 8), Stored::Gap);
        assert_eq!(streams.through("bench-1", 9), Some(6));
        assert_eq!(streams.store("bench-1", 9, 7), Stored::New);
        assert_eq!(streams.store("bench-1", 9, 8), Stored::New);
    }

    #[test]
    fn streams_and_sites_are_counted_apart() {
        let mut streams = Streams::default();
        assert_eq!(streams.store("bench-1", 9, 1), Stored::New);
        assert_eq!(streams.store("bench-1", 10, 1), Stored::New, "a new stream");
        assert_eq!(streams.store("bench-2", 9, 1), Stored::New, "another site");
        assert_eq!(streams.through("bench-1", 11), None);
    }
}
