//! governor_upstream: a stand-in for the primary host, for development and
//! the outage drill. Simulated: it gives every site that connects the same
//! lease, keeps their telemetry, and does nothing else.
//!
//!     cargo run -p governor_upstream -- [--listen ADDRESS] [--setpoint WATTS]
//!         [--reactive VARS] [--duration MS] [--record PATH]
//!
//! It renews each lease three times per duration, so one lost renewal doesn't
//! cost the site its power, and it numbers leases from just above the last one
//! the site's birth says it accepted. It keeps each telemetry record once, by
//! (site, stream, sequence), and acknowledges what it has kept once a second.
//!
//! Without --record it keeps only its place in each stream, in memory, and
//! forgets it when it stops. With it, each record goes into a file, one JSON
//! object per line, and the file is synced to disk before each
//! acknowledgment: the site deletes what an acknowledgment covers, so from
//! then on the file is the only copy. A restart reads the file back and
//! carries on, the way a real host's database would.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_uplink::{FromHost, FromSite, Receiver, Sample};
use serde::{Deserialize, Serialize};
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

/// The primary host's issuer ID, the only one a site takes leases from.
const ISSUER: u16 = 1;

/// How often the host acknowledges what it has stored.
const ACK_PERIOD: Duration = Duration::from_secs(1);

const USAGE: &str =
    "usage: governor_upstream [--listen ADDRESS] [--setpoint WATTS] [--reactive VARS]
                         [--duration MS] [--record PATH]
  --listen    where to wait for sites (default 127.0.0.1:7420)
  --setpoint  watts to offer, positive to discharge (default 3000)
  --reactive  vars to offer with them, positive to inject (default 0)
  --duration  each lease's duration in milliseconds, at least 300 (default 6000)
  --record    a file to keep records in, read back at the next start (default: none)";

/// What the command line asks for.
struct Options {
    listen: String,
    offer: Offer,
    record: Option<PathBuf>,
}

/// The lease every site gets.
#[derive(Clone, Copy)]
struct Offer {
    setpoint_w: i32,
    setpoint_var: i32,
    duration_ms: u32,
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
        Ok(Some(options)) => options,
        Ok(None) => {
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
    let (listen, offer) = (options.listen, options.offer);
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
        setpoint_var = offer.setpoint_var,
        duration_ms = offer.duration_ms,
        "waiting for sites"
    );
    let streams = Arc::new(Mutex::new(streams));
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
                    setpoint_var: offer.setpoint_var,
                    duration_ms: offer.duration_ms,
                };
                // The outage drill holds the site's output against the leases
                // the host sent: when, by the wall clock, and the boot nonce
                // each quoted. The line comes first, so a host killed in
                // between can only have logged a lease it didn't send, never
                // sent one it didn't log.
                let sent_ms = unix_ms();
                info!(site, boot_nonce, sequence, sent_ms, "sending a lease");
                governor_uplink::send(&mut write, &lease).await?;
                sequence = sequence.checked_add(1).ok_or_else(exhausted)?;
            }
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
                        governor_uplink::send(&mut write, &message).await?;
                    }
                    acked = through;
                }
                counts.log(&site, through);
            }
            message = receiver.next::<FromSite>() => match message {
                Ok(Some(FromSite::Telemetry { stream, sequence, replay, lost, sample })) => {
                    if stream != telemetry {
                        warn!(site, stream, "skipped a record from another stream");
                        continue;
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

/// Milliseconds since the Unix epoch, the time base of the samples' `time_ms`.
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// What arrived on one connection since its last summary line.
#[derive(Default)]
struct Counts {
    new: u32,
    replays: u32,
    duplicates: u32,
    /// The stream's loss count, as of the latest record.
    lost: u64,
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
            lost = self.lost,
            "telemetry: {last}"
        );
        *self = Self {
            lost: self.lost,
            ..Self::default()
        };
    }
}

/// The options, or `None` for --help.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut options = Options {
        listen: String::from("127.0.0.1:7420"),
        offer: Offer {
            setpoint_w: 3000,
            setpoint_var: 0,
            duration_ms: 6000,
        },
        record: None,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--listen" => options.listen = value()?,
            "--setpoint" => {
                options.offer.setpoint_w =
                    value()?.parse().map_err(|e| format!("--setpoint: {e}"))?
            }
            "--reactive" => {
                options.offer.setpoint_var =
                    value()?.parse().map_err(|e| format!("--reactive: {e}"))?
            }
            "--duration" => {
                options.offer.duration_ms =
                    value()?.parse().map_err(|e| format!("--duration: {e}"))?
            }
            "--record" => options.record = Some(value()?.into()),
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    if options.offer.duration_ms < 300 {
        return Err("--duration: at least 300 ms".into());
    }
    Ok(Some(options))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn parsed(args: &[&str]) -> Options {
        parse(args.iter().map(|arg| arg.to_string()))
            .unwrap()
            .unwrap()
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
