//! governor_reaper: ends a remote session when its grant does, or when the
//! revocation list names its certificate (docs/remote-access.md). It
//! follows the gateway's sshd log, keeps each login's grant through the
//! rules in governor_access::reaper, and when one is due, finds the sshd
//! processes that hold the connection through /proc and signals them: TERM,
//! then KILL two seconds later if the connection is still there.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use governor_access::cli::Args;
use governor_access::krl::Krl;
use governor_access::proc_net::{self, Socket};
use governor_access::reaper::{Conn, End, Reaper};
use governor_access::sshd_log;

const USAGE: &str = "usage: governor_reaper (--journal UNIT | --log FILE) [OPTIONS]

  --journal UNIT   follow sshd's messages in the journal (journalctl -u UNIT)
  --log FILE       follow a file sshd writes with -E, from its start
  --revoked FILE   the key revocation list sshd reads (RevokedKeys); read
                   again whenever it changes
  --port PORT      the port sshd listens on (default 2222)
  --since SECONDS  with --journal, how far back to read at start, so sessions
                   that began before the reaper did are found (default 28800,
                   the longest grant)

Every line it logs starts with what it did: watching, ended, revocation list.";

/// How long a session may be past its end before the reaper notices: the
/// longest it sleeps between looks.
const POLL: Duration = Duration::from_secs(1);
/// How long sshd has to go after TERM before it gets KILL.
const GRACE: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") || args.is_empty() {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("governor_reaper: {message}");
            ExitCode::FAILURE
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn run(args: &[String]) -> Result<(), String> {
    let args = Args::parse(args, &[])?;
    args.only(&["--journal", "--log", "--revoked", "--port", "--since"])?;
    let port = match args.optional("--port") {
        Some(p) => p.parse().map_err(|_| format!("--port: {p} isn't a port"))?,
        None => 2222,
    };
    let lines = match (args.optional("--journal"), args.optional("--log")) {
        (Some(unit), None) => {
            let since = args.number("--since")?.unwrap_or(28800);
            journal(unit, now() - since as i64)?
        }
        (None, Some(path)) => follow(PathBuf::from(path)),
        _ => return Err("give one of --journal UNIT and --log FILE".into()),
    };
    let mut list = Revocations::new(args.optional("--revoked").map(PathBuf::from));
    list.reload();
    let mut reaper = Reaper::new();
    loop {
        let wait = reaper
            .deadline()
            .map_or(
                POLL,
                |d| Duration::from_secs((d - now()).clamp(0, 1) as u64),
            )
            .min(POLL);
        match lines.recv_timeout(wait) {
            Ok(line) => {
                if let Some(login) = sshd_log::accepted(&line) {
                    let peer = peer(&login.address, login.port);
                    let sockets = sockets();
                    if peer
                        .and_then(|p| proc_net::find(&sockets, port, p))
                        .is_none()
                    {
                        // An old line read at start, for a connection that's
                        // already closed.
                        continue;
                    }
                    let conn = Conn {
                        address: login.address.clone(),
                        port: login.port,
                    };
                    match reaper.accepted(&login, now(), list.krl.as_ref()) {
                        Some(end) => kill(&end, port),
                        None => println!("watching {} {}", show(&conn), key_id(&login)),
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("the log ended (did journalctl exit?)".into());
            }
        }
        list.reload();
        // Connections that closed on their own.
        let sockets = sockets();
        let open: Vec<Conn> = reaper.conns().cloned().collect();
        for conn in open {
            if peer(&conn.address, conn.port)
                .and_then(|p| proc_net::find(&sockets, port, p))
                .is_none()
            {
                reaper.gone(&conn);
            }
        }
        for end in reaper.tick(now(), list.krl.as_ref()) {
            kill(&end, port);
        }
    }
}

fn key_id(login: &sshd_log::Accepted) -> &str {
    match &login.key {
        sshd_log::AcceptedKey::Certificate { id, .. } => id,
        sshd_log::AcceptedKey::Plain { key } => key,
    }
}

fn show(conn: &Conn) -> String {
    format!("{} port {}", conn.address, conn.port)
}

fn peer(address: &str, port: u16) -> Option<(IpAddr, u16)> {
    Some((address.parse().ok()?, port))
}

/// The revocation list, read again when its file changes. A list that
/// can't be read keeps the last one that could: sshd, which reads the same
/// file, refuses every login while it's unreadable.
struct Revocations {
    path: Option<PathBuf>,
    seen: Option<(SystemTime, u64)>,
    krl: Option<Krl>,
}

impl Revocations {
    fn new(path: Option<PathBuf>) -> Revocations {
        Revocations {
            path,
            seen: None,
            krl: None,
        }
    }

    fn reload(&mut self) {
        let Some(path) = &self.path else { return };
        let stamp = fs::metadata(path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        if stamp.is_none() || stamp == self.seen {
            return;
        }
        self.seen = stamp;
        match fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| Krl::parse(&bytes).map_err(|e| e.to_string()))
        {
            Ok(krl) => {
                println!(
                    "revocation list {} version {} read",
                    path.display(),
                    krl.version
                );
                self.krl = Some(krl);
            }
            Err(e) => eprintln!(
                "revocation list {}: {e}; keeping the one before",
                path.display()
            ),
        }
    }
}

/// Every row of /proc/net/tcp and tcp6.
fn sockets() -> Vec<Socket> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(proc_net::socket)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The sshd processes holding the socket with this inode.
fn holders(inode: u64) -> BTreeSet<i32> {
    let mut pids = BTreeSet::new();
    let Ok(procs) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in procs.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        if fs::read_to_string(dir.join("comm"))
            .map(|c| c.trim() != "sshd")
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(fds) = fs::read_dir(dir.join("fd")) else {
            continue;
        };
        let holds = fds.flatten().any(|fd| {
            fs::read_link(fd.path())
                .ok()
                .and_then(|l| proc_net::socket_inode(&l.to_string_lossy()))
                == Some(inode)
        });
        if holds {
            pids.insert(pid);
        }
    }
    pids
}

fn inode(conn: &Conn, port: u16) -> Option<u64> {
    proc_net::find(&sockets(), port, peer(&conn.address, conn.port)?)
}

fn signal(pids: &BTreeSet<i32>, sig: libc::c_int) {
    for &pid in pids {
        // SAFETY: kill(2) with a pid read from /proc; at worst it names a
        // process that has already gone, and the call fails.
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn kill(end: &End, port: u16) {
    let what = format!("{} {} ({})", show(&end.conn), end.id, end.why.name());
    let Some(socket) = inode(&end.conn, port) else {
        println!("ended {what}: already closed");
        return;
    };
    let pids = holders(socket);
    if pids.is_empty() {
        eprintln!("ended {what}: no sshd process holds the connection (is the reaper root?)");
        return;
    }
    signal(&pids, libc::SIGTERM);
    let start = Instant::now();
    while start.elapsed() < GRACE {
        if inode(&end.conn, port) != Some(socket) {
            println!("ended {what}: sshd {pids:?} sent TERM");
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    signal(&holders(socket), libc::SIGKILL);
    println!("ended {what}: sshd {pids:?} sent TERM, then KILL");
}

/// sshd's messages from the journal, from `since` on, as they come.
fn journal(unit: &str, since: i64) -> Result<Receiver<String>, String> {
    let mut child = Command::new("journalctl")
        .args(["-u", unit, "-o", "cat", "-f", "--no-pager"])
        .arg(format!("--since=@{since}"))
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("journalctl: {e}"))?;
    let stdout = child.stdout.take().expect("piped");
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });
    Ok(receive)
}

/// A file's lines from its start, then each line as it's appended. If the
/// file is replaced or cut short, it's read again from the start.
fn follow(path: PathBuf) -> Receiver<String> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut at = 0u64;
        let mut partial = Vec::new();
        loop {
            match read_from(&path, &mut at, &mut partial) {
                Ok(lines) => {
                    for line in lines {
                        if send.send(line).is_err() {
                            return;
                        }
                    }
                }
                Err(_) => at = 0,
            }
            thread::sleep(Duration::from_millis(200));
        }
    });
    receive
}

fn read_from(path: &Path, at: &mut u64, partial: &mut Vec<u8>) -> std::io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length < *at {
        *at = 0;
        partial.clear();
    }
    file.seek(SeekFrom::Start(*at))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    *at += bytes.len() as u64;
    partial.extend_from_slice(&bytes);
    let mut lines = Vec::new();
    while let Some(i) = partial.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = partial.drain(..=i).collect();
        lines.push(String::from_utf8_lossy(&line[..i]).into_owned());
    }
    Ok(lines)
}
