//! governor_gateway: the Linux service at the site. It keeps the link to the
//! primary host and the site's telemetry, and until milestone 5 moves site
//! control onto the node, it is the site controller too: it runs the core's
//! controller against a simulated battery: by default one inside the gateway,
//! or with `--battery modbus` the battery simulator in `sim/battery`, over
//! Modbus TCP. It reaches the primary host over Sparkplug B through a broker
//! unless `--uplink json` asks for the JSON-lines link.
//!
//!     cargo run -p governor_gateway -- [--uplink sparkplug|json] [--upstream ADDRESS]
//!         [--broker ADDRESS] [--certs DIR] [--group ID] [--primary-host ID]
//!         [--site NAME] [--store PATH] [--capacity SAMPLES]
//!         [--battery internal|modbus] [--modbus ADDRESS] [--profile PATH]
//!         [--plc ADDRESS] [--plc-unit ID] [--health PATH]
//!     cargo run -p governor_gateway -- --store-layouts
//!
//! Under systemd (deploy/governor-gateway.service) it speaks the notify
//! protocol, and SIGTERM stops it the way Ctrl-C does.

mod battery;
mod clock;
mod health;
mod link;
mod modbus;
mod plc;
mod service;
mod site;
mod sparkplug;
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
use governor_sparkplug::session::{Config as SessionConfig, Session};
use governor_sparkplug::topic::Id;
use governor_uplink::Sample;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::clock::Clock;
use crate::health::{ControlHealth, Meter};
use crate::link::{Link, Received};
use crate::site::{Report, Site};
use crate::store::Store;
use crate::telemetry::{Backlog, Behind, CAPACITY, Telemetry};

/// How often the control loop runs.
const PERIOD: Duration = Duration::from_millis(100);

/// How often the gateway records a telemetry sample, and logs where the site
/// stands.
const REPORT: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_gateway [--uplink sparkplug|json] [--upstream ADDRESS]
                        [--broker ADDRESS] [--certs DIR] [--group ID]
                        [--primary-host ID] [--site NAME] [--store PATH]
                        [--capacity SAMPLES] [--battery internal|modbus]
                        [--modbus ADDRESS] [--profile PATH] [--plc ADDRESS]
                        [--plc-unit ID] [--health PATH]
       governor_gateway --store-layouts
  --uplink    sparkplug, Sparkplug B over MQTT and TLS through a broker
              (the default), or json, JSON lines over TCP to the host
  --upstream  with --uplink json, the primary host, or its stand-in
              (default 127.0.0.1:7420)
  --broker    with Sparkplug, the broker's IP address and port
              (default 127.0.0.1:8883)
  --certs     with Sparkplug, the directory scripts/make-certs.sh made:
              ca.crt, and the site's NAME.crt and NAME.key (required)
  --group     with Sparkplug, the Sparkplug group (default bench)
  --primary-host  with Sparkplug, the host whose STATE must say online
              before the site is born and takes leases (default host)
  --site      this site's name, sent in each birth, and its Sparkplug edge
              node ID (default bench-1)
  --store     the telemetry store, made if it isn't there (default telemetry.db)
  --capacity  the most samples the store keeps, at least 2 (default 604800, a week)
  --battery   internal, a simulated battery inside the gateway (the default), or
              modbus, a battery behind its own controller over Modbus TCP, such
              as the battery simulator in sim/battery
  --modbus    with --battery modbus, the battery's IP address and port
              (default 127.0.0.1:1502)
  --profile   with --battery modbus, its register map, a device profile
              (default profiles/sunspec.json)
  --plc       the PLC's IP address and port, for Modbus TCP: the gateway writes
              the heartbeat the PLC's trip watches, every control step, and
              reads where the trip stands (none by default)
  --plc-unit  with --plc, the PLC's unit ID (default 1)
  --health    a file to rewrite every second with the gateway's health, for
              the updater: its process ID, the time, whether the link is
              streaming and when records were last acknowledged
  --store-layouts
              prints the telemetry store layouts this build reads and the one
              it writes, as JSON, and exits (the bundle's bundle.json says the
              same)";

/// What the command line asks for.
struct Options {
    uplink: UplinkOptions,
    site: String,
    store: PathBuf,
    capacity: usize,
    /// The battery over Modbus, or None for the one inside the gateway.
    modbus: Option<ModbusOptions>,
    /// The PLC over Modbus TCP, or None for no PLC.
    plc: Option<PlcOptions>,
    health: Option<PathBuf>,
}

/// Which way the site reaches the primary host.
#[derive(Debug, PartialEq, Eq)]
enum UplinkOptions {
    /// JSON lines over TCP, to this address.
    Json {
        upstream: String,
    },
    Sparkplug(SparkplugOptions),
}

#[derive(Debug, PartialEq, Eq)]
struct SparkplugOptions {
    broker: SocketAddr,
    certs: PathBuf,
    group: Id,
    /// The site's name, as Sparkplug's edge node ID.
    edge_node: Id,
    primary_host: Id,
}

/// The link the gateway runs, on a thread of its own.
enum Uplink {
    Json(Link),
    Sparkplug(sparkplug::Uplink),
}

#[derive(Debug, PartialEq, Eq)]
struct ModbusOptions {
    address: SocketAddr,
    profile: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct PlcOptions {
    address: SocketAddr,
    unit: u8,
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
    // The certificates are read at the start, so a missing or broken one
    // stops the gateway at once rather than failing every connection.
    let tls = match &options.uplink {
        UplinkOptions::Json { .. } => None,
        UplinkOptions::Sparkplug(sparkplug) => {
            let file = |name: &str| sparkplug.certs.join(name);
            let site = &options.site;
            match governor_mqtt::tls::client_config_from_files(
                &file("ca.crt"),
                &file(&format!("{site}.crt")),
                &file(&format!("{site}.key")),
            ) {
                Ok(config) => Some(config),
                Err(e) => {
                    eprintln!("governor_gateway: --certs: {e}");
                    return ExitCode::FAILURE;
                }
            }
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
                .and_then(|text| {
                    governor_node::profile::json::parse(&text).map_err(|e| e.to_string())
                });
            let map = match parsed {
                Ok(map) => map,
                Err(e) => {
                    let path = profile.display();
                    eprintln!("governor_gateway: can't use the device profile {path}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            info!(%address, profile = %map.name, unit = map.profile.unit_id, "driving the battery over Modbus TCP");
            let (battery, ends) = modbus::Battery::new();
            tokio::spawn(modbus::run(address, map, clock, PERIOD, ends));
            Site::with_modbus(boot_nonce, clock.now(), battery)
        }
    };
    let mut plc = options.plc.map(|PlcOptions { address, unit }| {
        info!(%address, unit, "writing the PLC's heartbeat over Modbus TCP");
        let (plc, ends) = plc::Plc::new();
        tokio::spawn(plc::run(address, unit, clock, PERIOD, ends));
        plc
    });
    let (lease_tx, mut lease_rx) = mpsc::channel(16);
    let (sequence_tx, sequence_rx) = watch::channel(None);
    // Where the lease stands, for the link's health reports.
    let (lease_health_tx, lease_health_rx) = watch::channel(ControlHealth::default());
    let health = Meter::new(lease_health_rx, clock);
    let link_status = health.status();
    // A minute of samples. If the link falls further behind than that, the
    // control loop drops the next ones and counts them.
    let (sample_tx, sample_rx) = mpsc::channel(64);
    let (backlog_tx, backlog_rx) = watch::channel(Backlog::default());
    let behind = Behind::default();
    let (stop_tx, stop_rx) = watch::channel(false);
    // Said by the link's thread once the link has finished.
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let link = match (options.uplink, tls) {
        (UplinkOptions::Sparkplug(sparkplug), Some(tls)) => {
            info!(broker = %sparkplug.broker, group = sparkplug.group.as_str(), primary_host = sparkplug.primary_host.as_str(), "the uplink is Sparkplug B");
            let edge_node = sparkplug.edge_node;
            let client_id = format!("{}-{}", sparkplug.group.as_str(), edge_node.as_str());
            Uplink::Sparkplug(sparkplug::Uplink {
                broker: sparkplug.broker,
                tls,
                client_id,
                session: Session::new(
                    SessionConfig {
                        group: sparkplug.group,
                        edge_node,
                        primary_host: Some(sparkplug.primary_host),
                        boot_nonce: boot_nonce.0,
                        stream: store.stream(),
                    },
                    0,
                ),
                clock,
                last_sequence: sequence_rx,
                leases: lease_tx,
                samples: sample_rx,
                stop: stop_rx,
                health,
            })
        }
        (UplinkOptions::Sparkplug(_), None) => {
            unreachable!("the certificates are read whenever the uplink is Sparkplug")
        }
        (UplinkOptions::Json { upstream }, _) => Uplink::Json(Link {
            upstream,
            site: options.site,
            boot_nonce,
            clock,
            rules: link::rules(link::CONFIG),
            last_sequence: sequence_rx,
            leases: lease_tx,
            samples: sample_rx,
            health,
        }),
    };
    let waits_to_stop = matches!(link, Uplink::Sparkplug(_));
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
                .spawn(move || {
                    match link {
                        Uplink::Json(link) => runtime.block_on(link.run(telemetry)),
                        Uplink::Sparkplug(uplink) => runtime.block_on(uplink.run(telemetry)),
                    }
                    let _ = done_tx.send(());
                })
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
        lease_health: lease_health_tx,
        renewed: None,
        falling_behind: false,
        last_step: None,
        widest_gap: None,
    };
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    // systemd stops a unit with SIGTERM: the same stop as Ctrl-C.
    let mut terminate =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(e) => {
                eprintln!("governor_gateway: can't take SIGTERM: {e}");
                return ExitCode::FAILURE;
            }
        };
    let notify = service::Notify::from_env();
    info!(
        boot_nonce = boot_nonce.0,
        systemd = notify.enabled(),
        "starting at 0 W, with no lease"
    );
    if let Err(e) = notify.send("READY=1") {
        warn!("can't tell systemd the gateway is ready: {e}");
    }

    loop {
        tokio::select! {
            _ = control.tick() => {
                let now = clock.now();
                reporter.stepped(now);
                site.step(now);
                if let Some(plc) = &mut plc {
                    plc.beat();
                }
            }
            Some(Received { lease, at }) = lease_rx.recv() => {
                // The lease counts from when the link received it.
                match site.offer(&lease, at) {
                    Ok(expires) => {
                        info!(
                            sequence = lease.sequence,
                            setpoint_w = lease.setpoint.0,
                            setpoint_var = lease.reactive.0,
                            "lease accepted, for {:.1} s",
                            expires.saturating_duration_since(clock.now()).as_secs_f32()
                        );
                        reporter.renewed = Some(at);
                        reporter.lease_changed(&site, plc.as_ref(), clock.now());
                    }
                    Err(why) => warn!(sequence = lease.sequence, ?why, "lease rejected"),
                }
                sequence_tx.send_replace(site.last_lease_sequence());
            }
            _ = report.tick() => {
                reporter.report(&site, plc.as_ref(), clock.now());
                // Both from the control loop, so a loop that has stopped
                // stops them too.
                let _ = notify.send("WATCHDOG=1");
                if let Some(path) = &options.health {
                    let status = *link_status.borrow();
                    let time_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |since| since.as_millis() as u64);
                    if let Err(e) = service::HealthFile::now(status, time_ms).write(path) {
                        warn!(path = %path.display(), "can't write the health file: {e}");
                    }
                }
            }
            stop = async {
                tokio::select! {
                    _ = &mut shutdown => "an interrupt",
                    _ = terminate.recv() => "SIGTERM",
                }
            } => {
                info!(by = stop, "stopping");
                let _ = notify.send("STOPPING=1");
                // The Sparkplug uplink publishes the NDEATH and disconnects,
                // for at most this long. The JSON-lines link takes no notice
                // and simply ends with the process, as it always has.
                stop_tx.send_replace(true);
                if waits_to_stop
                    && tokio::time::timeout(sparkplug::STOP_TIMEOUT, done_rx).await.is_err()
                {
                    warn!("the link didn't finish in time");
                }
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
    /// Where the lease stands, for the link's health reports, and when the
    /// controller last accepted one.
    lease_health: watch::Sender<ControlHealth>,
    renewed: Option<Instant>,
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

    /// Tells the link where the lease and the PLC stand now.
    fn lease_changed(&self, site: &Site, plc: Option<&plc::Plc>, now: Instant) {
        self.lease_health.send_replace(ControlHealth {
            state: ControlHealth::state_of(&site.lease_status(now)),
            renewed: self.renewed,
            plc: plc
                .and_then(|plc| plc.status(now))
                .map(|status| status.state),
        });
    }

    fn report(&mut self, site: &Site, plc: Option<&plc::Plc>, now: Instant) {
        self.lease_changed(site, plc, now);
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
        let plc = match plc.map(|plc| plc.status(now)) {
            None => String::new(),
            Some(Some(status)) => format!(", the PLC's trip is {}", status.state),
            Some(None) => ", the PLC isn't answering".to_string(),
        };
        // Nothing to say about the steps until two have been taken.
        let steps = match self.widest_gap.take() {
            Some(gap) => format!(", steps at most {} ms apart", gap.as_millis()),
            None => String::new(),
        };
        info!(
            "output {} W, {} var, {soc}{battery}{plc}, {lease}, {waiting} unacknowledged, {lost} lost{steps}",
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
        uplink: UplinkOptions::Json {
            upstream: String::from("127.0.0.1:7420"),
        },
        site: String::from("bench-1"),
        store: PathBuf::from("telemetry.db"),
        capacity: CAPACITY,
        modbus: None,
        plc: None,
        health: None,
    };
    let mut modbus = false;
    let mut address = None;
    let mut profile = None;
    let mut plc = None;
    let mut plc_unit = None;
    // Sparkplug unless `--uplink json` says otherwise. `--upstream` alone
    // doesn't choose JSON lines: it's refused, so a command line written
    // before Sparkplug was the default fails at once, saying what to add.
    let mut sparkplug = true;
    let mut upstream = None;
    let mut broker = None;
    let mut certs = None;
    let mut group = None;
    let mut primary_host = None;
    let id = |flag: &str, text: String| {
        Id::new(&text).map_err(|_| {
            format!("{flag}: {text:?} can't be a Sparkplug ID (not empty, and no '/', '+' or '#')")
        })
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--uplink" => {
                sparkplug = match value()?.as_str() {
                    "json" => false,
                    "sparkplug" => true,
                    other => return Err(format!("--uplink: json or sparkplug, not {other}")),
                }
            }
            "--upstream" => upstream = Some(value()?),
            "--broker" => {
                let text = value()?;
                broker = Some(
                    text.parse::<SocketAddr>()
                        .map_err(|e| format!("--broker: {text}: {e} (an IP address and port)"))?,
                )
            }
            "--certs" => certs = Some(PathBuf::from(value()?)),
            "--group" => group = Some(id("--group", value()?)?),
            "--primary-host" => primary_host = Some(id("--primary-host", value()?)?),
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
            "--plc" => {
                let text = value()?;
                plc = Some(
                    text.parse::<SocketAddr>()
                        .map_err(|e| format!("--plc: {text}: {e} (an IP address and port)"))?,
                )
            }
            "--plc-unit" => {
                let text = value()?;
                plc_unit = Some(
                    text.parse::<u8>()
                        .ok()
                        .filter(|unit| (1..=247).contains(unit))
                        .ok_or(format!("--plc-unit: {text}: a unit ID from 1 to 247"))?,
                )
            }
            "--health" => options.health = Some(PathBuf::from(value()?)),
            "--store-layouts" => {
                // Asked of a build, by the tool that packs it: nothing else runs.
                println!(
                    "{{\"reads\":[{}],\"writes\":{}}}",
                    (1..=store::VERSION)
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                    store::VERSION
                );
                std::process::exit(0);
            }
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
    match (plc, plc_unit) {
        (Some(address), unit) => {
            options.plc = Some(PlcOptions {
                address,
                unit: unit.unwrap_or(1),
            })
        }
        (None, Some(_)) => return Err("--plc-unit goes with --plc".into()),
        (None, None) => {}
    }
    if sparkplug {
        if upstream.is_some() {
            return Err(
                "--upstream goes with --uplink json (the uplink is Sparkplug unless --uplink json says otherwise)"
                    .into(),
            );
        }
        options.uplink = UplinkOptions::Sparkplug(SparkplugOptions {
            broker: broker.unwrap_or(SocketAddr::from(([127, 0, 0, 1], 8883))),
            certs: certs.ok_or(
                "the Sparkplug uplink, the default, needs --certs DIR (or --uplink json for JSON lines)",
            )?,
            group: group.unwrap_or_else(|| Id::new("bench").unwrap()),
            edge_node: id("--site", options.site.clone())?,
            primary_host: primary_host.unwrap_or_else(|| Id::new("host").unwrap()),
        });
    } else if broker.is_some() || certs.is_some() || group.is_some() || primary_host.is_some() {
        return Err(
            "--broker, --certs, --group and --primary-host go with the Sparkplug uplink, not --uplink json"
                .into(),
        );
    } else if let Some(upstream) = upstream {
        options.uplink = UplinkOptions::Json { upstream };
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
        let o = options(&["--certs", "c"]).unwrap().unwrap();
        assert_eq!(o.modbus, None);
        let o = options(&["--uplink", "json", "--battery", "internal"]);
        assert_eq!(o.unwrap().unwrap().modbus, None);
        let o = options(&["--uplink", "json", "--battery", "modbus"])
            .unwrap()
            .unwrap();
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
            "--certs",
            "c",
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
    fn the_uplink_is_sparkplug_unless_json_lines_are_asked_for() {
        let id = |text: &str| Id::new(text).unwrap();
        let sparkplug = UplinkOptions::Sparkplug(SparkplugOptions {
            broker: "127.0.0.1:8883".parse().unwrap(),
            certs: "/tmp/certs".into(),
            group: id("bench"),
            edge_node: id("bench-1"),
            primary_host: id("host"),
        });
        let o = options(&["--certs", "/tmp/certs"]);
        assert_eq!(o.unwrap().unwrap().uplink, sparkplug);
        let o = options(&["--uplink", "sparkplug", "--certs", "/tmp/certs"]);
        assert_eq!(o.unwrap().unwrap().uplink, sparkplug);
        let json = |upstream: &str| UplinkOptions::Json {
            upstream: upstream.into(),
        };
        let o = options(&["--uplink", "json"]);
        assert_eq!(o.unwrap().unwrap().uplink, json("127.0.0.1:7420"));
        let o = options(&["--uplink", "json", "--upstream", "10.0.0.2:7000"]);
        assert_eq!(o.unwrap().unwrap().uplink, json("10.0.0.2:7000"));
        let o = options(&["--upstream", "10.0.0.2:7000", "--uplink", "json"]);
        assert_eq!(o.unwrap().unwrap().uplink, json("10.0.0.2:7000"));
        // The last --uplink counts, as the last of any option does.
        let o = options(&[
            "--uplink",
            "json",
            "--uplink",
            "sparkplug",
            "--certs",
            "/tmp/certs",
        ]);
        assert_eq!(o.unwrap().unwrap().uplink, sparkplug);
    }

    #[test]
    fn a_command_line_from_before_sparkplug_was_the_default_is_refused_saying_why() {
        let e = options(&[]).err().unwrap();
        assert!(
            e.contains("needs --certs") && e.contains("--uplink json"),
            "{e}"
        );
        let e = options(&["--store", "t.db"]).err().unwrap();
        assert!(
            e.contains("needs --certs") && e.contains("--uplink json"),
            "{e}"
        );
        let e = options(&["--upstream", "127.0.0.1:7421"]).err().unwrap();
        assert!(e.contains("--upstream goes with --uplink json"), "{e}");
    }

    #[test]
    fn sparkplug_takes_a_broker_certificates_a_group_and_a_primary_host() {
        let id = |text: &str| Id::new(text).unwrap();
        let o = options(&[
            "--site",
            "site-7",
            "--primary-host",
            "ignition",
            "--uplink",
            "sparkplug",
            "--group",
            "plant",
            "--broker",
            "127.0.0.1:18883",
            "--certs",
            "c",
        ]);
        assert_eq!(
            o.unwrap().unwrap().uplink,
            UplinkOptions::Sparkplug(SparkplugOptions {
                broker: "127.0.0.1:18883".parse().unwrap(),
                certs: "c".into(),
                group: id("plant"),
                edge_node: id("site-7"),
                primary_host: id("ignition"),
            })
        );
    }

    #[test]
    fn uplink_options_that_dont_make_sense_are_refused() {
        let refused = |args: &[&str], why: &str| {
            let e = options(args).err().unwrap();
            assert!(e.contains(why), "{args:?}: {e}");
        };
        refused(&["--uplink", "mqtt"], "json or sparkplug");
        refused(&["--uplink", "sparkplug"], "needs --certs");
        refused(
            &["--uplink", "sparkplug", "--certs", "c", "--upstream", "x:1"],
            "--upstream goes with",
        );
        for flag in ["--broker", "--certs", "--group", "--primary-host"] {
            let value = if flag == "--broker" {
                "127.0.0.1:8883"
            } else {
                "x"
            };
            refused(
                &["--uplink", "json", flag, value],
                "go with the Sparkplug uplink",
            );
        }
        refused(
            &[
                "--uplink",
                "sparkplug",
                "--certs",
                "c",
                "--broker",
                "localhost:8883",
            ],
            "an IP address and port",
        );
        for bad in ["", "a/b", "a+b", "a#b"] {
            refused(
                &["--uplink", "sparkplug", "--certs", "c", "--group", bad],
                "--group",
            );
            refused(
                &[
                    "--uplink",
                    "sparkplug",
                    "--certs",
                    "c",
                    "--primary-host",
                    bad,
                ],
                "--primary-host",
            );
            refused(
                &["--uplink", "sparkplug", "--certs", "c", "--site", bad],
                "--site",
            );
        }
        // A site name Sparkplug can't take is still fine over JSON lines.
        assert!(options(&["--uplink", "json", "--site", "a/b"]).is_ok());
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

    #[test]
    fn the_plc_is_left_alone_unless_asked_for() {
        let o = options(&["--uplink", "json"]).unwrap().unwrap();
        assert_eq!(o.plc, None);
        let o = options(&["--uplink", "json", "--plc", "10.0.0.20:502"]);
        assert_eq!(
            o.unwrap().unwrap().plc,
            Some(PlcOptions {
                address: "10.0.0.20:502".parse().unwrap(),
                unit: 1,
            })
        );
        let o = options(&[
            "--uplink",
            "json",
            "--plc-unit",
            "7",
            "--plc",
            "127.0.0.1:1503",
        ]);
        assert_eq!(o.unwrap().unwrap().plc.map(|p| p.unit), Some(7));
        // It goes with either battery.
        let o = options(&[
            "--uplink",
            "json",
            "--battery",
            "modbus",
            "--plc",
            "127.0.0.1:1503",
        ]);
        let o = o.unwrap().unwrap();
        assert!(o.modbus.is_some() && o.plc.is_some());
    }

    #[test]
    fn plc_options_that_dont_make_sense_are_refused() {
        let refused = |args: &[&str], why: &str| {
            let mut all = vec!["--uplink", "json"];
            all.extend_from_slice(args);
            let e = options(&all).err().unwrap();
            assert!(e.contains(why), "{args:?}: {e}");
        };
        refused(&["--plc"], "needs a value");
        refused(&["--plc", "localhost:502"], "an IP address and port");
        refused(&["--plc", "10.0.0.20"], "an IP address and port");
        refused(&["--plc-unit", "1"], "--plc-unit goes with --plc");
        for bad in ["0", "248", "256", "-1", "one"] {
            refused(&["--plc", "10.0.0.20:502", "--plc-unit", bad], "1 to 247");
        }
    }
}
