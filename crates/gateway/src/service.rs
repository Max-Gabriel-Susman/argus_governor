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
//! and when the host last acknowledged records. The updater judges a release
//! on trial by it (docs/ota.md).

use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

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
}

impl HealthFile {
    pub fn now(status: LinkStatus, time_ms: u64) -> HealthFile {
        HealthFile {
            pid: std::process::id(),
            time_ms,
            ready: true,
            streaming: status.streaming,
            acked_ms: status.acked_ms,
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
        HealthFile::now(status, 9).write(&path).unwrap();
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
        HealthFile::now(LinkStatus::default(), 10)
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
}
