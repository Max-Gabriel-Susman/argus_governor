//! governor_gateway: the Linux service at the site. It keeps the link to the
//! primary host and the site's telemetry, and until milestone 5 moves site
//! control onto the node, it is the site controller too: it runs the core's
//! controller against a simulated battery: by default one inside the gateway,
//! or with `--battery modbus` the battery simulator in `sim/battery`, over
//! Modbus TCP.
//!
//!     cargo run -p governor_gateway -- [--upstream ADDRESS] [--site NAME] [--store PATH]
//!         [--capacity SAMPLES] [--battery internal|modbus] [--modbus ADDRESS]
//!         [--profile PATH]

mod battery;
mod clock;
mod link;
mod modbus;
mod profile;
mod site;
mod store;
mod telemetry;

use std::io::IsTerminal;
use std::net::SocketAddr;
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

use crate::clock::Clock;
use crate::link::{Link, Received};
use crate::site::{Report, Site};
use crate::store::Store;
use crate::telemetry::{Backlog, Behind, CAPACITY, Telemetry};

/// How often the control loop runs.
const PERIOD: Duration = Duration::from_millis(100);

/// How often the gateway records a telemetry sample, and logs where the site
/// stands.
const REPORT: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_gateway [--upstream ADDRESS] [--site NAME] [--store PATH]
                        [--capacity SAMPLES] [--battery internal|modbus]
                        [--modbus ADDRESS] [--profile PATH]
  --upstream  the primary host, or its stand-in (default 127.0.0.1:7420)
  --site      this site's name, sent in each birth (default bench-1)
  --store     the telemetry store, made if it isn't there (default telemetry.db)
  --capacity  the most samples the store keeps, at least 2 (default 604800, a week)
  --battery   internal, a simulated battery inside the gateway (the default), or
              modbus, a battery behind its own controller over Modbus TCP, such
              as the battery simulator in sim/battery
  --modbus    with --battery modbus, the battery's IP address and port
              (default 127.0.0.1:1502)
  --profile   with --battery modbus, its register map, a device profile
              (default profiles/sunspec.json)";

/// What the command line asks for.
struct Options {
    upstream: String,
    site: String,
    store: PathBuf,
    capacity: usize,
    /// The battery over Modbus, or None for the one inside the gateway.
    modbus: Option<ModbusOptions>,
}

#[derive(Debug, PartialEq, Eq)]
struct ModbusOptions {
    address: SocketAddr,
    profile: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Log lines go through a buffer to a thread of their own. When stdout
    // can't keep up (a terminal that's paused, a pipe nobody reads, journald
    // under load), lines are dropped instead of holding up a control step.
    // The guard writes out what's buffered when main returns.
    let (log_writer, _log_guard) = tracing_appender::non_blocking(std::io::stdout());
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .with_writer(log_writer)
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
    let (boot_nonce, new_stream) = match draw() {
        Ok(drawn) => drawn,
        Err(e) => {
            eprintln!("governor_gateway: no random number from the OS: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = match Store::open(&options.store, options.capacity, new_stream) {
        Ok(store) => store,
        Err(e) => {
            let path = options.store.display();
            eprintln!("governor_gateway: can't open the telemetry store {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(from) = store.upgraded_from() {
        info!(
            path = %options.store.display(),
            from,
            to = store::VERSION,
            "telemetry store brought up to date, with every record kept"
        );
    }
    info!(
        path = %options.store.display(),
        stream = store.stream(),
        last_sequence = store.last_sequence().unwrap_or(0),
        lost = store.lost_at_open(),
        unacknowledged = store.len(),
        capacity = store.capacity(),
        "telemetry store open"
    );

    let clock = match Clock::start() {
        Ok(clock) => clock,
        Err(e) => {
            eprintln!("governor_gateway: can't read the kernel's boot clock: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut site = match options.modbus {
        None => Site::new(boot_nonce, clock.now()),
        Some(ModbusOptions { address, profile }) => {
            let parsed = std::fs::read_to_string(&profile)
                .map_err(|e| e.to_string())
                .and_then(|text| profile::parse(&text).map_err(|e| e.to_string()));
            let map = match parsed {
                Ok(map) => map,
                Err(e) => {
                    let path = profile.display();
                    eprintln!("governor_gateway: can't use the device profile {path}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            info!(%address, profile = %map.name, unit = map.unit_id, "driving the battery over Modbus TCP");
            let (battery, ends) = modbus::Battery::new();
            tokio::spawn(modbus::run(address, map, clock, PERIOD, ends));
            Site::with_modbus(boot_nonce, clock.now(), battery)
        }
    };
    let (lease_tx, mut lease_rx) = mpsc::channel(16);
    let (sequence_tx, sequence_rx) = watch::channel(None);
    // A minute of samples. If the link falls further behind than that, the
    // control loop drops the next ones and counts them.
    let (sample_tx, sample_rx) = mpsc::channel(64);
    let (backlog_tx, backlog_rx) = watch::channel(Backlog::default());
    let behind = Behind::default();
    let link = Link {
        upstream: options.upstream,
        site: options.site,
        boot_nonce,
        clock,
        last_sequence: sequence_rx,
        leases: lease_tx,
        samples: sample_rx,
    };
    let telemetry = Telemetry::new(store, backlog_tx, behind.clone());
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
    let mut reporter = Reporter {
        samples: sample_tx,
        behind,
        backlog: backlog_rx,
        falling_behind: false,
        last_step: None,
        widest_gap: None,
    };
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    info!(boot_nonce = boot_nonce.0, "starting at 0 W, with no lease");

    loop {
        tokio::select! {
            _ = control.tick() => {
                let now = clock.now();
                reporter.stepped(now);
                site.step(now);
            }
            Some(Received { lease, at }) = lease_rx.recv() => {
                // The lease counts from when the link received it.
                match site.offer(&lease, at) {
                    Ok(expires) => info!(
                        sequence = lease.sequence,
                        setpoint_w = lease.setpoint.0,
                        setpoint_var = lease.reactive.0,
                        "lease accepted, for {:.1} s",
                        expires.saturating_duration_since(clock.now()).as_secs_f32()
                    ),
                    Err(why) => warn!(sequence = lease.sequence, ?why, "lease rejected"),
                }
                sequence_tx.send_replace(site.last_lease_sequence());
            }
            _ = report.tick() => reporter.report(&site, clock.now()),
            _ = &mut shutdown => {
                info!("stopping");
                return ExitCode::SUCCESS;
            }
        }
    }
}

/// The once-a-second report: a telemetry sample for the host, and a line on
/// where the site stands.
struct Reporter {
    samples: mpsc::Sender<Sample>,
    /// Where the control loop counts samples that didn't fit in the channel.
    behind: Behind,
    backlog: watch::Receiver<Backlog>,
    /// Whether the last sample didn't fit, so each streak is logged once.
    falling_behind: bool,
    /// When the control loop last stepped, and the widest gap between two
    /// steps since the last report: about 100 ms when all is well.
    last_step: Option<Instant>,
    widest_gap: Option<Duration>,
}

impl Reporter {
    /// The control loop stepped at `now`.
    fn stepped(&mut self, now: Instant) {
        if let Some(last) = self.last_step {
            let gap = now.saturating_duration_since(last);
            self.widest_gap = Some(self.widest_gap.map_or(gap, |widest| widest.max(gap)));
        }
        self.last_step = Some(now);
    }

    fn report(&mut self, site: &Site, now: Instant) {
        let status = site.lease_status(now);
        let sample = Sample {
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64),
            output_w: (site.output_milliwatts() as f64 / 1000.0).round() as i32,
            output_var: (site.output_millivars() as f64 / 1000.0).round() as i32,
            // 0 only for a battery over Modbus that hasn't been read yet.
            soc_permille: site.soc().map_or(0, |soc| soc.permille()),
            lease_w: match status {
                LeaseStatus::Valid { setpoint, .. } => Some(setpoint.0),
                _ => None,
            },
            lease_var: match status {
                LeaseStatus::Valid { reactive, .. } => Some(reactive.0),
                _ => None,
            },
        };
        if self.samples.try_send(sample).is_ok() {
            if std::mem::take(&mut self.falling_behind) {
                info!("the link has caught up");
            }
        } else {
            self.behind.count();
            if !std::mem::replace(&mut self.falling_behind, true) {
                warn!("the link has fallen behind: samples are lost, and counted");
            }
        }
        let lease = match status {
            LeaseStatus::NeverHeld => "no lease yet".to_string(),
            LeaseStatus::Valid {
                setpoint,
                reactive,
                remaining,
            } => format!(
                "lease for {} W and {} var, {:.1} s left",
                setpoint.0,
                reactive.0,
                remaining.as_secs_f32()
            ),
            LeaseStatus::Lapsed { since } => {
                format!("lease lapsed {:.1} s ago", since.as_secs_f32())
            }
        };
        let Backlog { waiting, lost } = *self.backlog.borrow();
        let soc = match site.soc() {
            Some(soc) => format!("soc {:.1} %", f64::from(soc.permille()) / 10.0),
            None => "soc unknown".to_string(),
        };
        let battery = match site.report(now) {
            Report::Internal => String::new(),
            Report::Fresh(m) => format!(
                ", the battery reads {} W and {} var",
                (m.output_mw as f64 / 1000.0).round() as i64,
                (m.output_mvar as f64 / 1000.0).round() as i64
            ),
            Report::Silent => ", the battery isn't answering".to_string(),
        };
        // Nothing to say about the steps until two have been taken.
        let steps = match self.widest_gap.take() {
            Some(gap) => format!(", steps at most {} ms apart", gap.as_millis()),
            None => String::new(),
        };
        info!(
            "output {} W, {} var, {soc}{battery}, {lease}, {waiting} unacknowledged, {lost} lost{steps}",
            sample.output_w, sample.output_var
        );
    }
}

/// This start's boot nonce and a stream ID, from the OS.
///
/// The boot nonce is drawn fresh at every start, so no lease from before it
/// can count. It keeps 53 of the random bits ([`BootNonce::from_random`]), so
/// a host that holds it as a signed 64-bit integer, as Ignition does, or as a
/// double quotes back the same number. The stream ID is drawn too, but only a
/// new store takes it: one that kept records from before keeps their stream.
fn draw() -> Result<(BootNonce, u64), getrandom::Error> {
    Ok((BootNonce::from_random(getrandom::u64()?), getrandom::u64()?))
}

/// The options, or `None` for --help.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        upstream: String::from("127.0.0.1:7420"),
        site: String::from("bench-1"),
        store: PathBuf::from("telemetry.db"),
        capacity: CAPACITY,
        modbus: None,
    };
    let mut modbus = false;
    let mut address = None;
    let mut profile = None;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--upstream" => options.upstream = value()?,
            "--site" => options.site = value()?,
            "--store" => options.store = value()?.into(),
            "--capacity" => {
                options.capacity = value()?.parse().map_err(|e| format!("--capacity: {e}"))?
            }
            "--battery" => {
                modbus = match value()?.as_str() {
                    "internal" => false,
                    "modbus" => true,
                    other => return Err(format!("--battery: internal or modbus, not {other}")),
                }
            }
            "--modbus" => {
                let text = value()?;
                address = Some(
                    text.parse::<SocketAddr>()
                        .map_err(|e| format!("--modbus: {text}: {e} (an IP address and port)"))?,
                )
            }
            "--profile" => profile = Some(PathBuf::from(value()?)),
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    if options.capacity < 2 {
        return Err("--capacity: at least 2 samples".into());
    }
    if modbus {
        options.modbus = Some(ModbusOptions {
            address: address.unwrap_or(SocketAddr::from(([127, 0, 0, 1], 1502))),
            profile: profile.unwrap_or_else(|| PathBuf::from("profiles/sunspec.json")),
        });
    } else if address.is_some() || profile.is_some() {
        return Err("--modbus and --profile go with --battery modbus".into());
    }
    Ok(Some(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Result<Option<Options>, String> {
        parse(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn every_boot_nonce_drawn_fits_a_signed_64_bit_integer_and_a_double() {
        // From a full u64, each draw would be at or above 2^53 with odds of
        // 2047 in 2048, so 1,000 draws all below it can't be luck.
        for _ in 0..1_000 {
            let (nonce, _) = draw().unwrap();
            assert!(nonce.0 < BootNonce::LIMIT, "{:#x}", nonce.0);
            assert!(i64::try_from(nonce.0).is_ok());
            assert_eq!(nonce.0 as f64 as u64, nonce.0);
        }
    }

    #[test]
    fn the_battery_is_the_one_inside_the_gateway_unless_asked_for() {
        let o = options(&[]).unwrap().unwrap();
        assert_eq!(o.modbus, None);
        let o = options(&["--battery", "internal"]).unwrap().unwrap();
        assert_eq!(o.modbus, None);
        let o = options(&["--battery", "modbus"]).unwrap().unwrap();
        assert_eq!(
            o.modbus,
            Some(ModbusOptions {
                address: "127.0.0.1:1502".parse().unwrap(),
                profile: "profiles/sunspec.json".into(),
            })
        );
        let o = options(&[
            "--profile",
            "profiles/vendor-awkward.json",
            "--battery",
            "modbus",
            "--modbus",
            "127.0.0.1:1600",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            o.modbus,
            Some(ModbusOptions {
                address: "127.0.0.1:1600".parse().unwrap(),
                profile: "profiles/vendor-awkward.json".into(),
            })
        );
    }

    #[test]
    fn modbus_options_that_dont_make_sense_are_refused() {
        assert!(options(&["--battery", "tesla"]).is_err());
        assert!(options(&["--battery"]).is_err());
        assert!(options(&["--battery", "modbus", "--modbus", "localhost:1502"]).is_err());
        assert!(options(&["--battery", "modbus", "--modbus", "127.0.0.1"]).is_err());
        let e = options(&["--modbus", "127.0.0.1:1502"]).err().unwrap();
        assert!(e.contains("with --battery modbus"), "{e}");
        assert!(options(&["--profile", "p.json"]).is_err());
    }
}
