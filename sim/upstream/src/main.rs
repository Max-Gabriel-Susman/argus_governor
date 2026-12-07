//! governor_upstream: a stand-in for the primary host, for development and
//! the outage drill. Simulated: it gives every site that connects the same
//! lease, keeps their telemetry, and does nothing else.
//!
//!     cargo run -p governor_upstream -- [--uplink json|sparkplug] [--listen ADDRESS]
//!         [--broker ADDRESS] [--certs DIR] [--group ID] [--host-id ID]
//!         [--input-node ID] [--setpoint WATTS] [--reactive VARS] [--duration MS] [--record PATH]
//!         [--commands ADDRESS] [--dispatch fixed|mpc] [--step MS] [--lease-margin MS]
//!         [--horizon STEPS] [--capacity-wh WH] [--soc-margin PERMILLE] [--profile PATH]
//!     cargo run -p governor_upstream -- send COMMAND --to ADDRESS
//!     cargo run -p governor_upstream -- watch [--broker ADDRESS] --certs DIR [--client ID] [--group ID]
//!
//! Sites reach it over JSON lines on TCP (the default), or with --uplink
//! sparkplug as Sparkplug B edge nodes through an MQTT broker, with this host
//! as their primary host (see `sparkplug`). Either way it renews each lease
//! three times per duration, so one lost renewal doesn't cost the site its
//! power, and it numbers leases from just above the last one the site's birth
//! says it accepted. With --commands it also takes operator commands on a
//! loopback address (see `commands`): each steps the setpoints it holds (see
//! `setpoints`), and every site gets a fresh lease at once. With --uplink
//! sparkplug and --input-node, the decoder adapter's steps over the broker
//! are commands too, stepped the same way. It keeps each
//! telemetry record once, by (site, stream, sequence), and acknowledges what
//! it has kept once a second.
//!
//! With --dispatch mpc the leases carry a plan instead of the held setpoints
//! (see `mpc`, and `pace` for when each lease goes): each site's real power
//! over a horizon of fixed steps, from its latest live record, within the
//! node's own limits, with each lease good for one step and a margin.
//! Each second it also logs a summary of what arrived, with the bytes each
//! connection carried each way since the last summary, by kind, counted as
//! the lines are read and written: the outage drill's bandwidth figures.
//!
//! Without --record it keeps only its place in each stream, in memory, and
//! forgets it when it stops. With it, each record goes into a file, one JSON
//! object per line, and the file is synced to disk before each
//! acknowledgment: the site deletes what an acknowledgment covers, so from
//! then on the file is the only copy. A restart reads the file back and
//! carries on, the way a real host's database would.
//!
//! `watch` isn't a host: it's the outage drill's watcher of a site's
//! Sparkplug topics (see `watcher`).

mod commands;
mod mpc;
mod pace;
mod qp;
mod setpoints;
mod sparkplug;
mod watcher;

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_sparkplug::topic::Id;
use governor_uplink::{FromHost, FromSite, Health, LeaseState, Receiver, Sample};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::commands::Desk;
use crate::pace::{Leasing, Pace};
use crate::setpoints::{Command, Held};

/// The primary host's issuer ID, the only one a site takes leases from.
const ISSUER: u16 = 1;

/// How often the host acknowledges what it has stored.
const ACK_PERIOD: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: governor_upstream [--uplink json|sparkplug] [--listen ADDRESS]
                         [--broker ADDRESS] [--certs DIR] [--group ID] [--host-id ID]
                         [--input-node ID] [--setpoint WATTS] [--reactive VARS] [--duration MS]
                         [--record PATH] [--commands ADDRESS] [--dispatch fixed|mpc]
                         [--step MS] [--lease-margin MS] [--horizon STEPS]
                         [--capacity-wh WH] [--soc-margin PERMILLE] [--profile PATH]
       governor_upstream send COMMAND --to ADDRESS
       governor_upstream watch [--broker ADDRESS] --certs DIR [--client ID] [--group ID]
  --uplink    json, sites connect with JSON lines over TCP (the default), or
              sparkplug, sites are Sparkplug B edge nodes, reached through a
              broker over MQTT and TLS, with this host as their primary host
  --listen    with --uplink json, where to wait for sites (default 127.0.0.1:7420)
  --broker    with --uplink sparkplug, the broker's IP address and port
              (default 127.0.0.1:8883)
  --certs     with --uplink sparkplug, the directory scripts/make-certs.sh
              made: ca.crt, and the host's certificate and key, named for
              its ID (required)
  --group     with --uplink sparkplug, the Sparkplug group (default bench)
  --host-id   with --uplink sparkplug, this host's ID, for its STATE topic and
              its certificate (default host)
  --input-node
              with --uplink sparkplug, the decoder adapter's edge node, such as
              argus-input (governor_input --sparkplug): each step it sends is
              one command, as on the command port (default: none, and no
              steps taken). With it, --setpoint and --reactive must be within
              the commands' ranges and the rating, as with --commands.
  --setpoint  watts to offer, positive to discharge (default 3000)
  --reactive  vars to offer with them, positive to inject (default 0)
  --duration  each lease's duration in milliseconds, at least 300 (default 6000),
              with --dispatch fixed
  --record    a file to keep records in, read back at the next start (default: none)
  --commands  a loopback address to take commands on, such as 127.0.0.1:7422
              (default: none, and no commands). Each one steps the setpoints, and
              every site gets a fresh lease at once:
                real-up        +500 W, to 5000 W discharging
                real-down      -500 W, to 5000 W charging
                reactive-up    +550 var, to 2200 var injecting
                reactive-down  -550 var, to 2200 var absorbing
              within a 5000 VA rating, real power first. With it, --setpoint
              and --reactive must be within those ranges and the rating.
  --dispatch  fixed, every lease carries the held setpoints (the default), or
              mpc, model predictive dispatch, simulated: each site's real
              power planned over a horizon of steps from its latest live
              record, within the node's limits, and each lease carrying one
              step's setpoints until that step's end plus --lease-margin,
              renewed at each third of the step. The held setpoints, or the
              profile, are the reference. These go with it:
  --step      the step, in milliseconds, at least 300 (default 2000)
  --lease-margin
              how long past its step a lease holds, in milliseconds, at least
              100 (default 1000); with --step, at most 10000, the longest
              lease a site takes
  --horizon   steps planned ahead, 1 to 200 (default 30)
  --capacity-wh
              the battery's capacity, for the state of charge each step
              moves (default 10000, the simulated node's)
  --soc-margin
              permille kept inside the site's state-of-charge floor and
              ceiling (default 10)
  --profile   a file of real setpoints in watts, one per step and one per
              line, followed in a loop from the host's start in place of
              --setpoint; not with --commands or --input-node
  send        sends one command to the host's command port at --to, and prints
              the reply; exits 0 if the command was carried out, 1 if not
  watch       subscribes to the group's node topics through the broker, as a
              client of its own (default ID watcher, with its certificate in
              --certs), and prints a line for each NBIRTH, NDATA and NDEATH
              as it arrives, for the outage drill; it doesn't connect again,
              and exits 1 when its connection ends";

/// What the command line asks for.
enum Invocation {
    Help,
    Run(Options),
    Send { command: Command, to: String },
    Watch(watcher::Options),
}

/// What the host is to do.
struct Options {
    uplink: Uplink,
    offer: Offer,
    duration_ms: u32,
    record: Option<PathBuf>,
    /// The command port, if any: a loopback address.
    commands: Option<SocketAddr>,
    /// With --dispatch mpc, its settings.
    mpc: Option<MpcOptions>,
}

/// The settings of --dispatch mpc, as given (see `mpc`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct MpcOptions {
    step_ms: u32,
    margin_ms: u32,
    horizon: usize,
    capacity_wh: u32,
    soc_margin: u16,
    profile: Option<PathBuf>,
}

impl MpcOptions {
    /// The plant these settings describe: the node's limits, and this
    /// battery and grid.
    fn plant(&self) -> Result<mpc::Plant, String> {
        mpc::Plant::new(
            governor_node::site::LIMITS,
            self.capacity_wh,
            Duration::from_millis(u64::from(self.step_ms)),
            self.horizon,
            self.soc_margin,
        )
    }
}

impl Options {
    /// Whether anything can step the setpoints: the command port, or the
    /// decoder adapter's node over Sparkplug. If so, the host holds them on
    /// a desk.
    fn takes_commands(&self) -> bool {
        let input_node = match &self.uplink {
            Uplink::Sparkplug { options, .. } => options.input_node.is_some(),
            Uplink::Json { .. } => false,
        };
        self.commands.is_some() || input_node
    }
}

/// How sites reach the host.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Uplink {
    /// JSON lines over TCP, on this address.
    Json { listen: String },
    /// Sparkplug B through a broker, with the certificates in `certs`.
    Sparkplug {
        options: sparkplug::Options,
        certs: PathBuf,
    },
}

/// Where the sites come from, set up.
enum Sites {
    Json {
        listen: String,
        listener: TcpListener,
    },
    Sparkplug {
        options: sparkplug::Options,
        tls: Arc<rustls::ClientConfig>,
    },
}

/// The setpoints every site's lease carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Offer {
    setpoint_w: i32,
    setpoint_var: i32,
}

impl From<Held> for Offer {
    fn from(held: Held) -> Self {
        Self {
            setpoint_w: held.setpoint_w(),
            setpoint_var: held.setpoint_var(),
        }
    }
}

/// One record the host has kept: a line of the record file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    site: String,
    stream: u64,
    sequence: u64,
    replay: bool,
    /// The stream's count of lost samples when the site sent this record.
    lost: u64,
    sample: Sample,
}

/// What the host has stored of each telemetry stream: every record through
/// this sequence number, by (site, stream), and the record file, if any.
#[derive(Debug, Default)]
struct Streams {
    through: HashMap<(String, u64), u64>,
    file: Option<File>,
    /// For the tests: while set, `sync` fails, as a full or failing disk
    /// would, and counts each failure.
    #[cfg(test)]
    sync_fails: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    syncs_failed: std::sync::atomic::AtomicU32,
}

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
    /// The streams in the record file at `path`, which is made if it isn't
    /// there, and kept open to add to. A line that isn't a record fails it.
    fn open(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let mut through = HashMap::new();
        for (number, line) in contents.lines().enumerate() {
            let record: Record = serde_json::from_str(line).map_err(|e| {
                let message = format!("line {}: {e}", number + 1);
                io::Error::new(io::ErrorKind::InvalidData, message)
            })?;
            // Each stream's records are in the file in order, so the last
            // one read is how far the stream is stored.
            through.insert((record.site, record.stream), record.sequence);
        }
        Ok(Self {
            through,
            file: Some(file),
            #[cfg(test)]
            sync_fails: Default::default(),
            #[cfg(test)]
            syncs_failed: Default::default(),
        })
    }

    /// Stores `record` if it's the next one of its stream. With a record
    /// file, it's written there before it counts as stored, and `sync` puts
    /// it on disk.
    fn store(&mut self, record: &Record) -> io::Result<Stored> {
        let key = (record.site.clone(), record.stream);
        // A stream the host hasn't seen starts at its first record: the site
        // sends its oldest unacknowledged record first.
        let through = self
            .through
            .get(&key)
            .copied()
            .unwrap_or(record.sequence.saturating_sub(1));
        if record.sequence <= through {
            return Ok(Stored::Duplicate);
        }
        if record.sequence > through + 1 {
            return Ok(Stored::Gap);
        }
        if let Some(file) = &mut self.file {
            let mut line = serde_json::to_string(record)?;
            line.push('\n');
            file.write_all(line.as_bytes())?;
        }
        self.through.insert(key, record.sequence);
        Ok(Stored::New)
    }

    /// Puts every record stored so far on disk. Without a record file
    /// there's nothing to sync.
    fn sync(&self) -> io::Result<()> {
        #[cfg(test)]
        if self.sync_fails.load(std::sync::atomic::Ordering::Relaxed) {
            self.syncs_failed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err(io::Error::other("the test's disk failed"));
        }
        match &self.file {
            Some(file) => file.sync_data(),
            None => Ok(()),
        }
    }

    fn through(&self, site: &str, stream: u64) -> Option<u64> {
        self.through.get(&(site.to_owned(), stream)).copied()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let options = match parse(std::env::args().skip(1)) {
        Ok(Invocation::Run(options)) => options,
        Ok(Invocation::Send { command, to }) => {
            return match commands::send(&to, command).await {
                Ok(reply) => {
                    println!("{reply}");
                    if reply.starts_with("held ") {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => {
                    eprintln!("governor_upstream: can't send {command} to {to}: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        Ok(Invocation::Watch(options)) => return watcher::run(options).await,
        Ok(Invocation::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("governor_upstream: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let streams = match &options.record {
        None => Streams::default(),
        Some(path) => match Streams::open(path) {
            Ok(streams) => {
                for ((site, stream), through) in &streams.through {
                    info!(
                        site,
                        stream,
                        stored_through = through,
                        "kept in the record file"
                    );
                }
                streams
            }
            Err(e) => {
                let path = path.display();
                eprintln!("governor_upstream: can't use the record file {path}: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let offer = options.offer;
    let leasing = match &options.mpc {
        None => Leasing::Fixed {
            duration_ms: options.duration_ms,
        },
        Some(mpc) => match mpc_config(mpc) {
            Ok(config) => Leasing::Mpc {
                config: Arc::new(config),
                origin: tokio::time::Instant::now(),
            },
            Err(e) => {
                eprintln!("governor_upstream: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let takes_commands = options.takes_commands();
    // Whichever way sites reach the host, set up before anything starts, so
    // a mistake stops it at once.
    let sites = match options.uplink {
        Uplink::Json { listen } => match TcpListener::bind(&listen).await {
            Ok(listener) => Sites::Json { listen, listener },
            Err(e) => {
                eprintln!("governor_upstream: can't listen on {listen}: {e}");
                return ExitCode::FAILURE;
            }
        },
        Uplink::Sparkplug { options, certs } => {
            let file = |name: &str| certs.join(name);
            let host = format!("{}", options.host_id);
            match governor_mqtt::tls::client_config_from_files(
                &file("ca.crt"),
                &file(&format!("{host}.crt")),
                &file(&format!("{host}.key")),
            ) {
                Ok(tls) => Sites::Sparkplug { options, tls },
                Err(e) => {
                    eprintln!("governor_upstream: --certs: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    // Where every site's connection learns the setpoints. Without a command
    // port or the decoder adapter's node nothing ever changes them; with
    // either, the desk does.
    let fixed = watch::Sender::new(offer);
    let desk = takes_commands.then(|| {
        let held = Held::new(offer.setpoint_w, offer.setpoint_var)
            .expect("checked when the options were read");
        Arc::new(Desk::new(held))
    });
    if let (Some(address), Some(desk)) = (options.commands, &desk) {
        let commands = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(e) => {
                eprintln!("governor_upstream: can't take commands on {address}: {e}");
                return ExitCode::FAILURE;
            }
        };
        info!(%address, "taking commands");
        tokio::spawn(take_commands(commands, Arc::clone(desk)));
    }
    let offers = match &desk {
        Some(desk) => desk.watch(),
        None => fixed.subscribe(),
    };
    let streams = Arc::new(Mutex::new(streams));
    let (listen, listener) = match sites {
        Sites::Json { listen, listener } => (listen, listener),
        Sites::Sparkplug { options, tls } => {
            info!(
                broker = %options.broker,
                group = options.group.as_str(),
                host = options.host_id.as_str(),
                input = options.input_node.as_ref().map(Id::as_str),
                setpoint_w = offer.setpoint_w,
                setpoint_var = offer.setpoint_var,
                dispatch = leasing.describe(),
                commands = desk.is_some(),
                "the sites are Sparkplug B edge nodes"
            );
            let (stop, stopping) = watch::channel(false);
            let host = sparkplug::Host {
                options,
                tls,
                leasing,
                offers,
                desk,
                streams,
                stop: stopping,
            };
            let mut task = tokio::spawn(host.run());
            // On Ctrl-C the host publishes its STATE offline and leaves the
            // broker, so the sites hear at once, for at most 2 s.
            tokio::select! {
                _ = &mut task => {}
                _ = tokio::signal::ctrl_c() => {
                    stop.send_replace(true);
                    if tokio::time::timeout(sparkplug::STOP_TIMEOUT, task).await.is_err() {
                        warn!("couldn't leave the broker cleanly in time");
                    }
                }
            }
            drop(fixed);
            return ExitCode::SUCCESS;
        }
    };
    info!(
        %listen,
        setpoint_w = offer.setpoint_w,
        setpoint_var = offer.setpoint_var,
        dispatch = leasing.describe(),
        commands = desk.is_some(),
        "waiting for sites"
    );
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                info!(%peer, "site connected");
                let streams = Arc::clone(&streams);
                let offers = offers.clone();
                let leasing = leasing.clone();
                tokio::spawn(async move {
                    let (read, write) = stream.into_split();
                    match serve(read, write, &leasing, offers, &streams).await {
                        Ok(()) => info!(%peer, "site disconnected"),
                        Err(e) => warn!(%peer, "link: {e}"),
                    }
                });
            }
            Err(e) => warn!("accept: {e}"),
        }
    }
}

/// The model predictive dispatch's settings, with its profile read in.
fn mpc_config(options: &MpcOptions) -> Result<mpc::Config, String> {
    let profile = match &options.profile {
        None => None,
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("--profile: {}: {e}", path.display()))?;
            let profile = mpc::read_profile(&text)
                .map_err(|e| format!("--profile: {}: {e}", path.display()))?;
            Some(Arc::from(profile))
        }
    };
    Ok(mpc::Config {
        plant: options.plant()?,
        step_ms: options.step_ms,
        margin_ms: options.margin_ms,
        profile,
        stale_ms: mpc::STALE_MS,
    })
}

/// Answers each connection to the command port, until the host stops.
async fn take_commands(listener: TcpListener, desk: Arc<Desk>) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let desk = Arc::clone(&desk);
                tokio::spawn(async move {
                    if let Err(e) = commands::serve(stream, &desk).await {
                        warn!(%peer, "command connection: {e}");
                    }
                });
            }
            Err(e) => warn!("accept on the command port: {e}"),
        }
    }
}

/// Serves one site: reads its birth, then leases it, stores its telemetry and
/// acknowledges it, until it goes away. Each lease carries the latest
/// setpoints from `offers`, and a change sends a fresh lease at once.
async fn serve<R, W>(
    read: R,
    mut write: W,
    leasing: &Leasing,
    mut offers: watch::Receiver<Offer>,
    streams: &Mutex<Streams>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut receiver = Receiver::new(BufReader::new(read));
    let Some(FromSite::Birth {
        site,
        boot_nonce,
        last_lease_sequence,
        stream: telemetry,
        lost,
    }) = receiver.next().await?
    else {
        return Err(io::Error::other("the site didn't start with a birth"));
    };
    info!(
        site,
        boot_nonce,
        ?last_lease_sequence,
        stream = telemetry,
        lost,
        "birth"
    );
    // The bytes this connection carries, by kind, are counted from here: the
    // birth's, then each line's as it's read and each message's as it's sent.
    let born = tokio::time::Instant::now();
    let mut taken = receiver.taken();
    if lost > 0 {
        warn!(site, lost, "the site has lost samples");
    }
    // The highest loss count this connection has seen, so each rise is
    // logged once.
    let mut lost_seen = lost;

    let exhausted = || io::Error::other("lease sequence numbers ran out");
    let mut sequence = match last_lease_sequence {
        Some(last) => last.checked_add(1).ok_or_else(exhausted)?,
        None => 1,
    };
    let mut pace = Pace::new(leasing);
    let mut ack = tokio::time::interval(ACK_PERIOD);
    ack.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // What this connection has acknowledged, and what arrived since the last
    // summary.
    let mut acked = None;
    let mut counts = Counts {
        other_bytes: taken,
        ..Counts::default()
    };
    loop {
        tokio::select! {
            () = pace.due() => {
                let offer = *offers.borrow_and_update();
                let due = pace.lease(&site, offer);
                let lease = FromHost::Lease {
                    issuer: ISSUER,
                    boot_nonce,
                    sequence,
                    setpoint_w: due.setpoint_w,
                    setpoint_var: due.setpoint_var,
                    duration_ms: due.duration_ms,
                };
                // The outage drill holds the site's output against the leases
                // the host sent: when, by the wall clock, and the boot nonce
                // each quoted. The line comes first, so a host killed in
                // between can only have logged a lease it didn't send, never
                // sent one it didn't log.
                pace::log_sending(&site, boot_nonce, sequence, unix_ms(), &due);
                counts.lease_bytes += governor_uplink::send(&mut write, &lease).await? as u64;
                counts.leases += 1;
                sequence = sequence.checked_add(1).ok_or_else(exhausted)?;
            }
            // New setpoints: a fresh lease now, with the next renewal a third
            // of the duration (or of the step) after it. Changes that come
            // faster than this connection can send go out together, as the
            // latest setpoints.
            Ok(()) = offers.changed() => pace.setpoints_changed(),
            _ = ack.tick() => {
                let through = {
                    let streams = streams.lock().unwrap_or_else(PoisonError::into_inner);
                    let through = streams.through(&site, telemetry);
                    if through > acked {
                        // On disk before it's acknowledged. A stand-in can
                        // block the runtime for an fsync; a real host would
                        // do it off the async thread.
                        streams.sync()?;
                    }
                    through
                };
                if through > acked {
                    if let Some(through) = through {
                        let message = FromHost::Ack { stream: telemetry, through };
                        counts.ack_bytes += governor_uplink::send(&mut write, &message).await? as u64;
                        counts.acks += 1;
                    }
                    acked = through;
                }
                counts.log(&site, through, born.elapsed());
            }
            message = receiver.next::<FromSite>() => {
                // The line just read, whatever it turns out to be.
                let bytes = receiver.taken() - taken;
                taken = receiver.taken();
                match message {
                    Ok(Some(FromSite::Telemetry { stream, sequence, replay, lost, sample })) => {
                        if stream != telemetry {
                            counts.other_bytes += bytes;
                            warn!(site, stream, "skipped a record from another stream");
                            continue;
                        }
                        if replay {
                            counts.replay_bytes += bytes;
                        } else {
                            counts.live += 1;
                            counts.live_bytes += bytes;
                        }
                        if lost > lost_seen {
                            warn!(site, lost, "the site has lost samples");
                            lost_seen = lost;
                        }
                        let record = Record { site: site.clone(), stream, sequence, replay, lost, sample };
                        let stored = streams.lock().unwrap_or_else(PoisonError::into_inner).store(&record)?;
                        counts.replays += u32::from(replay);
                        counts.lost = lost_seen;
                        match stored {
                            Stored::New => {
                                counts.new += 1;
                                counts.last = Some(sample);
                                if !replay {
                                    pace.observe(&sample);
                                }
                            }
                            Stored::Duplicate => {
                                counts.duplicates += 1;
                                counts.unflagged += u32::from(!replay);
                            }
                            Stored::Gap => warn!(site, sequence, "dropped a record past a gap"),
                        }
                    }
                    Ok(Some(FromSite::Health(health))) => {
                        // Not a record: nothing to store or acknowledge.
                        counts.health(health, bytes);
                    }
                    Ok(Some(FromSite::Birth { .. })) => {
                        counts.other_bytes += bytes;
                        warn!(site, "skipped a second birth");
                    }
                    Ok(None) => {
                        let through = streams.lock().unwrap_or_else(PoisonError::into_inner).through(&site, telemetry);
                        counts.log(&site, through, born.elapsed());
                        return Ok(());
                    }
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        counts.other_bytes += bytes;
                        warn!(site, "skipped a line: {e}");
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Milliseconds since the Unix epoch, the time base of the samples' `time_ms`.
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// What arrived on one connection since its last summary line, and the bytes
/// it carried each way in that time.
#[derive(Default)]
struct Counts {
    new: u32,
    replays: u32,
    duplicates: u32,
    /// Duplicates that came without the replay flag: a record the host
    /// already holds can only be one sent again, so each is a site's fault.
    unflagged: u32,
    /// Records of the stream that weren't replays, kept or not.
    live: u32,
    /// The stream's loss count, as of the latest record.
    lost: u64,
    /// The newest sample stored, if any arrived.
    last: Option<Sample>,
    /// Bytes from the site: its records that weren't replays, its replays,
    /// and everything else (the birth, records of another stream, lines
    /// that weren't messages), each line with its newline.
    live_bytes: u64,
    replay_bytes: u64,
    other_bytes: u64,
    /// Messages to the site, leases and acknowledgments, and their bytes.
    leases: u32,
    lease_bytes: u64,
    acks: u32,
    ack_bytes: u64,
    /// Health reports, and their bytes.
    health_reports: u32,
    health_bytes: u64,
    /// The site's health, as of the latest health report, if one arrived.
    health: Option<Health>,
}

/// The site's health in a few words, for the summary line.
fn describe_health(health: &Health) -> String {
    let lease = match health.lease {
        LeaseState::NeverHeld => "no lease yet",
        LeaseState::Valid => "lease valid",
        LeaseState::Lapsed => "lease lapsed",
    };
    let renewed = health
        .since_renewal_ms
        .map_or(String::from("never renewed"), |ms| {
            format!("renewed {ms} ms ago")
        });
    let oldest = health
        .oldest_unacked_ms
        .map_or(String::from("none"), |ms| format!("{ms} ms old"));
    // Only a site with a PLC says where its trip stands.
    let plc = health
        .plc
        .map_or(String::new(), |state| format!(", the PLC's trip {state}"));
    format!(
        "{lease}, {renewed}, {} unacknowledged (oldest {oldest}), {} replays a second, keeping 1 sample in {}{plc}",
        health.backlog, health.replay_per_s, health.thinning
    )
}

impl Counts {
    /// A health report: the latest says how the site stands.
    fn health(&mut self, health: Health, bytes: u64) {
        self.health_reports += 1;
        self.health_bytes += bytes;
        self.health = Some(health);
    }

    /// One line on what arrived, if anything did, and a fresh count. The
    /// bytes are those since the last line, which `connected` (the time
    /// since the birth) lets a reader turn into a rate. With nothing new to
    /// say, the bytes carry over to the next line, so none goes uncounted.
    fn log(&mut self, site: &str, stored_through: Option<u64>, connected: Duration) {
        if self.new + self.duplicates == 0 {
            return;
        }
        let last = self.last.map_or(String::from("no new sample"), |last| {
            let soc = f64::from(last.soc_permille) / 10.0;
            format!(
                "last sample {} W, {} var, soc {soc:.1} %",
                last.output_w, last.output_var
            )
        });
        info!(
            site,
            stored_through,
            new = self.new,
            replays = self.replays,
            duplicates = self.duplicates,
            unflagged = self.unflagged,
            lost = self.lost,
            live = self.live,
            connected_ms = connected.as_millis() as u64,
            live_bytes = self.live_bytes,
            replay_bytes = self.replay_bytes,
            other_bytes = self.other_bytes,
            leases = self.leases,
            lease_bytes = self.lease_bytes,
            acks = self.acks,
            ack_bytes = self.ack_bytes,
            health_reports = self.health_reports,
            health_bytes = self.health_bytes,
            health = self.health.as_ref().map(describe_health),
            "telemetry: {last}"
        );
        *self = Self {
            lost: self.lost,
            health: self.health,
            ..Self::default()
        };
    }
}

/// What the arguments ask for.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut options = Options {
        uplink: Uplink::Json {
            listen: String::from("127.0.0.1:7420"),
        },
        offer: Offer {
            setpoint_w: 3000,
            setpoint_var: 0,
        },
        duration_ms: 6000,
        record: None,
        commands: None,
        mpc: None,
    };
    let mut first = true;
    let mut model_predictive = false;
    let mut duration_given = false;
    let mut mpc = MpcOptions {
        step_ms: mpc::STEP_MS,
        margin_ms: mpc::MARGIN_MS,
        horizon: mpc::HORIZON,
        capacity_wh: governor_node::site::CAPACITY_WH,
        soc_margin: mpc::SOC_MARGIN,
        profile: None,
    };
    let mut mpc_flags = Vec::new();
    let mut sparkplug = false;
    let mut listen = None;
    let mut broker = None;
    let mut certs = None;
    let mut group = None;
    let mut host_id = None;
    let mut input_node = None;
    let id = |flag: &str, text: String| Id::new(&text).map_err(|e| format!("{flag}: {e}"));
    while let Some(flag) = args.next() {
        if std::mem::take(&mut first) {
            match flag.as_str() {
                "send" => return parse_send(args),
                "watch" => return parse_watch(args),
                _ => {}
            }
        }
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--uplink" => {
                sparkplug = match value()?.as_str() {
                    "json" => false,
                    "sparkplug" => true,
                    other => return Err(format!("--uplink: json or sparkplug, not {other}")),
                }
            }
            "--listen" => listen = Some(value()?),
            "--broker" => {
                let text = value()?;
                broker = Some(
                    text.parse::<SocketAddr>()
                        .map_err(|e| format!("--broker: {text}: {e} (an IP address and port)"))?,
                )
            }
            "--certs" => certs = Some(PathBuf::from(value()?)),
            "--group" => group = Some(id("--group", value()?)?),
            "--host-id" => host_id = Some(id("--host-id", value()?)?),
            "--input-node" => input_node = Some(id("--input-node", value()?)?),
            "--setpoint" => {
                options.offer.setpoint_w =
                    value()?.parse().map_err(|e| format!("--setpoint: {e}"))?
            }
            "--reactive" => {
                options.offer.setpoint_var =
                    value()?.parse().map_err(|e| format!("--reactive: {e}"))?
            }
            "--duration" => {
                options.duration_ms = value()?.parse().map_err(|e| format!("--duration: {e}"))?;
                duration_given = true;
            }
            "--dispatch" => {
                model_predictive = match value()?.as_str() {
                    "fixed" => false,
                    "mpc" => true,
                    other => return Err(format!("--dispatch: fixed or mpc, not {other}")),
                }
            }
            "--step" | "--lease-margin" | "--horizon" | "--capacity-wh" | "--soc-margin"
            | "--profile" => {
                let text = value()?;
                let number = |what: &str| format!("{flag}: {text}: not {what}");
                match flag.as_str() {
                    "--step" => mpc.step_ms = text.parse().map_err(|_| number("a number of ms"))?,
                    "--lease-margin" => {
                        mpc.margin_ms = text.parse().map_err(|_| number("a number of ms"))?
                    }
                    "--horizon" => {
                        mpc.horizon = text.parse().map_err(|_| number("a number of steps"))?
                    }
                    "--capacity-wh" => {
                        mpc.capacity_wh = text.parse().map_err(|_| number("a number of Wh"))?
                    }
                    "--soc-margin" => {
                        mpc.soc_margin = text.parse().map_err(|_| number("a permille"))?
                    }
                    _ => mpc.profile = Some(text.into()),
                }
                mpc_flags.push(flag);
            }
            "--record" => options.record = Some(value()?.into()),
            "--commands" => {
                options.commands =
                    Some(commands::loopback(&value()?).map_err(|e| format!("--commands: {e}"))?)
            }
            "--help" | "-h" => return Ok(Invocation::Help),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    if options.duration_ms < 300 {
        return Err("--duration: at least 300 ms".into());
    }
    if model_predictive {
        if duration_given {
            return Err("--duration goes with --dispatch fixed: under mpc each lease runs to its step's end plus --lease-margin".into());
        }
        if mpc.step_ms < 300 {
            return Err("--step: at least 300 ms".into());
        }
        if mpc.margin_ms < 100 {
            return Err("--lease-margin: at least 100 ms".into());
        }
        let longest = governor_node::site::MAX_LEASE.as_millis();
        if u128::from(mpc.step_ms) + u128::from(mpc.margin_ms) > longest {
            return Err(format!(
                "--step and --lease-margin: together at most {longest} ms, the longest lease a site takes"
            ));
        }
        mpc.plant()?;
        if mpc.profile.is_some() && (options.commands.is_some() || input_node.is_some()) {
            return Err(
                "--profile can't go with --commands or --input-node: the profile is the setpoint"
                    .into(),
            );
        }
        options.mpc = Some(mpc);
    } else if let Some(flag) = mpc_flags.first() {
        return Err(format!("{flag} goes with --dispatch mpc"));
    }
    if sparkplug {
        if listen.is_some() {
            return Err("--listen goes with --uplink json".into());
        }
        options.uplink = Uplink::Sparkplug {
            options: sparkplug::Options {
                broker: broker.unwrap_or(SocketAddr::from(([127, 0, 0, 1], 8883))),
                group: group.unwrap_or_else(|| Id::new("bench").unwrap()),
                host_id: host_id.unwrap_or_else(|| Id::new("host").unwrap()),
                input_node: input_node.clone(),
            },
            certs: certs.ok_or("--uplink sparkplug needs --certs DIR")?,
        };
    } else if broker.is_some()
        || certs.is_some()
        || group.is_some()
        || host_id.is_some()
        || input_node.is_some()
    {
        return Err(
            "--broker, --certs, --group, --host-id and --input-node go with --uplink sparkplug"
                .into(),
        );
    } else if let Some(listen) = listen {
        options.uplink = Uplink::Json { listen };
    }
    // Commands step the setpoints within the ranges and the rating, so they
    // have to start inside them. Without commands, the host offers whatever
    // it's told, which is how a site's own limits get tested. The decoder
    // adapter's steps are commands too.
    for (given, flag) in [
        (options.commands.is_some(), "--commands"),
        (input_node.is_some(), "--input-node"),
    ] {
        if given {
            Held::new(options.offer.setpoint_w, options.offer.setpoint_var)
                .map_err(|e| format!("with {flag}, the starting setpoints: {e}"))?;
        }
    }
    Ok(Invocation::Run(options))
}

/// The arguments after `watch`.
fn parse_watch(mut args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut broker = SocketAddr::from(([127, 0, 0, 1], 8883));
    let mut certs = None;
    let mut client = Id::new("watcher").unwrap();
    let mut group = Id::new("bench").unwrap();
    let id = |flag: &str, text: String| Id::new(&text).map_err(|e| format!("watch: {flag}: {e}"));
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("watch: {flag} needs a value"));
        match flag.as_str() {
            "--broker" => {
                let text = value()?;
                broker = text
                    .parse()
                    .map_err(|e| format!("watch: --broker: {text}: {e} (an IP address and port)"))?
            }
            "--certs" => certs = Some(PathBuf::from(value()?)),
            "--client" => client = id("--client", value()?)?,
            "--group" => group = id("--group", value()?)?,
            "--help" | "-h" => return Ok(Invocation::Help),
            _ => return Err(format!("watch: unknown argument {flag}")),
        }
    }
    Ok(Invocation::Watch(watcher::Options {
        broker,
        certs: certs.ok_or("watch: --certs DIR")?,
        client,
        group,
    }))
}

/// The arguments after `send`.
fn parse_send(mut args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut command = None;
    let mut to = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--to" => to = Some(args.next().ok_or("--to needs a value")?),
            "--help" | "-h" => return Ok(Invocation::Help),
            _ if command.is_none() => {
                command = Some(Command::from_name(&arg).ok_or(format!(
                    "send: {arg:?} isn't a command; the commands are real-up, real-down, \
                     reactive-up and reactive-down"
                ))?)
            }
            _ => return Err(format!("send: unknown argument {arg}")),
        }
    }
    let command = command.ok_or("send: which command?")?;
    let to = to.ok_or("send: --to, the host's command port, such as 127.0.0.1:7422")?;
    Ok(Invocation::Send { command, to })
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_uplink::PlcState;

    #[test]
    fn the_summary_says_how_the_site_stands_from_its_latest_report() {
        let mut health = Health {
            time_ms: 1_764_370_000_000,
            lease: LeaseState::Valid,
            since_renewal_ms: Some(950),
            backlog: 3,
            oldest_unacked_ms: Some(2100),
            replay_per_s: 0,
            thinning: 1,
            plc: None,
        };
        assert_eq!(
            describe_health(&health),
            "lease valid, renewed 950 ms ago, 3 unacknowledged (oldest 2100 ms old), \
             0 replays a second, keeping 1 sample in 1"
        );
        health.lease = LeaseState::NeverHeld;
        health.since_renewal_ms = None;
        health.backlog = 0;
        health.oldest_unacked_ms = None;
        assert_eq!(
            describe_health(&health),
            "no lease yet, never renewed, 0 unacknowledged (oldest none), \
             0 replays a second, keeping 1 sample in 1"
        );
        health.plc = Some(PlcState::Tripped);
        assert_eq!(
            describe_health(&health),
            "no lease yet, never renewed, 0 unacknowledged (oldest none), \
             0 replays a second, keeping 1 sample in 1, the PLC's trip TRIPPED"
        );
    }

    #[test]
    fn health_reports_are_counted_and_the_latest_outlives_each_line() {
        let report = |backlog| Health {
            time_ms: 1_764_370_000_000,
            lease: LeaseState::Lapsed,
            since_renewal_ms: Some(7000),
            backlog,
            oldest_unacked_ms: None,
            replay_per_s: 12,
            thinning: 4,
            plc: None,
        };
        let mut counts = Counts::default();
        counts.health(report(5), 90);
        counts.health(report(6), 91);
        assert_eq!((counts.health_reports, counts.health_bytes), (2, 181));
        assert_eq!(counts.health, Some(report(6)));
        // A line with nothing new carries everything over.
        counts.log("bench-1", None, Duration::ZERO);
        assert_eq!(counts.health_bytes, 181);
        // A line with a record starts the counts again, but keeps the
        // latest report: it's still how the site stands.
        counts.new = 1;
        counts.log("bench-1", None, Duration::ZERO);
        assert_eq!((counts.health_reports, counts.health_bytes), (0, 0));
        assert_eq!(counts.health, Some(report(6)));
    }

    fn record(site: &str, stream: u64, sequence: u64) -> Record {
        Record {
            site: site.into(),
            stream,
            sequence,
            replay: false,
            lost: 0,
            sample: Sample {
                time_ms: 1_764_370_000_000,
                output_w: 3000,
                output_var: 1500,
                soc_permille: 496,
                lease_w: Some(3000),
                lease_var: Some(1500),
            },
        }
    }

    /// A record file of its own for one test, removed afterwards.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(test: &str) -> Self {
            let name = format!("governor-upstream-{}-{test}.jsonl", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn each_record_is_stored_once_and_in_order() {
        let mut streams = Streams::default();
        let mut store = |sequence| streams.store(&record("bench-1", 9, sequence)).unwrap();
        // A stream starts at the first record the host sees of it.
        assert_eq!(store(5), Stored::New);
        assert_eq!(store(6), Stored::New);
        assert_eq!(store(6), Stored::Duplicate);
        assert_eq!(store(5), Stored::Duplicate);
        assert_eq!(store(8), Stored::Gap);
        assert_eq!(store(7), Stored::New);
        assert_eq!(store(8), Stored::New);
        assert_eq!(streams.through("bench-1", 9), Some(8));
    }

    #[test]
    fn streams_and_sites_are_counted_apart() {
        let mut streams = Streams::default();
        let mut store = |site, stream| streams.store(&record(site, stream, 1)).unwrap();
        assert_eq!(store("bench-1", 9), Stored::New);
        assert_eq!(store("bench-1", 10), Stored::New, "a new stream");
        assert_eq!(store("bench-2", 9), Stored::New, "another site");
        assert_eq!(streams.through("bench-1", 11), None);
    }

    #[test]
    fn the_record_file_is_read_back_after_a_restart() {
        let file = TempFile::new("restart");
        let mut streams = Streams::open(&file.0).unwrap();
        streams.store(&record("bench-1", 9, 5)).unwrap();
        streams.store(&record("bench-1", 9, 6)).unwrap();
        streams.sync().unwrap();
        drop(streams);

        let mut streams = Streams::open(&file.0).unwrap();
        assert_eq!(streams.through("bench-1", 9), Some(6));
        assert_eq!(
            streams.store(&record("bench-1", 9, 6)).unwrap(),
            Stored::Duplicate
        );
        assert_eq!(
            streams.store(&record("bench-1", 9, 7)).unwrap(),
            Stored::New
        );
        let lines = std::fs::read_to_string(&file.0).unwrap();
        let sequences: Vec<u64> = lines
            .lines()
            .map(|line| serde_json::from_str::<Record>(line).unwrap().sequence)
            .collect();
        assert_eq!(sequences, [5, 6, 7], "each record once, in order");
    }

    #[test]
    fn a_record_file_from_before_reactive_power_still_reads_back() {
        let file = TempFile::new("old");
        // A line as the host wrote it before samples had vars.
        let old = r#"{"site":"bench-1","stream":9,"sequence":5,"replay":false,"lost":0,"sample":{"time_ms":1764370000000,"output_w":3000,"soc_permille":496,"lease_w":3000}}"#;
        std::fs::write(&file.0, format!("{old}\n")).unwrap();
        let mut streams = Streams::open(&file.0).unwrap();
        assert_eq!(streams.through("bench-1", 9), Some(5));
        assert_eq!(
            streams.store(&record("bench-1", 9, 6)).unwrap(),
            Stored::New
        );
        drop(streams);

        let lines = std::fs::read_to_string(&file.0).unwrap();
        let samples: Vec<Sample> = lines
            .lines()
            .map(|line| serde_json::from_str::<Record>(line).unwrap().sample)
            .collect();
        assert_eq!((samples[0].output_var, samples[0].lease_var), (0, Some(0)));
        assert_eq!(samples[1], record("bench-1", 9, 6).sample);
    }

    fn parse_args(args: &[&str]) -> Result<Invocation, String> {
        parse(args.iter().map(|arg| arg.to_string()))
    }

    fn parsed(args: &[&str]) -> Options {
        match parse_args(args) {
            Ok(Invocation::Run(options)) => options,
            Ok(_) => panic!("not a run"),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn the_command_port_is_off_unless_asked_for() {
        assert_eq!(parsed(&[]).commands, None);
        let options = parsed(&["--commands", "127.0.0.1:7422"]);
        assert_eq!(options.commands, Some("127.0.0.1:7422".parse().unwrap()));
        assert!(parse_args(&["--commands", "0.0.0.0:7422"]).is_err());
        assert!(parse_args(&["--commands"]).is_err());
    }

    #[test]
    fn with_commands_the_starting_setpoints_must_be_in_range() {
        let commands = ["--commands", "127.0.0.1:7422"];
        let with = |more: &[&str]| parse_args(&[&commands[..], more].concat()).map(|_| ());
        assert!(with(&["--setpoint", "-5000"]).is_ok());
        assert!(with(&["--setpoint", "4500", "--reactive", "2179"]).is_ok());
        assert!(with(&["--setpoint", "5500"]).is_err());
        assert!(with(&["--reactive", "-2750"]).is_err());
        assert!(
            with(&["--setpoint", "4500", "--reactive", "2200"]).is_err(),
            "the rating"
        );
        // Without commands, the host offers what it's told.
        assert_eq!(parsed(&["--setpoint", "5500"]).offer.setpoint_w, 5500);
    }

    #[test]
    fn dispatch_is_fixed_unless_mpc_is_asked_for() {
        assert_eq!(parsed(&[]).mpc, None);
        assert_eq!(parsed(&["--dispatch", "fixed"]).mpc, None);
        assert_eq!(
            parsed(&["--dispatch", "mpc"]).mpc,
            Some(MpcOptions {
                step_ms: 2000,
                margin_ms: 1000,
                horizon: 30,
                capacity_wh: 10_000,
                soc_margin: 10,
                profile: None,
            })
        );
        let options = parsed(&[
            "--dispatch",
            "mpc",
            "--step",
            "1000",
            "--lease-margin",
            "400",
            "--horizon",
            "12",
            "--capacity-wh",
            "300",
            "--soc-margin",
            "25",
            "--profile",
            "/tmp/day.txt",
        ]);
        assert_eq!(
            options.mpc,
            Some(MpcOptions {
                step_ms: 1000,
                margin_ms: 400,
                horizon: 12,
                capacity_wh: 300,
                soc_margin: 25,
                profile: Some("/tmp/day.txt".into()),
            })
        );
        assert!(parse_args(&["--dispatch", "smart"]).is_err());
    }

    #[test]
    fn the_mpc_settings_are_checked_when_they_are_read() {
        let mpc =
            |more: &[&str]| parse_args(&[&["--dispatch", "mpc"][..], more].concat()).map(|_| ());
        // Only with mpc, and --duration only without it.
        assert!(parse_args(&["--step", "1000"]).is_err());
        assert!(parse_args(&["--profile", "/tmp/day.txt"]).is_err());
        assert!(mpc(&["--duration", "6000"]).is_err());
        assert!(mpc(&["--step", "299"]).is_err());
        assert!(mpc(&["--step", "300"]).is_ok());
        assert!(mpc(&["--lease-margin", "99"]).is_err());
        // A site holds no lease longer than 10 s.
        assert!(mpc(&["--step", "9000", "--lease-margin", "1000"]).is_ok());
        assert!(mpc(&["--step", "9001", "--lease-margin", "1000"]).is_err());
        assert!(mpc(&["--horizon", "0"]).is_err());
        assert!(mpc(&["--horizon", "201"]).is_err());
        assert!(mpc(&["--capacity-wh", "0"]).is_err());
        assert!(mpc(&["--soc-margin", "400"]).is_err());
        assert!(mpc(&["--step", "fast"]).is_err());
        // A profile is the setpoint, so nothing may step it.
        let profile = ["--profile", "/tmp/day.txt"];
        assert!(mpc(&[&profile[..], &["--commands", "127.0.0.1:7422"]].concat()).is_err());
        assert!(mpc(&profile).is_ok());
    }

    #[test]
    fn watch_takes_the_broker_certificates_client_and_group() {
        let Ok(Invocation::Watch(options)) = parse_args(&[
            "watch",
            "--broker",
            "127.0.0.1:18884",
            "--certs",
            "/tmp/certs",
            "--client",
            "drill-watch",
            "--group",
            "site-group",
        ]) else {
            panic!("not a watch");
        };
        assert_eq!(
            options,
            watcher::Options {
                broker: "127.0.0.1:18884".parse().unwrap(),
                certs: "/tmp/certs".into(),
                client: Id::new("drill-watch").unwrap(),
                group: Id::new("site-group").unwrap(),
            }
        );
        let Ok(Invocation::Watch(defaults)) = parse_args(&["watch", "--certs", "/tmp/certs"])
        else {
            panic!("not a watch");
        };
        assert_eq!(defaults.broker, "127.0.0.1:8883".parse().unwrap());
        assert_eq!(defaults.client.as_str(), "watcher");
        assert_eq!(defaults.group.as_str(), "bench");
        assert!(parse_args(&["watch"]).is_err(), "no certificates");
        assert!(parse_args(&["watch", "--certs", "/tmp/c", "--listen", "x"]).is_err());
        // Only as the first argument.
        assert!(parse_args(&["--setpoint", "3000", "watch"]).is_err());
    }

    #[test]
    fn send_takes_a_command_and_an_address() {
        let Ok(Invocation::Send { command, to }) =
            parse_args(&["send", "reactive-down", "--to", "127.0.0.1:7422"])
        else {
            panic!("not a send");
        };
        assert_eq!(
            (command, to.as_str()),
            (Command::ReactiveDown, "127.0.0.1:7422")
        );
        assert!(matches!(
            parse_args(&["send", "--to", "127.0.0.1:7422", "real-up"]),
            Ok(Invocation::Send {
                command: Command::RealUp,
                ..
            })
        ));
        assert!(parse_args(&["send", "real-up"]).is_err(), "no address");
        assert!(
            parse_args(&["send", "--to", "127.0.0.1:7422"]).is_err(),
            "no command"
        );
        assert!(parse_args(&["send", "left", "--to", "127.0.0.1:7422"]).is_err());
        assert!(parse_args(&["send", "real-up", "real-up", "--to", "x"]).is_err());
        // Only as the first argument.
        assert!(parse_args(&["--setpoint", "0", "send"]).is_err());
    }

    /// The site's side of a link to `serve`: sends the birth and reads
    /// leases, as the gateway's link does.
    struct Site {
        write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        receiver: Receiver<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    }

    impl Site {
        async fn connect(link: tokio::io::DuplexStream) -> Self {
            let (read, mut write) = tokio::io::split(link);
            let birth = FromSite::Birth {
                site: "bench-1".into(),
                boot_nonce: 77,
                last_lease_sequence: Some(4),
                stream: 9,
                lost: 0,
            };
            governor_uplink::send(&mut write, &birth).await.unwrap();
            Self {
                write,
                receiver: Receiver::new(BufReader::new(read)),
            }
        }

        /// The next lease: its sequence and setpoints, and when it came.
        async fn lease(&mut self) -> (u32, i32, i32, tokio::time::Instant) {
            loop {
                match self.receiver.next::<FromHost>().await.unwrap().unwrap() {
                    FromHost::Lease {
                        sequence,
                        setpoint_w,
                        setpoint_var,
                        duration_ms,
                        ..
                    } => {
                        assert_eq!(duration_ms, 6000);
                        let now = tokio::time::Instant::now();
                        return (sequence, setpoint_w, setpoint_var, now);
                    }
                    FromHost::Ack { .. } => {}
                }
            }
        }
    }

    /// Model predictive dispatch end to end over JSON lines, against a site
    /// with the node's lease rules and dispatch and a 300 Wh battery, so its
    /// state of charge moves in seconds: asked for 5000 W from 250 permille,
    /// some 30 s of full discharge above its floor of 100. The plan holds
    /// 5000 W while the horizon can't see the margin, then tapers onto it,
    /// and the site's clamp never once cuts a lease's setpoint. Each lease
    /// runs to its step's end plus the margin.
    #[tokio::test(start_paused = true)]
    async fn under_mpc_a_site_draining_toward_its_floor_is_never_cut_by_its_clamp() {
        use governor_core::dispatch::Dispatch;
        use governor_core::lease::{BootNonce, IssuerId, Lease, Leases};
        use governor_core::units::{Soc, Vars, Watts};
        use governor_node::site::{LEASES, LIMITS};

        const CAPACITY_WH: f64 = 300.0;
        let plant = mpc::Plant::new(LIMITS, 300, Duration::from_secs(1), 20, 10).unwrap();
        let origin = tokio::time::Instant::now();
        let leasing = Leasing::Mpc {
            config: Arc::new(mpc::Config {
                plant,
                step_ms: 1000,
                margin_ms: 500,
                profile: None,
                stale_ms: mpc::STALE_MS,
            }),
            origin,
        };
        let held = watch::Sender::new(Offer {
            setpoint_w: 5000,
            setpoint_var: 1000,
        });
        let streams = Mutex::new(Streams::default());
        let (host, site) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(host);
        let host = serve(read, write, &leasing, held.subscribe(), &streams);
        let site = async {
            let (read, mut write) = tokio::io::split(site);
            let birth = FromSite::Birth {
                site: "bench-1".into(),
                boot_nonce: 77,
                last_lease_sequence: None,
                stream: 9,
                lost: 0,
            };
            governor_uplink::send(&mut write, &birth).await.unwrap();
            let mut receiver = Receiver::new(BufReader::new(read));
            let clock = || {
                governor_core::time::Instant::from_millis(
                    tokio::time::Instant::now()
                        .duration_since(origin)
                        .as_millis() as u64,
                )
            };
            let mut leases = Leases::new(LEASES, BootNonce(77));
            let mut dispatch = Dispatch::new(LIMITS, clock());
            let mut energy_wh = CAPACITY_WH * 0.250;
            let soc =
                |energy_wh: f64| Soc::from_permille((energy_wh / CAPACITY_WH * 1000.0) as u16);
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            let (mut ticks, mut sequence, mut cuts) = (0u32, 0u64, 0u32);
            let (mut lowest, mut most) = (1000u16, 0i32);
            let mut sent = Vec::new();
            while ticks < 600 {
                tokio::select! {
                    message = receiver.next::<FromHost>() => {
                        let Some(FromHost::Lease { sequence, setpoint_w, setpoint_var, duration_ms, .. }) =
                            message.unwrap()
                        else {
                            continue;
                        };
                        let at = tokio::time::Instant::now().duration_since(origin).as_millis() as u64;
                        sent.push((at, setpoint_w, duration_ms));
                        let lease = Lease {
                            issuer: IssuerId(1),
                            boot_nonce: BootNonce(77),
                            sequence,
                            setpoint: Watts(setpoint_w),
                            reactive: Vars(setpoint_var),
                            duration: Duration::from_millis(u64::from(duration_ms)),
                        };
                        leases.offer(&lease, clock()).unwrap();
                    }
                    _ = tick.tick() => {
                        ticks += 1;
                        let now = clock();
                        let soc_now = soc(energy_wh);
                        let setpoint = leases.setpoint(now);
                        if let Some(setpoint) = setpoint
                            && dispatch.target(Some(setpoint), Some(soc_now)) != setpoint
                        {
                            cuts += 1;
                        }
                        let output = dispatch.step(now, setpoint, leases.reactive(now), Some(soc_now));
                        energy_wh -= f64::from(output.0) * 0.1 / 3600.0;
                        lowest = lowest.min(soc(energy_wh).permille());
                        most = most.max(output.0);
                        if ticks % 5 == 0 {
                            sequence += 1;
                            let sample = Sample {
                                time_ms: u64::from(ticks) * 100,
                                output_w: output.0,
                                output_var: dispatch.reactive_output().0,
                                soc_permille: soc(energy_wh).permille(),
                                lease_w: setpoint.map(|w| w.0),
                                lease_var: leases.reactive(now).map(|v| v.0),
                            };
                            let message = FromSite::Telemetry { stream: 9, sequence, replay: false, lost: 0, sample };
                            governor_uplink::send(&mut write, &message).await.unwrap();
                        }
                    }
                }
            }
            assert_eq!(cuts, 0, "the clamp cut a planned setpoint");
            assert_eq!(most, 5000, "it did discharge hard");
            assert!(lowest > 100, "the floor was never reached: {lowest}");
            let end = soc(energy_wh).permille();
            assert!((105..=125).contains(&end), "ends near the margin: {end}");
            // Before the first sample there is nothing to plan from.
            assert_eq!(sent[0], (0, 0, 1500));
            for &(at, _, duration_ms) in &sent {
                let step_end = (at / 1000 + 1) * 1000;
                assert_eq!(at + u64::from(duration_ms), step_end + 500, "{at} ms");
            }
            // Three a step.
            assert!((178..=182).contains(&sent.len()), "{} leases", sent.len());
            drop(write);
        };
        let (served, ()) = tokio::join!(host, site);
        served.unwrap();
    }

    /// Under model predictive dispatch the host plans from the site's live
    /// records only: a replay is old news. Steps of a second.
    #[tokio::test(start_paused = true)]
    async fn under_mpc_a_replayed_record_is_not_planned_from() {
        let plant = mpc::Plant::new(
            governor_node::site::LIMITS,
            10_000,
            Duration::from_secs(1),
            5,
            10,
        )
        .unwrap();
        let origin = tokio::time::Instant::now();
        let leasing = Leasing::Mpc {
            config: Arc::new(mpc::Config {
                plant,
                step_ms: 1000,
                margin_ms: 500,
                profile: None,
                stale_ms: mpc::STALE_MS,
            }),
            origin,
        };
        let held = watch::Sender::new(Offer {
            setpoint_w: 3000,
            setpoint_var: 0,
        });
        let streams = Mutex::new(Streams::default());
        let (host, site) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(host);
        let host = serve(read, write, &leasing, held.subscribe(), &streams);
        let site = async {
            let mut site = Site::connect(site).await;
            let next = async |site: &mut Site| loop {
                if let FromHost::Lease {
                    setpoint_w,
                    duration_ms,
                    ..
                } = site.receiver.next::<FromHost>().await.unwrap().unwrap()
                {
                    let at = tokio::time::Instant::now()
                        .duration_since(origin)
                        .as_millis();
                    return (at, setpoint_w, duration_ms);
                }
            };
            assert_eq!(next(&mut site).await, (0, 0, 1500));
            // The record says 3000 W at 496 permille, as a replay.
            send_record(&mut site.write, 9, 1, true).await;
            for _ in 0..2 {
                next(&mut site).await;
            }
            assert_eq!(
                next(&mut site).await,
                (1000, 0, 1500),
                "the replay changed nothing"
            );
            send_record(&mut site.write, 9, 2, false).await;
            for _ in 0..2 {
                next(&mut site).await;
            }
            assert_eq!(
                next(&mut site).await,
                (2000, 3000, 1500),
                "planned from the live one"
            );
            drop(site.write);
        };
        let (served, ()) = tokio::join!(host, site);
        served.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_changes_the_next_lease_at_once() {
        let desk = Desk::new(Held::new(3000, 1500).unwrap());
        let streams = Mutex::new(Streams::default());
        let (host, site) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(host);
        let host = serve(
            read,
            write,
            &Leasing::Fixed { duration_ms: 6000 },
            desk.watch(),
            &streams,
        );
        let site = async {
            let mut site = Site::connect(site).await;
            let (sequence, w, var, first) = site.lease().await;
            assert_eq!((sequence, w, var), (5, 3000, 1500), "above the birth's 4");
            // With no commands, the setpoints hold and the lease is renewed
            // a third of the duration on.
            let (sequence, w, var, renewed) = site.lease().await;
            assert_eq!((sequence, w, var), (6, 3000, 1500));
            assert_eq!(renewed - first, Duration::from_secs(2));

            tokio::time::sleep(Duration::from_millis(700)).await;
            let sent = tokio::time::Instant::now();
            assert_eq!(desk.apply("real-up"), "held 3500 W, 1500 var");
            let (sequence, w, var, fresh) = site.lease().await;
            assert_eq!((sequence, w, var), (7, 3500, 1500), "a fresh lease");
            assert_eq!(fresh, sent, "at once, not at the next renewal");

            // Renewals carry on from the fresh lease, with the new setpoints.
            let (sequence, w, var, renewed) = site.lease().await;
            assert_eq!((sequence, w, var), (8, 3500, 1500));
            assert_eq!(renewed - fresh, Duration::from_secs(2));

            // Each change is a fresh lease, up to the limit.
            assert_eq!(desk.apply("reactive-up"), "held 3500 W, 2050 var");
            let (sequence, _, var, _) = site.lease().await;
            assert_eq!((sequence, var), (9, 2050));
            assert_eq!(desk.apply("reactive-up"), "held 3500 W, 2200 var");
            assert_eq!(site.lease().await.2, 2200);

            // A refused command sends nothing new: the next lease is the
            // renewal, a third of the duration on.
            let before = tokio::time::Instant::now();
            assert!(desk.apply("reactive-up").starts_with("refused"));
            let (_, _, var, renewed) = site.lease().await;
            assert_eq!(var, 2200);
            assert_eq!(renewed - before, Duration::from_secs(2), "only the renewal");
            drop(site.write);
        };
        let (served, ()) = tokio::join!(host, site);
        served.unwrap();
    }

    /// The same over loopback sockets, with the command sent the way
    /// `governor_upstream send` sends it. Leases last a minute, so the next
    /// renewal is 20 s away and a lease that comes sooner is the fresh one;
    /// the timeouts only stop a broken build from hanging.
    #[tokio::test]
    async fn a_command_sent_by_hand_reaches_the_sites_next_lease() {
        const HANG: Duration = Duration::from_secs(10);
        let commands = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let commands_at = commands.local_addr().unwrap().to_string();
        let sites = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sites_at = sites.local_addr().unwrap();
        let desk = Arc::new(Desk::new(Held::new(-1000, 0).unwrap()));
        tokio::spawn(take_commands(commands, Arc::clone(&desk)));
        let offers = desk.watch();
        tokio::spawn(async move {
            let (stream, _) = sites.accept().await.unwrap();
            let (read, write) = stream.into_split();
            let streams = Mutex::new(Streams::default());
            serve(
                read,
                write,
                &Leasing::Fixed {
                    duration_ms: 60_000,
                },
                offers,
                &streams,
            )
            .await
        });

        let link = tokio::net::TcpStream::connect(sites_at).await.unwrap();
        let (read, mut write) = link.into_split();
        let birth = FromSite::Birth {
            site: "bench-1".into(),
            boot_nonce: 77,
            last_lease_sequence: None,
            stream: 9,
            lost: 0,
        };
        governor_uplink::send(&mut write, &birth).await.unwrap();
        let mut receiver = Receiver::new(BufReader::new(read));
        let mut lease = async || {
            let message = tokio::time::timeout(HANG, receiver.next())
                .await
                .expect("no lease")
                .unwrap()
                .unwrap();
            match message {
                FromHost::Lease {
                    sequence,
                    setpoint_w,
                    setpoint_var,
                    ..
                } => (sequence, setpoint_w, setpoint_var),
                FromHost::Ack { .. } => panic!("an ack with no telemetry"),
            }
        };
        assert_eq!(lease().await, (1, -1000, 0));

        let reply = tokio::time::timeout(HANG, commands::send(&commands_at, Command::ReactiveDown))
            .await
            .expect("no reply")
            .unwrap();
        assert_eq!(reply, "held -1000 W, -550 var");
        assert_eq!(lease().await, (2, -1000, -550));
    }

    /// Where a test's log lines go, to be read back. The Sparkplug mode's
    /// tests use it too.
    #[derive(Clone, Default)]
    pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

    /// What keeps a capture going: dropped, the thread logs as before.
    pub(crate) struct Capturing {
        _default: tracing::subscriber::DefaultGuard,
        _second: tracing::Dispatch,
    }

    impl Captured {
        /// Sends what this thread logs, the tasks of a `#[tokio::test]`'s
        /// runtime included, to a new capture until the guard is dropped.
        ///
        /// tracing caches, for each place that logs, whether anyone wants
        /// it. While exactly one subscriber is registered, it works that out
        /// from the default of whichever thread logs there first, so a test
        /// running beside this one, with no subscriber of its own, could
        /// mark the summary's `info!` as wanted by nobody, and every line
        /// this test expects would go unlogged. A second subscriber, which
        /// takes nothing, makes tracing ask every registered subscriber
        /// instead, this one among them.
        pub(crate) fn start() -> (Self, Capturing) {
            let log = Self::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let capturing = Capturing {
                _default: tracing::subscriber::set_default(subscriber),
                _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            };
            (log, capturing)
        }
    }

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        /// The summary lines logged so far, the ones the drill reads.
        pub(crate) fn summaries(&self) -> Vec<String> {
            let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            log.lines()
                .filter(|line| line.contains("telemetry: "))
                .map(String::from)
                .collect()
        }
    }

    /// A number from a log line's `name=value` field.
    pub(crate) fn field(line: &str, name: &str) -> u64 {
        let at = line
            .find(&format!(" {name}="))
            .unwrap_or_else(|| panic!("no {name} in {line}"));
        let value = &line[at + name.len() + 2..];
        let end = value
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len());
        value[..end].parse().unwrap()
    }

    /// One telemetry line as the gateway sends it, and how long it is with
    /// its newline.
    async fn send_record<W: AsyncWrite + Unpin>(
        write: &mut W,
        stream: u64,
        sequence: u64,
        replay: bool,
    ) -> u64 {
        let message = FromSite::Telemetry {
            stream,
            sequence,
            replay,
            lost: 0,
            sample: record("bench-1", stream, sequence).sample,
        };
        governor_uplink::send(write, &message).await.unwrap() as u64
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_the_host_already_holds_counts_as_unflagged_unless_it_is_a_replay() {
        let (log, _capturing) = Captured::start();

        let streams = Mutex::new(Streams::default());
        let fixed = watch::Sender::new(Offer {
            setpoint_w: 3000,
            setpoint_var: 0,
        });
        let (host, site) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(host);
        let host = serve(
            read,
            write,
            &Leasing::Fixed { duration_ms: 3300 },
            fixed.subscribe(),
            &streams,
        );
        let site = async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut read, mut write) = tokio::io::split(site);
            let birth = FromSite::Birth {
                site: "bench-1".into(),
                boot_nonce: 77,
                last_lease_sequence: None,
                stream: 9,
                lost: 0,
            };
            governor_uplink::send(&mut write, &birth).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            send_record(&mut write, 9, 1, false).await;
            // Sent again: once flagged, as a site must, and twice not.
            send_record(&mut write, 9, 1, true).await;
            send_record(&mut write, 9, 1, false).await;
            send_record(&mut write, 9, 1, false).await;
            // A new record flagged is no duplicate, flagged or not.
            send_record(&mut write, 9, 2, true).await;
            tokio::time::sleep(Duration::from_millis(1000)).await;
            write.shutdown().await.unwrap();
            let mut sent = Vec::new();
            read.read_to_end(&mut sent).await.unwrap();
        };
        let (served, ()) = tokio::join!(host, site);
        served.unwrap();
        let summaries = log.summaries();
        let total = |name: &str| -> u64 { summaries.iter().map(|line| field(line, name)).sum() };
        assert_eq!(total("duplicates"), 3, "{summaries:#?}");
        assert_eq!(total("unflagged"), 2, "{summaries:#?}");
    }

    /// Leases go out every 1.1 s (a 3.3 s duration) and summaries come once
    /// a second, so no lease is sent at the same instant as a summary.
    #[tokio::test(start_paused = true)]
    async fn each_summary_counts_the_bytes_each_way_by_kind_since_the_last() {
        let (log, _capturing) = Captured::start();

        let streams = Mutex::new(Streams::default());
        let fixed = watch::Sender::new(Offer {
            setpoint_w: 3000,
            setpoint_var: 1500,
        });
        let (host, site) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(host);
        let host = serve(
            read,
            write,
            &Leasing::Fixed { duration_ms: 3300 },
            fixed.subscribe(),
            &streams,
        );
        let site = async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut read, mut write) = tokio::io::split(site);
            let birth = FromSite::Birth {
                site: "bench-1".into(),
                boot_nonce: 77,
                last_lease_sequence: None,
                stream: 9,
                lost: 0,
            };
            let birth = governor_uplink::send(&mut write, &birth).await.unwrap() as u64;
            // The host's timers both fire at once at the start: past that,
            // so the first lease goes out and nothing is acknowledged yet.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let live_1 = send_record(&mut write, 9, 1, false).await;
            let replay_1 = send_record(&mut write, 9, 1, true).await;
            write.write_all(b"oops\n").await.unwrap();
            let elsewhere = send_record(&mut write, 10, 1, false).await;
            let live_2 = send_record(&mut write, 9, 2, false).await;
            // The first summary comes at 1 s. The second, at 2 s, has
            // nothing new to say, so it's skipped, and its bytes go in the
            // third, at 3 s.
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let live_3 = send_record(&mut write, 9, 3, false).await;
            // At 3.1 s, after the third summary and before the next lease.
            tokio::time::sleep(Duration::from_millis(500)).await;
            // Closing the site's side ends the connection: the host sees
            // the end of the stream, returns, and closes its side too.
            write.shutdown().await.unwrap();

            // Every byte the host sent, one message a line.
            let mut sent = Vec::new();
            read.read_to_end(&mut sent).await.unwrap();
            let sent = String::from_utf8(sent).unwrap();
            let lengths = |kind: &str| -> Vec<u64> {
                sent.lines()
                    .filter(|line| line.starts_with(&format!(r#"{{"type":"{kind}""#)))
                    .map(|line| line.len() as u64 + 1)
                    .collect()
            };
            let (leases, acks) = (lengths("lease"), lengths("ack"));
            assert_eq!(
                (leases.len(), acks.len()),
                (3, 2),
                "at 0, 1.1 and 2.2 s; at 1 and 3 s"
            );
            let summaries = log.summaries();
            assert_eq!(summaries.len(), 2, "{summaries:#?}");

            let first = &summaries[0];
            assert_eq!(field(first, "connected_ms"), 1000);
            assert_eq!(
                field(first, "live"),
                2,
                "the other stream's record isn't counted"
            );
            assert_eq!(field(first, "live_bytes"), live_1 + live_2);
            assert_eq!(field(first, "replay_bytes"), replay_1);
            assert_eq!(field(first, "other_bytes"), birth + 5 + elsewhere);
            assert_eq!(field(first, "leases"), 1);
            assert_eq!(field(first, "lease_bytes"), leases[0]);
            assert_eq!(field(first, "acks"), 1);
            assert_eq!(field(first, "ack_bytes"), acks[0]);

            let second = &summaries[1];
            assert_eq!(field(second, "connected_ms"), 3000);
            assert_eq!(field(second, "live"), 1);
            assert_eq!(field(second, "live_bytes"), live_3);
            assert_eq!(field(second, "replay_bytes"), 0, "counted afresh");
            assert_eq!(field(second, "other_bytes"), 0);
            assert_eq!(field(second, "leases"), 2, "both since the first line");
            assert_eq!(
                field(second, "lease_bytes"),
                leases[1] + leases[2],
                "carried over"
            );
            assert_eq!(field(second, "acks"), 1);
            assert_eq!(field(second, "ack_bytes"), acks[1]);
        };
        let (served, ()) = tokio::join!(host, site);
        served.unwrap();
    }

    #[test]
    fn the_uplink_is_json_lines_unless_asked_for() {
        let json = |listen: &str| Uplink::Json {
            listen: listen.into(),
        };
        assert_eq!(parsed(&[]).uplink, json("127.0.0.1:7420"));
        assert_eq!(
            parsed(&["--listen", "127.0.0.1:9000"]).uplink,
            json("127.0.0.1:9000")
        );
        assert_eq!(
            parsed(&["--uplink", "json", "--listen", "127.0.0.1:9000"]).uplink,
            json("127.0.0.1:9000")
        );
    }

    #[test]
    fn sparkplug_takes_a_broker_certificates_a_group_and_a_host_id() {
        let id = |s: &str| Id::new(s).unwrap();
        assert_eq!(
            parsed(&["--uplink", "sparkplug", "--certs", "/tmp/certs"]).uplink,
            Uplink::Sparkplug {
                options: sparkplug::Options {
                    broker: "127.0.0.1:8883".parse().unwrap(),
                    group: id("bench"),
                    host_id: id("host"),
                    input_node: None,
                },
                certs: "/tmp/certs".into(),
            }
        );
        let options = parsed(&[
            "--uplink",
            "sparkplug",
            "--broker",
            "127.0.0.1:18883",
            "--certs",
            "/tmp/c",
            "--group",
            "plant",
            "--host-id",
            "scada-a",
            "--commands",
            "127.0.0.1:7422",
            "--input-node",
            "decoder-2",
        ]);
        assert_eq!(
            options.uplink,
            Uplink::Sparkplug {
                options: sparkplug::Options {
                    broker: "127.0.0.1:18883".parse().unwrap(),
                    group: id("plant"),
                    host_id: id("scada-a"),
                    input_node: Some(id("decoder-2")),
                },
                certs: "/tmp/c".into(),
            }
        );
        // The command port works in both modes.
        assert!(options.commands.is_some());
    }

    #[test]
    fn the_decoder_adapters_steps_need_setpoints_they_can_step() {
        let sparkplug = ["--uplink", "sparkplug", "--certs", "c"];
        let with = |rest: &[&str]| {
            let mut args = sparkplug.to_vec();
            args.extend_from_slice(rest);
            parse_args(&args)
        };
        // Either the command port or the adapter's node puts the setpoints
        // on a desk; neither leaves them fixed.
        let takes = |args: &[&str]| parsed(args).takes_commands();
        assert!(!takes(&[]));
        assert!(!takes(&sparkplug));
        assert!(takes(&["--commands", "127.0.0.1:7422"]));
        assert!(takes(&[
            "--uplink",
            "sparkplug",
            "--certs",
            "c",
            "--input-node",
            "argus-input"
        ]));
        // Without the adapter's node, anything goes, for testing a site's
        // own limits.
        assert!(with(&["--setpoint", "6000"]).is_ok());
        assert!(with(&["--input-node", "argus-input"]).is_ok());
        assert!(with(&["--input-node", "argus-input", "--setpoint", "-5000"]).is_ok());
        for bad in [
            &["--input-node", "argus-input", "--setpoint", "6000"][..],
            &["--input-node", "argus-input", "--reactive", "2750"],
            &[
                "--input-node",
                "argus-input",
                "--setpoint",
                "5000",
                "--reactive",
                "550",
            ],
        ] {
            let error = with(bad)
                .err()
                .unwrap_or_else(|| panic!("{bad:?} was taken"));
            assert!(error.starts_with("with --input-node,"), "{error}");
        }
    }

    #[test]
    fn uplink_options_that_dont_make_sense_are_refused() {
        for bad in [
            &["--uplink", "mqtt"][..],
            &["--uplink", "sparkplug"],
            &[
                "--uplink",
                "sparkplug",
                "--certs",
                "c",
                "--listen",
                "127.0.0.1:1",
            ],
            &["--certs", "c"],
            &["--broker", "127.0.0.1:1"],
            &["--group", "g"],
            &["--host-id", "h"],
            &["--input-node", "argus-input"],
            &["--uplink", "json", "--input-node", "argus-input"],
            &[
                "--uplink",
                "sparkplug",
                "--certs",
                "c",
                "--input-node",
                "a/b",
            ],
            &["--uplink", "sparkplug", "--certs", "c", "--input-node"],
            &["--uplink", "json", "--certs", "c"],
            &[
                "--uplink",
                "sparkplug",
                "--certs",
                "c",
                "--broker",
                "localhost:8883",
            ],
            &["--uplink", "sparkplug", "--certs", "c", "--group", "a/b"],
            &["--uplink", "sparkplug", "--certs", "c", "--group", ""],
            &["--uplink", "sparkplug", "--certs", "c", "--host-id", "h+"],
            &["--uplink", "sparkplug", "--certs", "c", "--host-id", "#"],
        ] {
            assert!(parse_args(bad).is_err(), "{bad:?} was taken");
        }
    }

    #[test]
    fn the_offer_has_no_vars_unless_asked_for() {
        assert_eq!(parsed(&[]).offer.setpoint_var, 0);
        let options = parsed(&["--setpoint", "-2000", "--reactive", "-1100"]);
        assert_eq!(options.offer.setpoint_w, -2000);
        assert_eq!(options.offer.setpoint_var, -1100, "absorbing");
        assert!(parse(["--reactive", "lots"].map(String::from).into_iter()).is_err());
    }

    #[test]
    fn a_damaged_record_file_is_refused() {
        let file = TempFile::new("damaged");
        std::fs::write(&file.0, "not a record\n").unwrap();
        let error = Streams::open(&file.0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().starts_with("line 1:"), "{error}");
    }
}
