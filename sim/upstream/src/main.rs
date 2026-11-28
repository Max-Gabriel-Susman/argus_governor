//! governor_upstream: a stand-in for the primary host, for development and
//! the outage drill. Simulated: it gives every site that connects the same
//! lease, and does nothing else.
//!
//!     cargo run -p governor_upstream -- [--listen ADDRESS] [--setpoint WATTS] [--duration MS]
//!
//! It renews each lease three times per duration, so one lost renewal doesn't
//! cost the site its power, and it numbers leases from just above the last one
//! the site's birth says it accepted.

use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::time::Duration;

use governor_uplink::{FromHost, FromSite, Receiver};
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

/// The primary host's issuer ID, the only one a site takes leases from.
const ISSUER: u16 = 1;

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
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                info!(%peer, "site connected");
                tokio::spawn(async move {
                    match serve(stream, offer).await {
                        Ok(()) => info!(%peer, "site disconnected"),
                        Err(e) => warn!(%peer, "link: {e}"),
                    }
                });
            }
            Err(e) => warn!("accept: {e}"),
        }
    }
}

/// Serves one site: reads its birth, then leases it until it goes away.
async fn serve(stream: TcpStream, offer: Offer) -> io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut receiver = Receiver::new(BufReader::new(read));
    let Some(FromSite::Birth {
        site,
        boot_nonce,
        last_lease_sequence,
    }) = receiver.next().await?
    else {
        return Err(io::Error::other("the site didn't start with a birth"));
    };
    info!(site, boot_nonce, ?last_lease_sequence, "birth");

    let exhausted = || io::Error::other("lease sequence numbers ran out");
    let mut sequence = match last_lease_sequence {
        Some(last) => last.checked_add(1).ok_or_else(exhausted)?,
        None => 1,
    };
    let mut renew = tokio::time::interval(Duration::from_millis(u64::from(offer.duration_ms / 3)));
    renew.set_missed_tick_behavior(MissedTickBehavior::Delay);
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
            message = receiver.next::<FromSite>() => match message {
                Ok(Some(message)) => info!(site, ?message, "from the site"),
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => warn!(site, "skipped a line: {e}"),
                Err(e) => return Err(e),
            }
        }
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
