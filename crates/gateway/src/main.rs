//! governor_gateway: the Linux service at the site. It keeps the link to the
//! primary host, the host's session and the site's telemetry, and relays the
//! host's leases to the node, the site controller, over the node's serial
//! link, reading the node's telemetry back ([`node`]). The node drives the
//! battery and writes the PLC's heartbeat. By default the node is one inside
//! the gateway, with a simulated battery; `--node` reaches one over RTU on a
//! TCP stream (QEMU's COM3) or a serial port. It reaches the primary host
//! over Sparkplug B through a broker unless `--uplink json` asks for the
//! JSON-lines link, or `--uplink dnp3` for a DNP3 master, which takes
//! telemetry and gives no leases ([`dnp3`]).
//!
//!     cargo run -p governor_gateway -- [--uplink sparkplug|json|dnp3] [--upstream ADDRESS]
//!         [--broker ADDRESS] [--certs DIR] [--group ID] [--primary-host ID]
//!         [--dnp3 dial:ADDRESS|listen:ADDRESS|DEVICE] [--dnp3-address N]
//!         [--dnp3-master N] [--dnp3-baud BAUD] [--dnp3-parity N|E|O]
//!         [--site NAME] [--store PATH] [--capacity SAMPLES]
//!         [--node internal|tcp:ADDRESS|DEVICE] [--node-baud BAUD]
//!         [--node-parity E|O|N] [--health PATH] [--node-restart PATH]
//!     cargo run -p governor_gateway -- --store-layouts
//!
//! Under systemd (deploy/governor-gateway.service) it speaks the notify
//! protocol, and SIGTERM stops it the way Ctrl-C does.

mod attest;
mod clock;
mod dnp3;
mod health;
mod link;
mod node;
mod serial;
mod service;
mod sparkplug;
mod store;
mod telemetry;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_core::lease::{BootNonce, Lease, LeaseStatus};
use governor_core::outbox::Storage;
use governor_core::time::Instant;
use governor_modbus::rtu::line::{Format, Parity};
use governor_node::link::master::{Event, Restart};
use governor_node::link::{self as node_link, BootRecord, Telemetry as NodeTelemetry};
use governor_sparkplug::session::{Config as SessionConfig, Session};
use governor_sparkplug::topic::Id;
use governor_uplink::{PlcState, Sample};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::clock::Clock;
use crate::health::{ControlHealth, Meter};
use crate::link::{Link, Received};
use crate::node::Wire;
use crate::store::Store;
use crate::telemetry::{Backlog, Behind, CAPACITY, Telemetry};

/// How often the node inside the gateway steps.
const PERIOD: Duration = governor_node::site::PERIOD;

/// How old the node's telemetry may be and still count as where the site
/// stands: five reads.
const STALE: Duration = Duration::from_secs(1);

/// How often the gateway says it's still waiting for the node's first
/// telemetry.
const WAITING: Duration = Duration::from_secs(5);

/// How often the gateway records a telemetry sample, and logs where the site
/// stands.
const REPORT: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_gateway [--uplink sparkplug|json|dnp3] [--upstream ADDRESS]
                        [--broker ADDRESS] [--certs DIR] [--group ID]
                        [--primary-host ID]
                        [--dnp3 dial:ADDRESS|listen:ADDRESS|DEVICE]
                        [--dnp3-address N] [--dnp3-master N]
                        [--dnp3-baud BAUD] [--dnp3-parity N|E|O]
                        [--site NAME] [--store PATH]
                        [--capacity SAMPLES]
                        [--node internal|tcp:ADDRESS|DEVICE] [--node-baud BAUD]
                        [--node-parity E|O|N] [--health PATH]
                        [--node-restart PATH] [--attest DIR]
                        [--attest-key FILE] [--attest-pcr7 HEX]
                        [--attest-require]
       governor_gateway --store-layouts
  --uplink    sparkplug, Sparkplug B over MQTT and TLS through a broker
              (the default); json, JSON lines over TCP to the host; or dnp3,
              the site as a DNP3 outstation to a master, for telemetry only:
              no lease comes over DNP3, so the node holds the battery at 0 W
  --upstream  with --uplink json, the primary host, or its stand-in
              (default 127.0.0.1:7420)
  --broker    with Sparkplug, the broker's IP address and port
              (default 127.0.0.1:8883)
  --certs     with Sparkplug, the directory scripts/make-certs.sh made:
              ca.crt, and the site's NAME.crt and NAME.key (required)
  --group     with Sparkplug, the Sparkplug group (default bench)
  --primary-host  with Sparkplug, the host whose STATE must say online
              before the site is born and takes leases (default host)
  --dnp3      with DNP3, where the master is: dial:ADDRESS, the site connects
              to it (an IP address and port); listen:ADDRESS, the site waits
              for it on a loopback address, for a tunnel that ends here (a
              new connection replaces the old); or a serial device on this
              host, such as /dev/ttyUSB0 (required)
  --dnp3-address
              with DNP3, the outstation's link address (default 1024)
  --dnp3-master
              with DNP3, the master's link address (default 1)
  --dnp3-baud with a serial device for DNP3, the line's speed (default 19200)
  --dnp3-parity
              with a serial device for DNP3, the parity, with one stop bit:
              N (the default), E or O
  --site      this site's name, sent in each birth, and its Sparkplug edge
              node ID (default bench-1)
  --store     the telemetry store, made if it isn't there (default telemetry.db)
  --capacity  the most samples the store keeps, at least 2 (default 604800, a week)
  --node      where the node is, the site controller the gateway relays leases
              to: internal, the node inside the gateway with a simulated
              battery (the default); tcp:ADDRESS, Modbus RTU on a TCP stream,
              such as QEMU's COM3 (an IP address and port); a serial
              device, such as /dev/ttyS2, the link itself; or
              vfio:DDDD:BB:DD.F, the PSE's IPC mailbox, a PCI function bound
              to vfio-pci, such as vfio:0000:00:1d.0 (not with --attest)
  --node-baud with a serial device, the link's speed (default 19200)
  --node-parity
              with a serial device, the link's parity: E (the default) or O
              with one stop bit, or N with two, as Modbus RTU has it
  --health    a file to rewrite every second with the gateway's health, for
              the updater: its process ID, the time, whether the link is
              streaming, when records were last acknowledged, and what the
              node said of its start: its boot nonce, the kernel it runs and
              how old its telemetry is
  --node-restart
              a file the updater writes with the node's boot nonce, 16 hex
              digits, to have the node start again; the gateway takes it
              (removes it) within a second, and asks the node only if the
              nonce is the node's current one, so a request made before a
              restart can't cause a second
  --attest    the directory the node boots from (the netboot root's governor
              directory, with the slots a and b): the gateway leaves a fresh
              nonce there for each start of the node, reads the TPM quote the
              loader took over it, and checks it (docs/attestation.md); the
              result goes in the log and the health file
  --attest-key
              with --attest, a file holding the node's attestation key, 128
              hex digits (x then y), as the health file reports it: a quote
              signed by any other key is refused
  --attest-pcr7
              with --attest, PCR 7 as the box's Secure Boot state leaves it,
              64 hex digits: a quote with any other value is refused
  --attest-require
              with --attest, --attest-key and --attest-pcr7, relays no lease
              to a start of the node whose quote wasn't verified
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
    node: Wire,
    health: Option<PathBuf>,
    node_restart: Option<PathBuf>,
    attest: Option<AttestOptions>,
}

/// What `--attest` and the options with it ask for.
#[derive(Debug, PartialEq, Eq)]
struct AttestOptions {
    root: PathBuf,
    key: Option<PathBuf>,
    pcr7: Option<[u8; 32]>,
    require: bool,
}

/// Which way the site reaches the primary host.
#[derive(Debug, PartialEq, Eq)]
enum UplinkOptions {
    /// JSON lines over TCP, to this address.
    Json {
        upstream: String,
    },
    Sparkplug(SparkplugOptions),
    Dnp3(Dnp3Options),
}

#[derive(Debug, PartialEq, Eq)]
struct Dnp3Options {
    endpoint: dnp3::Endpoint,
    /// The outstation's link address, and the master's.
    address: u16,
    master: u16,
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
    Dnp3(dnp3::Uplink),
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
        UplinkOptions::Json { .. } | UplinkOptions::Dnp3(_) => None,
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
    // The attestation's pins are read, and a nonce left for the node's next
    // start, before anything else: a wrong path stops the gateway at once.
    let gate = match &options.attest {
        None => None,
        Some(a) => match attest::Gate::open(&a.root, a.key.as_deref(), a.pcr7, a.require) {
            Ok(gate) => Some(gate),
            Err(e) => {
                eprintln!("governor_gateway: {e}");
                return ExitCode::FAILURE;
            }
        },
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
    let now = clock.now();
    let internal = (options.node == Wire::Internal).then(|| node::internal(boot_nonce, now));
    let port = match node::open(&options.node, internal.clone(), now) {
        Ok(port) => port,
        Err(e) => {
            eprintln!("governor_gateway: --node {}: {e}", options.node);
            return ExitCode::FAILURE;
        }
    };
    if let Some(internal) = internal {
        tokio::spawn(node::step(internal, clock, PERIOD));
    }
    info!(node = %options.node, "relaying leases to the node");
    let (to_node, node_leases) = mpsc::channel(16);
    let (node_tx, mut node_rx) = mpsc::channel(16);
    let (restart_tx, node_restarts) = mpsc::channel(4);
    let mut node_config = node::config(&options.node);
    node_config.attest = gate.is_some();
    tokio::spawn(node::run(
        port,
        node_config,
        clock,
        node_leases,
        node_restarts,
        node_tx,
    ));
    // What the node last said of its start, and what became of the last
    // restart asked of it: both for the health file.
    let mut node_boot: Option<(BootNonce, BootRecord)> = None;
    let mut last_restart: Option<service::RestartRecord> = None;
    // What the gateway made of the node's attestation: the start it was
    // for, the report, and whether it was verified.
    let mut node_attest: Option<(BootNonce, attest::Report, bool)> = None;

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
    if let Err(e) = notify.send("READY=1") {
        warn!("can't tell systemd the gateway is ready: {e}");
    }

    // The host's leases must quote the node's nonce, so the uplink starts
    // once the node has said what it is. The node inside the gateway was
    // given this start's.
    let mut waiting = tokio::time::interval(WAITING);
    waiting.tick().await;
    let first = loop {
        tokio::select! {
            event = node_rx.recv() => match event {
                Some((Event::Telemetry(t), at)) => break (t, at),
                Some((Event::Boot { nonce, record }, _)) => {
                    info!(nonce = nonce.0, source = %record.source, fallback = record.fallback, version = %record.version(), "the node's start");
                    node_boot = Some((nonce, record));
                }
                Some((Event::Attestation { nonce, attestation }, _)) => {
                    node_attest = attested(gate.as_ref(), nonce, &attestation);
                }
                Some((event, _)) => warn!(?event, "the node, before its first telemetry"),
                None => {
                    eprintln!("governor_gateway: the node's link stopped");
                    return ExitCode::FAILURE;
                }
            },
            _ = waiting.tick() => {
                info!(node = %options.node, "waiting for the node's first telemetry");
                let _ = notify.send("WATCHDOG=1");
            }
            stop = async {
                tokio::select! {
                    _ = &mut shutdown => "an interrupt",
                    _ = terminate.recv() => "SIGTERM",
                }
            } => {
                info!(by = stop, "stopping, before the node answered");
                return ExitCode::SUCCESS;
            }
        }
    };
    let boot_nonce = first.0.boot_nonce;
    let (lease_tx, mut lease_rx) = mpsc::channel(16);
    let (sequence_tx, sequence_rx) = watch::channel(first.0.last_sequence);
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
        (UplinkOptions::Dnp3(options), _) => {
            info!(
                endpoint = %options.endpoint,
                address = options.address,
                master = options.master,
                "the uplink is DNP3, for telemetry only: no lease reaches the node, which holds the battery at 0 W"
            );
            Uplink::Dnp3(dnp3::Uplink::new(
                options.endpoint,
                options.address,
                options.master,
                clock,
                sample_rx,
                lease_tx,
                health,
            ))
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
                        Uplink::Dnp3(uplink) => runtime.block_on(uplink.run(telemetry)),
                    }
                    let _ = done_tx.send(());
                })
        });
    if let Err(e) = spawned {
        eprintln!("governor_gateway: can't start the link: {e}");
        return ExitCode::FAILURE;
    }

    let mut report = tokio::time::interval(REPORT);
    let mut reporter = Reporter {
        samples: sample_tx,
        behind,
        backlog: backlog_rx,
        lease_health: lease_health_tx,
        renewed: None,
        falling_behind: false,
        silent: false,
        node: Some(first),
    };
    // The leases relayed and not yet settled, for the log and the health.
    let mut relaying: Vec<Received> = Vec::new();
    // When a withheld lease was last logged, so a start that stays
    // unverified logs one line every few seconds, not one a lease.
    let mut withheld: Option<Instant> = None;
    info!(
        boot_nonce = boot_nonce.0,
        systemd = notify.enabled(),
        "the node answered: starting the uplink"
    );

    loop {
        tokio::select! {
            Some(received) = lease_rx.recv() => {
                let verified = node_attest
                    .as_ref()
                    .is_some_and(|(nonce, _, verified)| *nonce == boot_nonce && *verified);
                if gate.as_ref().is_some_and(|g| g.require) && !verified {
                    // The fail-safe behavior: a start that isn't known to
                    // run one of our kernels under our Secure Boot state is
                    // given no lease, so its own limits hold it.
                    let now = clock.now();
                    if withheld.is_none_or(|t| now.saturating_duration_since(t) >= WAITING) {
                        warn!(sequence = received.lease.sequence, "lease withheld: the node's start isn't verified");
                        withheld = Some(now);
                    }
                } else {
                relaying.retain(|r| r.lease.sequence != received.lease.sequence);
                relaying.push(Received { lease: received.lease, at: received.at });
                if relaying.len() > 16 {
                    relaying.remove(0);
                }
                if to_node.try_send(received).is_err() {
                    warn!("the node's link is behind: a lease was dropped");
                }
                }
            }
            Some((event, at)) = node_rx.recv() => {
                let settled = |relaying: &mut Vec<Received>, sequence: u32| {
                    relaying
                        .iter()
                        .position(|r| r.lease.sequence == sequence)
                        .map(|i| relaying.remove(i))
                };
                match event {
                    Event::Telemetry(t) => {
                        sequence_tx.send_replace(t.last_sequence);
                        reporter.node = Some((t, at));
                        reporter.lease_changed(at);
                    }
                    Event::Accepted { sequence } => {
                        let held = settled(&mut relaying, sequence);
                        let left = held.and_then(|r| {
                            r.lease.duration.checked_sub(at.saturating_duration_since(r.at))
                        });
                        let lease: Option<Lease> = held.map(|r| r.lease);
                        info!(
                            sequence,
                            setpoint_w = lease.map(|l| l.setpoint.0),
                            setpoint_var = lease.map(|l| l.reactive.0),
                            "lease accepted, for {:.1} s",
                            left.unwrap_or_default().as_secs_f32()
                        );
                        if let Some(r) = held {
                            reporter.renewed = Some(r.at);
                        }
                        reporter.lease_changed(at);
                    }
                    Event::Refused { sequence, why } => {
                        settled(&mut relaying, sequence);
                        match why {
                            Some(why) => warn!(sequence, ?why, "lease rejected"),
                            None => warn!(sequence, "lease rejected: the node refused the write"),
                        }
                    }
                    Event::Expired { sequence } => {
                        settled(&mut relaying, sequence);
                        warn!(sequence, "lease rejected: nothing of it was left to relay");
                    }
                    Event::Unconfirmed { sequence } => {
                        settled(&mut relaying, sequence);
                        warn!(sequence, "the node didn't answer the lease, and doesn't hold it");
                    }
                    Event::Restarted { was, now } => {
                        // The host's session quotes the old nonce: a new
                        // start of the gateway starts a new one.
                        warn!(was = was.0, now = now.0, "the node started again: stopping, to start again with it");
                        let _ = notify.send("STOPPING=1");
                        stop_tx.send_replace(true);
                        if waits_to_stop
                            && tokio::time::timeout(sparkplug::STOP_TIMEOUT, done_rx).await.is_err()
                        {
                            warn!("the link didn't finish in time");
                        }
                        return ExitCode::FAILURE;
                    }
                    Event::Boot { nonce, record } => {
                        info!(nonce = nonce.0, source = %record.source, fallback = record.fallback, version = %record.version(), "the node's start");
                        node_boot = Some((nonce, record));
                    }
                    Event::Restart { nonce, outcome } => {
                        let outcome = match outcome {
                            Restart::Taken => {
                                info!(nonce = nonce.0, "the node took the restart request");
                                "taken"
                            }
                            Restart::Refused(code) => {
                                warn!(nonce = nonce.0, ?code, "the node refused the restart request");
                                "refused"
                            }
                            Restart::Unanswered => {
                                warn!(nonce = nonce.0, "the node didn't answer the restart request");
                                "unanswered"
                            }
                        };
                        last_restart = Some(service::RestartRecord {
                            boot_nonce: service::nonce_text(nonce),
                            outcome,
                        });
                    }
                    Event::Attestation { nonce, attestation } => {
                        node_attest = attested(gate.as_ref(), nonce, &attestation);
                    }
                    Event::Fault(fault) => warn!(?fault, "the node's reply"),
                }
            }
            _ = report.tick() => {
                reporter.report(clock.now());
                // Both from the control loop, so a loop that has stopped
                // stops them too.
                let _ = notify.send("WATCHDOG=1");
                let current = reporter.node.map(|(t, _)| t.boot_nonce);
                if let Some(path) = &options.node_restart {
                    match service::take_restart(path) {
                        None => {}
                        Some(Err(e)) => warn!(path = %path.display(), "a restart request the gateway can't read: {e}"),
                        Some(Ok(nonce)) if Some(nonce) == current => {
                            info!(nonce = nonce.0, "asking the node to start again");
                            let outcome = match restart_tx.try_send(nonce) {
                                Ok(()) => "sent",
                                Err(_) => "unanswered",
                            };
                            last_restart = Some(service::RestartRecord {
                                boot_nonce: service::nonce_text(nonce),
                                outcome,
                            });
                        }
                        Some(Ok(nonce)) => {
                            warn!(nonce = nonce.0, now = current.map(|n| n.0), "a restart request for another start of the node: ignored");
                            last_restart = Some(service::RestartRecord {
                                boot_nonce: service::nonce_text(nonce),
                                outcome: "stale",
                            });
                        }
                    }
                }
                if let Some(path) = &options.health {
                    let status = *link_status.borrow();
                    let time_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |since| since.as_millis() as u64);
                    let node = reporter.node.map(|(t, at)| service::NodeHealth {
                        boot_nonce: service::nonce_text(t.boot_nonce),
                        boot: node_boot
                            .as_ref()
                            .filter(|(nonce, _)| *nonce == t.boot_nonce)
                            .map(|(_, record)| service::NodeBoot::of(record)),
                        telemetry_age_ms: clock.now().saturating_duration_since(at).as_millis() as u64,
                        restart: last_restart.clone(),
                        attestation: node_attest
                            .as_ref()
                            .filter(|(nonce, _, _)| *nonce == t.boot_nonce)
                            .map(|(_, report, _)| report.clone()),
                    });
                    if let Err(e) = service::HealthFile::now(status, time_ms, node).write(path) {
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
/// where the site stands, both from the node's telemetry.
struct Reporter {
    samples: mpsc::Sender<Sample>,
    /// Where the control loop counts samples that didn't fit in the channel.
    behind: Behind,
    backlog: watch::Receiver<Backlog>,
    /// Where the lease stands, for the link's health reports, and when the
    /// node last accepted one.
    lease_health: watch::Sender<ControlHealth>,
    renewed: Option<Instant>,
    /// Whether the last sample didn't fit, so each streak is logged once.
    falling_behind: bool,
    /// Whether the node's telemetry had gone stale at the last report, so
    /// each silence is logged once.
    silent: bool,
    /// The node's latest telemetry, and when it was read.
    node: Option<(NodeTelemetry, Instant)>,
}

/// The PLC's trip, from a fresh reading the node reports.
fn plc_state(plc: &node_link::Plc) -> Option<PlcState> {
    match plc {
        node_link::Plc::Fresh(status) => PlcState::from_code(status.trip.code()),
        node_link::Plc::Absent | node_link::Plc::Silent => None,
    }
}

impl Reporter {
    /// The node's telemetry, if it's fresh at `now`.
    fn fresh(&self, now: Instant) -> Option<&NodeTelemetry> {
        self.node
            .as_ref()
            .filter(|(_, at)| now.saturating_duration_since(*at) <= STALE)
            .map(|(t, _)| t)
    }

    /// Tells the link where the lease and the PLC stand now. With no fresh
    /// telemetry the lease's state is the last the node reported, and the
    /// PLC's is unknown.
    fn lease_changed(&self, now: Instant) {
        let state = self
            .node
            .as_ref()
            .map_or(LeaseStatus::NeverHeld, |(t, _)| t.lease);
        self.lease_health.send_replace(ControlHealth {
            state: ControlHealth::state_of(&state),
            renewed: self.renewed,
            plc: self.fresh(now).and_then(|t| plc_state(&t.plc)),
        });
    }

    fn report(&mut self, now: Instant) {
        self.lease_changed(now);
        let Some(t) = self.fresh(now).copied() else {
            if !std::mem::replace(&mut self.silent, true) {
                warn!("the node isn't answering: no samples until it does");
            }
            return;
        };
        if std::mem::take(&mut self.silent) {
            info!("the node is answering again");
        }
        let sample = Sample {
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64),
            output_w: t.output_w,
            output_var: t.output_var,
            // 0 only for a battery on the field bus not read yet.
            soc_permille: t.soc.map_or(0, |soc| soc.permille()),
            lease_w: match t.lease {
                LeaseStatus::Valid { setpoint, .. } => Some(setpoint.0),
                _ => None,
            },
            lease_var: match t.lease {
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
        let lease = match t.lease {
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
        let soc = match t.soc {
            Some(soc) => format!("soc {:.1} %", f64::from(soc.permille()) / 10.0),
            None => "soc unknown".to_string(),
        };
        let battery = match t.battery {
            node_link::Battery::Simulated => String::new(),
            node_link::Battery::Fresh {
                output_w,
                output_var,
            } => format!(", the battery reads {output_w} W and {output_var} var"),
            node_link::Battery::Silent => ", the battery isn't answering".to_string(),
        };
        let plc = match t.plc {
            node_link::Plc::Absent => String::new(),
            node_link::Plc::Fresh(status) => match PlcState::from_code(status.trip.code()) {
                Some(state) => format!(", the PLC's trip is {state}"),
                None => String::new(),
            },
            node_link::Plc::Silent => ", the PLC isn't answering".to_string(),
        };
        info!(
            "output {} W, {} var, {soc}{battery}{plc}, {lease}, {waiting} unacknowledged, {lost} lost, steps at most {} ms apart",
            sample.output_w, sample.output_var, t.widest_step_ms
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

/// The speeds the link takes over a serial port.
const BAUDS: [u32; 8] = [1200, 2400, 4800, 9600, 19_200, 38_400, 57_600, 115_200];

/// Where `--node` says the node is. A serial device's format is set once
/// every option is read.
/// Checks a start's attestation and logs the verdict: the report and
/// whether it was verified, for the health file and the lease gate.
fn attested(
    gate: Option<&attest::Gate>,
    nonce: BootNonce,
    attestation: &node_link::Attestation,
) -> Option<(BootNonce, attest::Report, bool)> {
    let Some(gate) = gate else {
        warn!(
            nonce = nonce.0,
            "an attestation the gateway didn't ask for: ignored"
        );
        return None;
    };
    let (verdict, rotated) = gate.check(nonce, attestation);
    match &verdict {
        attest::Verdict::Verified { slots } => {
            info!(nonce = nonce.0, slots = %slots, "the node's start is verified")
        }
        attest::Verdict::Unpinned { slots, missing } => warn!(
            nonce = nonce.0,
            slots = %slots,
            "the node's quote holds, but isn't verified: {missing} not pinned"
        ),
        attest::Verdict::Refused(why) => {
            warn!(nonce = nonce.0, "the node's attestation is refused: {why}")
        }
    }
    if let Err(e) = rotated {
        warn!("can't leave a fresh nonce for the node's next start: {e}");
    }
    let verified = verdict.verified();
    Some((
        nonce,
        attest::Report::of(nonce, attestation, &verdict),
        verified,
    ))
}

/// Where `--dnp3` says the master is.
fn parse_dnp3(text: &str) -> Result<dnp3::Endpoint, String> {
    let address = |text: &str| {
        text.parse::<SocketAddr>()
            .map_err(|e| format!("--dnp3: {text}: {e} (an IP address and port)"))
    };
    if let Some(text) = text.strip_prefix("dial:") {
        return address(text).map(dnp3::Endpoint::Dial);
    }
    if let Some(text) = text.strip_prefix("listen:") {
        let address = address(text)?;
        if !address.ip().is_loopback() {
            return Err(format!(
                "--dnp3: listen:{address}: a loopback address only (127.0.0.1 or [::1]): the site accepts no connection from outside, so a master reaches a listener through a tunnel that ends here"
            ));
        }
        return Ok(dnp3::Endpoint::Listen(address));
    }
    if text.starts_with('/') {
        return Ok(dnp3::Endpoint::Serial {
            path: PathBuf::from(text),
            format: dnp3::SERIAL,
        });
    }
    Err(format!(
        "--dnp3: dial:ADDRESS, listen:ADDRESS or a serial device's path, not {text}"
    ))
}

/// A DNP3 link address from `flag`: not one of the reserved addresses, and
/// not a broadcast address.
fn parse_dnp3_address(flag: &str, text: &str) -> Result<u16, String> {
    text.parse::<u16>()
        .ok()
        .filter(|&a| governor_dnp3::link::valid_destination(a) && !governor_dnp3::link::is_broadcast(a))
        .ok_or(format!(
            "{flag}: {text}: a link address from 0 to 65519 (0xFFF0 and up are reserved or broadcast)"
        ))
}

fn parse_node(text: &str) -> Result<Wire, String> {
    if text == "internal" {
        return Ok(Wire::Internal);
    }
    if let Some(address) = text.strip_prefix("tcp:") {
        return address
            .parse::<SocketAddr>()
            .map(Wire::Tcp)
            .map_err(|e| format!("--node: {address}: {e} (tcp: and an IP address and port)"));
    }
    if let Some(device) = text.strip_prefix("vfio:") {
        return pci_function(device)
            .map(|device| Wire::Mailbox { device })
            .ok_or_else(|| {
                format!(
                    "--node: vfio:{device}: a PCI function is DDDD:BB:DD.F, such as 0000:00:1d.0"
                )
            });
    }
    if text.starts_with('/') {
        return Ok(Wire::Serial {
            path: PathBuf::from(text),
            format: Format::rtu(19_200),
        });
    }
    Err(format!(
        "--node: internal, tcp:ADDRESS, a serial device's path or vfio:DDDD:BB:DD.F, not {text}"
    ))
}

/// A PCI function's name as sysfs has it, `DDDD:BB:DD.F` in lowercase
/// hexadecimal: domain, bus, device (at most 1f) and function (at most 7).
/// Anything else is refused, so the name can't reach another path.
fn pci_function(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let shape = bytes.len() == 12
        && bytes[4] == b':'
        && bytes[7] == b':'
        && bytes[10] == b'.'
        && text
            .char_indices()
            .all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_hexdigit());
    if !shape {
        return None;
    }
    let device = u8::from_str_radix(&text[8..10], 16).ok()?;
    let function = u8::from_str_radix(&text[11..12], 16).ok()?;
    (device <= 0x1F && function <= 7).then(|| text.to_ascii_lowercase())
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
        node: Wire::Internal,
        health: None,
        node_restart: None,
        attest: None,
    };
    let mut attest_root = None;
    let mut attest_key = None;
    let mut attest_pcr7 = None;
    let mut attest_require = false;
    let mut node_baud = None;
    let mut node_parity = None;
    // Sparkplug unless `--uplink` says otherwise. `--upstream` alone
    // doesn't choose JSON lines: it's refused, so a command line written
    // before Sparkplug was the default fails at once, saying what to add.
    let mut uplink = "sparkplug";
    let mut dnp3_endpoint = None;
    let mut dnp3_address = None;
    let mut dnp3_master = None;
    let mut dnp3_baud = None;
    let mut dnp3_parity = None;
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
                uplink = match value()?.as_str() {
                    "json" => "json",
                    "sparkplug" => "sparkplug",
                    "dnp3" => "dnp3",
                    other => {
                        return Err(format!("--uplink: sparkplug, json or dnp3, not {other}"));
                    }
                }
            }
            "--dnp3" => dnp3_endpoint = Some(parse_dnp3(&value()?)?),
            "--dnp3-address" => {
                dnp3_address = Some(parse_dnp3_address("--dnp3-address", &value()?)?)
            }
            "--dnp3-master" => dnp3_master = Some(parse_dnp3_address("--dnp3-master", &value()?)?),
            "--dnp3-baud" => {
                let text = value()?;
                dnp3_baud = Some(
                    text.parse::<u32>()
                        .ok()
                        .filter(|baud| BAUDS.contains(baud))
                        .ok_or(format!("--dnp3-baud: {text}: one of {BAUDS:?}"))?,
                )
            }
            "--dnp3-parity" => {
                dnp3_parity = Some(match value()?.as_str() {
                    "N" => Parity::None,
                    "E" => Parity::Even,
                    "O" => Parity::Odd,
                    other => return Err(format!("--dnp3-parity: N, E or O, not {other}")),
                })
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
            "--node" => options.node = parse_node(&value()?)?,
            "--node-baud" => {
                let text = value()?;
                node_baud = Some(
                    text.parse::<u32>()
                        .ok()
                        .filter(|baud| BAUDS.contains(baud))
                        .ok_or(format!("--node-baud: {text}: one of {BAUDS:?}"))?,
                )
            }
            "--node-parity" => {
                node_parity = Some(match value()?.as_str() {
                    "E" => Parity::Even,
                    "O" => Parity::Odd,
                    "N" => Parity::None,
                    other => return Err(format!("--node-parity: E, O or N, not {other}")),
                })
            }
            // The gateway drove the battery and the PLC itself until the
            // node took them over: say so to a command line from before.
            "--battery" | "--modbus" | "--profile" | "--plc" | "--plc-unit" => {
                return Err(format!(
                    "{flag} is gone: the node drives the battery and writes the PLC's heartbeat now (see --node)"
                ));
            }
            "--health" => options.health = Some(PathBuf::from(value()?)),
            "--node-restart" => options.node_restart = Some(PathBuf::from(value()?)),
            "--attest" => attest_root = Some(PathBuf::from(value()?)),
            "--attest-key" => attest_key = Some(PathBuf::from(value()?)),
            "--attest-pcr7" => {
                let text = value()?;
                attest_pcr7 = Some(
                    attest::unhex::<32>(&text)
                        .ok_or(format!("--attest-pcr7: {text}: 64 hex digits"))?,
                );
            }
            "--attest-require" => attest_require = true,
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
    match &mut options.node {
        Wire::Serial { format, .. } => {
            let parity = node_parity.unwrap_or(Parity::Even);
            *format = Format {
                baud: node_baud.unwrap_or(19_200),
                parity,
                // RTU's character is 11 bits: with no parity, two stop bits.
                stop_bits: if parity == Parity::None { 2 } else { 1 },
            };
        }
        Wire::Internal | Wire::Tcp(_) | Wire::Mailbox { .. }
            if node_baud.is_some() || node_parity.is_some() =>
        {
            return Err("--node-baud and --node-parity go with a serial device for --node".into());
        }
        Wire::Internal | Wire::Tcp(_) | Wire::Mailbox { .. } => {}
    }
    match attest_root {
        Some(root) => {
            // Requiring a quote that pins neither the key nor PCR 7 would
            // admit a quote any TPM signed, of any Secure Boot state: so the
            // gate comes only with both pins.
            if attest_require && (attest_key.is_none() || attest_pcr7.is_none()) {
                return Err(
                    "--attest-require needs --attest-key and --attest-pcr7: without them a quote proves only that some TPM signed it"
                        .into(),
                );
            }
            options.attest = Some(AttestOptions {
                root,
                key: attest_key,
                pcr7: attest_pcr7,
                require: attest_require,
            });
        }
        None if attest_key.is_some() || attest_pcr7.is_some() || attest_require => {
            return Err(
                "--attest-key, --attest-pcr7 and --attest-require go with --attest DIR".into(),
            );
        }
        None => {}
    }
    // The attestation's parts are longer than a mailbox message.
    if options.attest.is_some() && matches!(options.node, Wire::Mailbox { .. }) {
        return Err("--attest doesn't go with --node vfio: the attestation doesn't fit the mailbox's messages".into());
    }
    let dnp3_given = dnp3_endpoint.is_some()
        || dnp3_address.is_some()
        || dnp3_master.is_some()
        || dnp3_baud.is_some()
        || dnp3_parity.is_some();
    if uplink != "dnp3" && dnp3_given {
        return Err("--dnp3 and the options with it go with --uplink dnp3".into());
    }
    if uplink == "dnp3" {
        if upstream.is_some()
            || broker.is_some()
            || certs.is_some()
            || group.is_some()
            || primary_host.is_some()
        {
            return Err(
                "--upstream, --broker, --certs, --group and --primary-host don't go with --uplink dnp3"
                    .into(),
            );
        }
        let mut endpoint = dnp3_endpoint
            .ok_or("--uplink dnp3 needs --dnp3 dial:ADDRESS, listen:ADDRESS or DEVICE")?;
        match &mut endpoint {
            dnp3::Endpoint::Serial { format, .. } => {
                format.baud = dnp3_baud.unwrap_or(format.baud);
                format.parity = dnp3_parity.unwrap_or(format.parity);
            }
            _ if dnp3_baud.is_some() || dnp3_parity.is_some() => {
                return Err(
                    "--dnp3-baud and --dnp3-parity go with a serial device for --dnp3".into(),
                );
            }
            _ => {}
        }
        let address = dnp3_address.unwrap_or(dnp3::ADDRESS);
        let master = dnp3_master.unwrap_or(dnp3::MASTER);
        if address == master {
            return Err(format!(
                "--dnp3-address and --dnp3-master are both {address}: the outstation and the master need addresses of their own"
            ));
        }
        options.uplink = UplinkOptions::Dnp3(Dnp3Options {
            endpoint,
            address,
            master,
        });
    } else if uplink == "sparkplug" {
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

    fn reporter(
        node: NodeTelemetry,
        at: Instant,
    ) -> (
        Reporter,
        mpsc::Receiver<Sample>,
        watch::Receiver<ControlHealth>,
    ) {
        let (samples, sample_rx) = mpsc::channel(4);
        let (_, backlog) = watch::channel(Backlog::default());
        let (lease_health, health_rx) = watch::channel(ControlHealth::default());
        let reporter = Reporter {
            samples,
            behind: Behind::default(),
            backlog,
            lease_health,
            renewed: None,
            falling_behind: false,
            silent: false,
            node: Some((node, at)),
        };
        (reporter, sample_rx, health_rx)
    }

    #[test]
    fn the_node_s_telemetry_counts_only_while_it_is_fresh() {
        let start = Instant::from_millis(1_000);
        let node = NodeTelemetry {
            boot_nonce: BootNonce(7),
            lease: LeaseStatus::Lapsed {
                since: Duration::from_secs(2),
            },
            last_sequence: Some(3),
            last_offer: Some(Ok(())),
            output_w: 1500,
            output_var: 0,
            soc: None,
            battery: node_link::Battery::Simulated,
            plc: node_link::Plc::Fresh(governor_node::plc::Status {
                trip: governor_node::plc::Trip::Running,
                contactor: true,
                enable: true,
                feedback: true,
            }),
            widest_step_ms: 100,
            cycle_ms: 40,
            field_timeouts: 0,
            link_dropped: 0,
            field_dropped: 0,
        };
        let (mut reporter, mut samples, health) = reporter(node, start);
        // Fresh: a sample, and the PLC's trip as the node read it.
        reporter.report(start.saturating_add(STALE));
        let sample = samples.try_recv().expect("a sample from fresh telemetry");
        assert_eq!(sample.output_w, 1500);
        assert_eq!(health.borrow().plc, Some(PlcState::Running));
        assert_eq!(health.borrow().state, ControlHealth::state_of(&node.lease));
        // Stale: no sample, and the PLC's trip unknown; the lease's state
        // stays the last the node reported.
        reporter.report(start.saturating_add(STALE + Duration::from_millis(1)));
        assert!(samples.try_recv().is_err(), "a sample from stale telemetry");
        assert_eq!(health.borrow().plc, None);
        assert_eq!(health.borrow().state, ControlHealth::state_of(&node.lease));
        assert!(reporter.silent);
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
    fn the_node_is_the_one_inside_the_gateway_unless_asked_for() {
        let o = options(&["--certs", "c"]).unwrap().unwrap();
        assert_eq!(o.node, Wire::Internal);
        let o = options(&["--uplink", "json", "--node", "internal"]);
        assert_eq!(o.unwrap().unwrap().node, Wire::Internal);
        let o = options(&["--uplink", "json", "--node", "tcp:127.0.0.1:5502"]);
        assert_eq!(
            o.unwrap().unwrap().node,
            Wire::Tcp("127.0.0.1:5502".parse().unwrap())
        );
        let o = options(&["--uplink", "json", "--node", "/dev/ttyS2"]);
        assert_eq!(
            o.unwrap().unwrap().node,
            Wire::Serial {
                path: "/dev/ttyS2".into(),
                format: Format::rtu(19_200),
            }
        );
        let o = options(&[
            "--node-parity",
            "N",
            "--uplink",
            "json",
            "--node",
            "/dev/ttyUSB0",
            "--node-baud",
            "9600",
        ]);
        assert_eq!(
            o.unwrap().unwrap().node,
            Wire::Serial {
                path: "/dev/ttyUSB0".into(),
                format: Format {
                    baud: 9600,
                    parity: Parity::None,
                    stop_bits: 2,
                },
            }
        );
        let o = options(&[
            "--uplink",
            "json",
            "--node",
            "/dev/ttyS2",
            "--node-parity",
            "O",
        ]);
        let Wire::Serial { format, .. } = o.unwrap().unwrap().node else {
            panic!("a serial node");
        };
        assert_eq!((format.parity, format.stop_bits), (Parity::Odd, 1));
    }

    #[test]
    fn the_pse_s_mailbox_is_a_pci_function_by_its_sysfs_name() {
        let o = options(&["--uplink", "json", "--node", "vfio:0000:00:1d.0"]);
        assert_eq!(
            o.unwrap().unwrap().node,
            Wire::Mailbox {
                device: "0000:00:1d.0".into()
            }
        );
        // Upper case is read as sysfs writes it, in lower case.
        let o = options(&["--uplink", "json", "--node", "vfio:0000:00:1D.0"]);
        assert_eq!(
            o.unwrap().unwrap().node,
            Wire::Mailbox {
                device: "0000:00:1d.0".into()
            }
        );
        for bad in [
            "vfio:00:1d.0",
            "vfio:0000:00:1d",
            "vfio:0000:00:20.0",
            "vfio:0000:00:1d.8",
            "vfio:0000:00:1g.0",
            "vfio:../../../x.0",
            "vfio:0000:00:1d.0/",
        ] {
            assert!(
                options(&["--uplink", "json", "--node", bad]).is_err(),
                "{bad}"
            );
        }
        // No line settings, and no attestation, over the mailbox.
        let o = options(&[
            "--uplink",
            "json",
            "--node",
            "vfio:0000:00:1d.0",
            "--node-baud",
            "9600",
        ]);
        assert!(o.is_err());
        let o = options(&[
            "--uplink",
            "json",
            "--node",
            "vfio:0000:00:1d.0",
            "--attest",
            "/srv/netboot",
        ]);
        let Err(why) = o else {
            panic!("--attest over the mailbox");
        };
        assert!(why.contains("--attest"), "{why}");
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
        refused(&["--uplink", "mqtt"], "sparkplug, json or dnp3");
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
    fn node_options_that_dont_make_sense_are_refused() {
        let refused = |args: &[&str], why: &str| {
            let mut all = vec!["--uplink", "json"];
            all.extend_from_slice(args);
            let e = options(&all).err().unwrap();
            assert!(e.contains(why), "{args:?}: {e}");
        };
        refused(&["--node"], "needs a value");
        refused(&["--node", "ttyS2"], "a serial device's path");
        refused(&["--node", "tcp:localhost:5502"], "an IP address and port");
        refused(&["--node", "tcp:127.0.0.1"], "an IP address and port");
        refused(&["--node-baud", "9600"], "go with a serial device");
        refused(
            &["--node", "tcp:127.0.0.1:5502", "--node-parity", "N"],
            "go with a serial device",
        );
        refused(
            &["--node", "/dev/ttyS2", "--node-baud", "19201"],
            "--node-baud",
        );
        refused(
            &["--node", "/dev/ttyS2", "--node-parity", "even"],
            "E, O or N",
        );
    }

    #[test]
    fn the_gateways_old_battery_and_plc_options_are_refused_saying_why() {
        for (flag, value) in [
            ("--battery", "modbus"),
            ("--modbus", "127.0.0.1:1502"),
            ("--profile", "profiles/sunspec.json"),
            ("--plc", "127.0.0.1:1504"),
            ("--plc-unit", "1"),
        ] {
            let e = options(&["--uplink", "json", flag, value]).err().unwrap();
            assert!(e.contains("is gone") && e.contains("--node"), "{flag}: {e}");
        }
    }

    #[test]
    fn the_attestation_options_go_together_and_the_gate_needs_both_pins() {
        let pcr7 = "11".repeat(32);
        let o = options(&["--uplink", "json"]).unwrap().unwrap();
        assert_eq!(o.attest, None);
        let o = options(&["--uplink", "json", "--attest", "/srv/tftp/governor"])
            .unwrap()
            .unwrap();
        assert_eq!(
            o.attest,
            Some(AttestOptions {
                root: "/srv/tftp/governor".into(),
                key: None,
                pcr7: None,
                require: false,
            })
        );
        let o = options(&[
            "--uplink",
            "json",
            "--attest-require",
            "--attest",
            "r",
            "--attest-key",
            "ak.hex",
            "--attest-pcr7",
            &pcr7,
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            o.attest,
            Some(AttestOptions {
                root: "r".into(),
                key: Some("ak.hex".into()),
                pcr7: Some([0x11; 32]),
                require: true,
            })
        );
        let refused = |args: &[&str], why: &str| {
            let mut all = vec!["--uplink", "json"];
            all.extend_from_slice(args);
            let e = options(&all).err().unwrap();
            assert!(e.contains(why), "{args:?}: {e}");
        };
        refused(&["--attest-key", "ak.hex"], "go with --attest DIR");
        refused(&["--attest-pcr7", &pcr7], "go with --attest DIR");
        refused(&["--attest-require"], "go with --attest DIR");
        refused(&["--attest", "r", "--attest-pcr7", "11"], "64 hex digits");
        refused(
            &[
                "--attest",
                "r",
                "--attest-require",
                "--attest-key",
                "ak.hex",
            ],
            "needs --attest-key and --attest-pcr7",
        );
        refused(
            &["--attest", "r", "--attest-require", "--attest-pcr7", &pcr7],
            "needs --attest-key and --attest-pcr7",
        );
    }

    #[test]
    fn the_dnp3_uplink_takes_a_master_to_dial_a_loopback_listener_or_a_serial_port() {
        let dnp3 = |args: &[&str]| match options(args).unwrap().unwrap().uplink {
            UplinkOptions::Dnp3(options) => options,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            dnp3(&["--uplink", "dnp3", "--dnp3", "dial:192.0.2.7:20000"]),
            Dnp3Options {
                endpoint: dnp3::Endpoint::Dial("192.0.2.7:20000".parse().unwrap()),
                address: dnp3::ADDRESS,
                master: dnp3::MASTER,
            }
        );
        let o = dnp3(&[
            "--uplink",
            "dnp3",
            "--dnp3",
            "listen:127.0.0.1:20000",
            "--dnp3-address",
            "10",
            "--dnp3-master",
            "3",
        ]);
        assert_eq!(
            o.endpoint,
            dnp3::Endpoint::Listen("127.0.0.1:20000".parse().unwrap())
        );
        assert_eq!((o.address, o.master), (10, 3));
        let o = dnp3(&[
            "--uplink",
            "dnp3",
            "--dnp3",
            "/dev/ttyUSB0",
            "--dnp3-baud",
            "9600",
            "--dnp3-parity",
            "E",
        ]);
        assert_eq!(
            o.endpoint,
            dnp3::Endpoint::Serial {
                path: "/dev/ttyUSB0".into(),
                format: Format {
                    baud: 9600,
                    parity: Parity::Even,
                    stop_bits: 1,
                },
            }
        );
        let o = dnp3(&["--uplink", "dnp3", "--dnp3", "/dev/ttyUSB0"]);
        assert_eq!(
            o.endpoint,
            dnp3::Endpoint::Serial {
                path: "/dev/ttyUSB0".into(),
                format: dnp3::SERIAL,
            }
        );
    }

    #[test]
    fn the_dnp3_options_are_refused_where_they_don_t_fit() {
        let refused = |args: &[&str], says: &str| match options(args) {
            Err(e) => assert!(e.contains(says), "{args:?}: {e}"),
            Ok(_) => panic!("{args:?} was taken"),
        };
        refused(&["--uplink", "dnp3"], "needs --dnp3");
        refused(
            &["--uplink", "dnp3", "--dnp3", "listen:0.0.0.0:20000"],
            "a loopback address only",
        );
        refused(
            &["--uplink", "dnp3", "--dnp3", "listen:192.0.2.1:20000"],
            "a loopback address only",
        );
        refused(&["--uplink", "dnp3", "--dnp3", "20000"], "not 20000");
        refused(
            &["--uplink", "json", "--dnp3", "dial:127.0.0.1:20000"],
            "go with --uplink dnp3",
        );
        refused(
            &["--certs", "c", "--dnp3-address", "10"],
            "go with --uplink dnp3",
        );
        refused(
            &[
                "--uplink",
                "dnp3",
                "--dnp3",
                "dial:127.0.0.1:20000",
                "--certs",
                "c",
            ],
            "don't go with --uplink dnp3",
        );
        refused(
            &[
                "--uplink",
                "dnp3",
                "--dnp3",
                "dial:127.0.0.1:20000",
                "--dnp3-baud",
                "9600",
            ],
            "go with a serial device",
        );
        for reserved in ["65520", "65533", "65535", "70000", "x"] {
            refused(
                &[
                    "--uplink",
                    "dnp3",
                    "--dnp3",
                    "dial:127.0.0.1:20000",
                    "--dnp3-address",
                    reserved,
                ],
                "a link address",
            );
        }
        refused(
            &[
                "--uplink",
                "dnp3",
                "--dnp3",
                "dial:127.0.0.1:20000",
                "--dnp3-master",
                "1024",
            ],
            "are both 1024",
        );
    }
}
