//! governor_gateway: the Linux service at the site. It keeps the link to the
//! primary host, and until milestone 5 moves site control onto the node, it
//! is the site controller too: it runs the core's controller against a
//! simulated battery.
//!
//!     cargo run -p governor_gateway -- [--upstream ADDRESS] [--site NAME]

mod battery;
mod link;
mod site;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Duration;

use governor_core::lease::{BootNonce, LeaseStatus};
use governor_core::time::Instant;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::link::Link;
use crate::site::Site;

/// How often the control loop runs.
const PERIOD: Duration = Duration::from_millis(100);

/// How often the gateway logs where the site stands.
const REPORT: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_gateway [--upstream ADDRESS] [--site NAME]
  --upstream  the primary host, or its stand-in (default 127.0.0.1:7420)
  --site      this site's name, sent in each birth (default bench-1)";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let (upstream, site_name) = match parse(std::env::args().skip(1)) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("governor_gateway: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Drawn fresh at every start, so no lease from before it can count.
    let boot_nonce = match getrandom::u64() {
        Ok(nonce) => BootNonce(nonce),
        Err(e) => {
            eprintln!("governor_gateway: no random number from the OS: {e}");
            return ExitCode::FAILURE;
        }
    };

    // The core's clock: the OS's monotonic clock, from the gateway's start.
    let start = tokio::time::Instant::now();
    let now = || Instant::ZERO.saturating_add(start.elapsed());

    let mut site = Site::new(boot_nonce, now());
    let (lease_tx, mut lease_rx) = mpsc::channel(16);
    let (sequence_tx, sequence_rx) = watch::channel(None);
    let link = Link {
        upstream,
        site: site_name,
        boot_nonce,
        last_sequence: sequence_rx,
        leases: lease_tx,
    };
    tokio::spawn(link.run());

    let mut control = tokio::time::interval(PERIOD);
    control.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut report = tokio::time::interval(REPORT);
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    info!(boot_nonce = boot_nonce.0, "starting at 0 W, with no lease");

    loop {
        tokio::select! {
            _ = control.tick() => {
                site.step(now());
            }
            Some(lease) = lease_rx.recv() => {
                let arrived = now();
                match site.offer(&lease, arrived) {
                    Ok(expires) => info!(
                        sequence = lease.sequence,
                        setpoint_w = lease.setpoint.0,
                        "lease accepted, for {:.1} s",
                        expires.saturating_duration_since(arrived).as_secs_f32()
                    ),
                    Err(why) => warn!(sequence = lease.sequence, ?why, "lease rejected"),
                }
                sequence_tx.send_replace(site.last_lease_sequence());
            }
            _ = report.tick() => log_status(&site, now()),
            _ = &mut shutdown => {
                info!("stopping");
                return ExitCode::SUCCESS;
            }
        }
    }
}

/// One line on where the site stands: output, state of charge and lease.
fn log_status(site: &Site, now: Instant) {
    let lease = match site.lease_status(now) {
        LeaseStatus::NeverHeld => "no lease yet".to_string(),
        LeaseStatus::Valid {
            setpoint,
            remaining,
        } => format!(
            "lease for {} W, {:.1} s left",
            setpoint.0,
            remaining.as_secs_f32()
        ),
        LeaseStatus::Lapsed { since } => {
            format!("lease lapsed {:.1} s ago", since.as_secs_f32())
        }
    };
    let output = site.output_milliwatts() as f64 / 1000.0;
    let soc = f64::from(site.soc().permille()) / 10.0;
    info!("output {output:.0} W, soc {soc:.1} %, {lease}");
}

/// The upstream address and the site's name, or `None` for --help.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<(String, String)>, String> {
    let mut upstream = String::from("127.0.0.1:7420");
    let mut site = String::from("bench-1");
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--upstream" => upstream = value()?,
            "--site" => site = value()?,
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    Ok(Some((upstream, site)))
}
