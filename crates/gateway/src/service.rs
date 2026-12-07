//! How the gateway tells others it's alive: systemd's notify protocol, and a
//! health file for the updater.
//!
//! Under a `Type=notify` unit, systemd passes a datagram socket in
//! `NOTIFY_SOCKET`. The gateway says `READY=1` once its control loop runs,
//! `WATCHDOG=1` from that loop every second, so a loop that stops gets the
//! gateway restarted after `WatchdogSec`, and `STOPPING=1` as it stops. With
//! no `NOTIFY_SOCKET`, as when it runs by hand, nothing is sent. This is the
//! protocol sd_notify(3) describes, written here in a few lines rather than
//! taken as a library.
//!
//! The health file (`--health PATH`) is written from the same loop every
//! second, by a rename, so a reader never sees half of one: the gateway's
//! process ID, the time, whether it's ready, whether its link is streaming
//! and when the host last acknowledged records, and the node's part: its
//! boot nonce, which kernel it runs (its boot record), how old its last
//! telemetry is, and what came of the last restart asked of it. The updater
//! judges a release on trial by it, the gateway's or the node's
//! (docs/ota.md).
//!
//! A restart of the node is asked for with a file (`--node-restart PATH`):
//! the boot nonce of the start to end, as 16 hex digits. The gateway reads
//! it once a second, removes it, and asks the node only if the nonce is
//! the node's own, so a request left over from before a restart ends
//! nothing.

use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

use governor_core::lease::BootNonce;
use governor_node::link::BootRecord;
use serde::Serialize;

use crate::health::LinkStatus;

/// Where systemd listens, if it does.
pub struct Notify {
    socket: Option<(UnixDatagram, NotifyAddress)>,
}

enum NotifyAddress {
    Path(PathBuf),
    /// A socket in Linux's abstract namespace, given as `@name`.
    Abstract(Vec<u8>),
}

impl Notify {
    pub fn from_env() -> Notify {
        let socket = std::env::var_os("NOTIFY_SOCKET").and_then(|value| {
            let value = value.into_encoded_bytes();
            let address = match value.split_first() {
                Some((b'@', name)) => NotifyAddress::Abstract(name.to_vec()),
                Some((b'/', _)) => {
                    NotifyAddress::Path(PathBuf::from(String::from_utf8(value).ok()?))
                }
                _ => return None,
            };
            Some((UnixDatagram::unbound().ok()?, address))
        });
        Notify { socket }
    }

    pub fn enabled(&self) -> bool {
        self.socket.is_some()
    }

    /// Sends `state` (`READY=1`, say). Without systemd, does nothing.
    pub fn send(&self, state: &str) -> io::Result<()> {
        let Some((socket, address)) = &self.socket else {
            return Ok(());
        };
        match address {
            NotifyAddress::Path(path) => socket.send_to(state.as_bytes(), path).map(|_| ()),
            NotifyAddress::Abstract(name) => {
                use std::os::linux::net::SocketAddrExt;
                let address = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
                socket.send_to_addr(state.as_bytes(), &address).map(|_| ())
            }
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HealthFile {
    pub pid: u32,
    pub time_ms: u64,
    pub ready: bool,
    pub streaming: bool,
    pub acked_ms: Option<u64>,
    /// The node, once it has answered.
    pub node: Option<NodeHealth>,
}

/// The node's part of the health file.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct NodeHealth {
    /// This start's nonce, as 16 hex digits.
    pub boot_nonce: String,
    /// The start's boot record, once it's been read.
    pub boot: Option<NodeBoot>,
    /// How long ago its last telemetry block was read, in ms.
    pub telemetry_age_ms: u64,
    /// What came of the last restart asked for.
    pub restart: Option<RestartRecord>,
    /// What the gateway made of this start's attestation, with `--attest`.
    pub attestation: Option<crate::attest::Report>,
}

/// The node's boot record, as the health file has it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct NodeBoot {
    /// "a", "b" or "built-in".
    pub source: &'static str,
    pub fallback: bool,
    pub version: String,
    pub security_version: u32,
    pub floor: u32,
}

impl NodeBoot {
    pub fn of(record: &BootRecord) -> NodeBoot {
        NodeBoot {
            source: record.source.slot().unwrap_or("built-in"),
            fallback: record.fallback,
            version: record.version().to_owned(),
            security_version: record.security_version,
            floor: record.floor,
        }
    }
}

/// A restart asked for, and what came of it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RestartRecord {
    pub boot_nonce: String,
    /// "sent", then "taken", "refused" or "unanswered"; or "stale" when
    /// the nonce wasn't the node's, and it was never sent.
    pub outcome: &'static str,
}

/// A boot nonce as the health file and the restart file write it.
pub fn nonce_text(nonce: BootNonce) -> String {
    format!("{:016x}", nonce.0)
}

/// Reads a restart request: one line with 16 hex digits, with or without
/// 0x. Anything else is refused, with what was wrong.
pub fn restart_request(text: &str) -> Result<BootNonce, String> {
    let digits = text.trim();
    let digits = digits.strip_prefix("0x").unwrap_or(digits);
    if digits.len() != 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("not 16 hex digits: {:?}", text.trim()));
    }
    u64::from_str_radix(digits, 16)
        .map(BootNonce)
        .map_err(|e| e.to_string())
}

/// Takes the restart request at `path`, if there is one: read, then
/// removed, so each is acted on once.
pub fn take_restart(path: &Path) -> Option<Result<BootNonce, String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(e.to_string())),
    };
    if let Err(e) = std::fs::remove_file(path) {
        return Some(Err(format!("can't remove it: {e}")));
    }
    Some(restart_request(&text))
}

impl HealthFile {
    pub fn now(status: LinkStatus, time_ms: u64, node: Option<NodeHealth>) -> HealthFile {
        HealthFile {
            pid: std::process::id(),
            time_ms,
            ready: true,
            streaming: status.streaming,
            acked_ms: status.acked_ms,
            node,
        }
    }

    /// Writes it to `path` through a temporary file beside it and a rename.
    /// Not synced: it's rewritten every second, and a power cut ends the
    /// trial it's read for anyway.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let json = serde_json::to_vec(self).map_err(io::Error::other)?;
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".next");
        std::fs::write(&temporary, json)?;
        std::fs::rename(&temporary, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notify_protocol_reaches_a_socket_by_path() {
        let dir = std::env::temp_dir().join(format!("notify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify");
        let _ = std::fs::remove_file(&path);
        let listener = UnixDatagram::bind(&path).unwrap();
        let notify = Notify {
            socket: Some((
                UnixDatagram::unbound().unwrap(),
                NotifyAddress::Path(path.clone()),
            )),
        };
        notify.send("READY=1").unwrap();
        let mut buffer = [0; 64];
        let n = listener.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"READY=1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_systemd_nothing_is_sent() {
        let notify = Notify { socket: None };
        assert!(!notify.enabled());
        notify.send("WATCHDOG=1").unwrap();
    }

    #[test]
    fn the_health_file_is_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("health.json");
        let status = LinkStatus {
            streaming: true,
            acked_ms: Some(5),
        };
        HealthFile::now(status, 9, None).write(&path).unwrap();
        let read: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(read["pid"], std::process::id());
        assert_eq!(read["time_ms"], 9);
        assert_eq!(read["streaming"], true);
        assert_eq!(read["acked_ms"], 5);
        assert!(!dir.join("health.json.next").exists());

        // A reader that opened the file before the next write still reads
        // the old one whole: the write is a new file renamed over it, never
        // a change to the file the reader has open.
        let mut before = std::fs::File::open(&path).unwrap();
        HealthFile::now(LinkStatus::default(), 10, None)
            .write(&path)
            .unwrap();
        let mut old = String::new();
        std::io::Read::read_to_string(&mut before, &mut old).unwrap();
        let old: serde_json::Value = serde_json::from_str(&old).unwrap();
        assert_eq!(old["time_ms"], 9);
        let new: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(new["time_ms"], 10);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_health_file_carries_the_node() {
        let mut version = [0; 32];
        version[..5].copy_from_slice(b"0.2.0");
        let record = BootRecord {
            source: governor_node::link::BootSource::SlotB,
            fallback: false,
            version,
            security_version: 2,
            floor: 1,
        };
        let node = NodeHealth {
            boot_nonce: nonce_text(BootNonce(0xAB)),
            boot: Some(NodeBoot::of(&record)),
            telemetry_age_ms: 120,
            restart: Some(RestartRecord {
                boot_nonce: nonce_text(BootNonce(0xAA)),
                outcome: "taken",
            }),
            attestation: None,
        };
        let json =
            serde_json::to_value(HealthFile::now(LinkStatus::default(), 1, Some(node))).unwrap();
        assert_eq!(json["node"]["boot_nonce"], "00000000000000ab");
        assert_eq!(json["node"]["boot"]["source"], "b");
        assert_eq!(json["node"]["boot"]["version"], "0.2.0");
        assert_eq!(json["node"]["boot"]["security_version"], 2);
        assert_eq!(json["node"]["telemetry_age_ms"], 120);
        assert_eq!(json["node"]["restart"]["outcome"], "taken");
        let built_in = NodeBoot::of(&BootRecord::SIMULATED);
        assert_eq!(built_in.source, "built-in");
        assert_eq!(built_in.version, "simulated");
    }

    #[test]
    fn a_restart_request_is_16_hex_digits_taken_once() {
        assert_eq!(restart_request("00000000000000ab\n"), Ok(BootNonce(0xAB)));
        assert_eq!(restart_request("0x00000000000000AB"), Ok(BootNonce(0xAB)));
        for bad in [
            "",
            "ab",
            "00000000000000ag",
            "000000000000000ab",
            "-0000000000000ab",
        ] {
            assert!(restart_request(bad).is_err(), "{bad:?}");
        }
        let dir = std::env::temp_dir().join(format!("restart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("node-restart");
        assert_eq!(take_restart(&path), None);
        std::fs::write(&path, nonce_text(BootNonce(7))).unwrap();
        assert_eq!(take_restart(&path), Some(Ok(BootNonce(7))));
        assert!(!path.exists());
        assert_eq!(take_restart(&path), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
