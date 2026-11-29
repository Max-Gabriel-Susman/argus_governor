//! governor_gateway: the Linux service at the site. It keeps the link to the
//! primary host and the site's telemetry, and until milestone 5 moves site
//! control onto the node, it is the site controller too: it runs the core's
//! controller against a simulated battery.
//!
//!     cargo run -p governor_gateway -- [--upstream ADDRESS] [--site NAME] [--store PATH]

mod battery;
mod link;
mod site;
mod store;
mod telemetry;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_core::lease::{BootNonce, LeaseStatus};
use governor_core::outbox::Storage;
use governor_core::time::Instant;
use governor_uplink::Sample;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::link::Link;
use crate::site::Site;
use crate::store::Store;
use crate::telemetry::{CAPACITY, Telemetry};

/// How often the control loop runs.
const PERIOD: Duration = Duration::from_millis(100);

/// How often the gateway records a telemetry sample, and logs where the site
/// stands.
const REPORT: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_gateway [--upstream ADDRESS] [--site NAME] [--store PATH]
  --upstream  the primary host, or its stand-in (default 127.0.0.1:7420)
  --site      this site's name, sent in each birth (default bench-1)
  --store     the telemetry store, made if it isn't there (default telemetry.db)";

/// What the command line asks for.
struct Options {
    upstream: String,
    site: String,
    store: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let options = match parse(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("governor_gateway: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // The boot nonce is drawn fresh at every start, so no lease from before
    // it can count. So is a stream ID, but only a new store takes it: one
    // that kept records from before keeps their stream.
    let (boot_nonce, new_stream) = match (getrandom::u64(), getrandom::u64()) {
        (Ok(nonce), Ok(stream)) => (BootNonce(nonce), stream),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("governor_gateway: no random number from the OS: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = match Store::open(&options.store, CAPACITY, new_stream) {
        Ok(store) => store,
        Err(e) => {
            let path = options.store.display();
            eprintln!("governor_gateway: can't open the telemetry store {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    info!(
        path = %options.store.display(),
        stream = store.stream(),
        unacknowledged = store.len(),
        "telemetry store open"
    );

    // The core's clock: the OS's monotonic clock, from the gateway's start.
    let start = tokio::time::Instant::now();
    let now = || Instant::ZERO.saturating_add(start.elapsed());

    let mut site = Site::new(boot_nonce, now());
    let (lease_tx, mut lease_rx) = mpsc::channel(16);
    let (sequence_tx, sequence_rx) = watch::channel(None);
    let (sample_tx, sample_rx) = mpsc::channel(64);
    let (waiting_tx, waiting_rx) = watch::channel(0);
    let link = Link {
        upstream: options.upstream,
        site: options.site,
        boot_nonce,
        last_sequence: sequence_rx,
        leases: lease_tx,
        samples: sample_rx,
    };
    let telemetry = Telemetry::new(store, waiting_tx);
    // The link gets a thread and a runtime of its own, because SQLite blocks
    // until each sample is on disk, and a slow disk mustn't hold up a control
    // step.
    let spawned = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            std::thread::Builder::new()
                .name("link".into())
                .spawn(move || runtime.block_on(link.run(telemetry)))
        });
    if let Err(e) = spawned {
        eprintln!("governor_gateway: can't start the link: {e}");
        return ExitCode::FAILURE;
    }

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
            _ = report.tick() => report_status(&site, now(), &sample_tx, *waiting_rx.borrow()),
            _ = &mut shutdown => {
                info!("stopping");
                return ExitCode::SUCCESS;
            }
        }
    }
}

/// Once a second: a telemetry sample for the host, and a line on where the
/// site stands, with how many samples wait for an acknowledgment.
fn report_status(site: &Site, now: Instant, samples: &mpsc::Sender<Sample>, waiting: usize) {
    let status = site.lease_status(now);
    let sample = Sample {
        time_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64),
        output_w: (site.output_milliwatts() as f64 / 1000.0).round() as i32,
        soc_permille: site.soc().permille(),
        lease_w: match status {
            LeaseStatus::Valid { setpoint, .. } => Some(setpoint.0),
            _ => None,
        },
    };
    if samples.try_send(sample).is_err() {
        warn!("the link fell behind, and lost a sample");
    }
    let lease = match status {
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
    let soc = f64::from(sample.soc_permille) / 10.0;
    info!(
        "output {} W, soc {soc:.1} %, {lease}, {waiting} unacknowledged",
        sample.output_w
    );
}

/// The options, or `None` for --help.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        upstream: String::from("127.0.0.1:7420"),
        site: String::from("bench-1"),
        store: PathBuf::from("telemetry.db"),
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--upstream" => options.upstream = value()?,
            "--site" => options.site = value()?,
            "--store" => options.store = value()?.into(),
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    Ok(Some(options))
}
