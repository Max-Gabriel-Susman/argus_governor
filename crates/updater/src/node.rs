//! The node's kernel slots on the Level 3 host's TFTP root, the check of a
//! node bundle, and what the node reports through the gateway's health file.
//!
//! The loader reads the slots from the directory `governor` in the TFTP root
//! it booted from (docs/signed-boot.md):
//!
//! ```text
//! DIR/try               a or b: the slot to boot first
//! DIR/a/kernel.elf      a kernel
//! DIR/a/kernel.sig      its detached signature, by the node release key
//! DIR/a/confirmed       there once the updater has confirmed it: booting it
//!                       raises the loader's security floor to its version
//! DIR/b/...             the other slot, the same way
//! ```
//!
//! The try file is switched by writing a new one beside it and renaming it
//! over the old, so it always names one slot or the other. A slot is
//! installed only while the try file names the other, its `confirmed` mark
//! taken away first, so a kernel is never confirmed before its trial.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use governor_boot::choice::{self, Try, parse_try};
use governor_boot::signature;

use crate::machine::{NodeReport, Slot};
use crate::metadata::Target;
use crate::pack::sync_dir;

pub const KERNEL: &str = "kernel.elf";
pub const SIGNATURE: &str = "kernel.sig";
pub const CONFIRMED: &str = "confirmed";
pub const TRY: &str = "try";

/// How old the health file may be, and the node's telemetry in it, for a
/// report to count as fresh: three of the gateway's writes, as a gateway
/// trial allows.
pub const FRESH_MS: u64 = 3_000;

pub struct NodeSlots {
    dir: PathBuf,
}

impl NodeSlots {
    pub fn new(dir: &Path) -> io::Result<NodeSlots> {
        fs::create_dir_all(dir)?;
        Ok(NodeSlots { dir: dir.into() })
    }

    pub fn dir(&self, slot: Slot) -> PathBuf {
        self.dir.join(slot.name())
    }

    /// The slot the try file names, read as the loader reads it.
    pub fn try_slot(&self) -> Option<Slot> {
        match parse_try(&fs::read(self.dir.join(TRY)).ok()?) {
            Try::Slot(choice::Slot::A) => Some(Slot::A),
            Try::Slot(choice::Slot::B) => Some(Slot::B),
            _ => None,
        }
    }

    /// Points the try file at `slot`, or takes it away with `None`, which
    /// leaves the loader its built-in kernel.
    pub fn set_try(&self, slot: Option<Slot>) -> io::Result<()> {
        let path = self.dir.join(TRY);
        match slot {
            Some(slot) => replace(&path, format!("{}\n", slot.name()).as_bytes())?,
            None => match fs::remove_file(&path) {
                Ok(()) => sync_dir(&self.dir)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            },
        }
        Ok(())
    }

    pub fn confirmed(&self, slot: Slot) -> bool {
        self.dir(slot).join(CONFIRMED).is_file()
    }

    /// What `slot`'s signature says of its kernel, unchecked.
    pub fn manifest(&self, slot: Slot) -> Option<signature::Manifest> {
        signature::read(&fs::read(self.dir(slot).join(SIGNATURE)).ok()?).ok()
    }

    /// Puts `kernel` and its `sig` in `slot`: its `confirmed` mark taken
    /// away first, each file written beside its place and renamed into it.
    /// Refuses the slot the try file names.
    pub fn install(&self, slot: Slot, kernel: &[u8], sig: &[u8]) -> io::Result<()> {
        if self.try_slot() == Some(slot) {
            return Err(io::Error::other(format!(
                "slot {} is the one the try file names",
                slot.name()
            )));
        }
        let dir = self.dir(slot);
        fs::create_dir_all(&dir)?;
        match fs::remove_file(dir.join(CONFIRMED)) {
            Ok(()) => sync_dir(&dir)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        replace(&dir.join(KERNEL), kernel)?;
        replace(&dir.join(SIGNATURE), sig)?;
        sync_dir(&self.dir)
    }

    /// Marks `slot` confirmed.
    pub fn confirm(&self, slot: Slot) -> io::Result<()> {
        replace(&self.dir(slot).join(CONFIRMED), b"")
    }

    /// The confirmed slot to start the updater's state from on its first
    /// start: the one the try file names if it's confirmed, otherwise the
    /// confirmed one at the higher security version.
    pub fn confirmed_slot(&self) -> Option<(Slot, signature::Manifest)> {
        let confirmed = |slot| {
            self.confirmed(slot)
                .then(|| self.manifest(slot))
                .flatten()
                .map(|m| (slot, m))
        };
        if let Some(found) = self.try_slot().and_then(confirmed) {
            return Some(found);
        }
        [Slot::A, Slot::B]
            .into_iter()
            .filter_map(confirmed)
            .max_by_key(|(_, m)| m.security_version)
    }
}

/// A node bundle's kernel and signature, unpacked into `dir`, checked against
/// the node release key and against what targets lists: the signature must
/// hold over the kernel and give the target's version and security version.
pub fn check_bundle(
    dir: &Path,
    key: &[u8; 32],
    target: &Target,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let kernel = fs::read(dir.join(KERNEL)).map_err(|e| format!("{KERNEL}: {e}"))?;
    let sig = fs::read(dir.join(SIGNATURE)).map_err(|e| format!("{SIGNATURE}: {e}"))?;
    let manifest = signature::verify(key, &sig, &kernel)
        .map_err(|why| format!("the kernel's signature: {why}"))?;
    if manifest.version() != target.version {
        return Err(format!(
            "the kernel's signature gives version {}, not {}",
            manifest.version(),
            target.version
        ));
    }
    if u64::from(manifest.security_version) != target.security_version {
        return Err(format!(
            "the kernel's signature gives security version {}, not {}",
            manifest.security_version, target.security_version
        ));
    }
    Ok((kernel, sig))
}

/// The node release key's public half, as `xtask node-key` writes it: 64
/// hex digits.
pub fn read_key(path: &Path) -> Result<[u8; 32], String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = text.trim();
    let mut key = [0u8; 32];
    if text.len() != 64 {
        return Err(format!("{}: not 64 hex digits", path.display()));
    }
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16)
            .map_err(|_| format!("{}: not 64 hex digits", path.display()))?;
    }
    Ok(key)
}

/// What the node reports, from the gateway's health file `json`, read at
/// `now_ms`. The file must be from the gateway running now, `pid`, if the
/// updater knows it.
pub fn report(json: &[u8], now_ms: u64, pid: Option<u32>) -> NodeReport {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(json) else {
        return NodeReport::default();
    };
    let text = |v: &serde_json::Value| v.as_str().map(String::from);
    let file_fresh = value["time_ms"]
        .as_u64()
        .is_some_and(|t| now_ms.saturating_sub(t) < FRESH_MS)
        && pid.is_none_or(|pid| value["pid"].as_u64() == Some(u64::from(pid)));
    let node = &value["node"];
    let telemetry_fresh = node["telemetry_age_ms"]
        .as_u64()
        .is_some_and(|age| age < FRESH_MS);
    let restart = &node["restart"];
    NodeReport {
        fresh: file_fresh && telemetry_fresh,
        nonce: text(&node["boot_nonce"]),
        source: text(&node["boot"]["source"]),
        version: text(&node["boot"]["version"]),
        unanswered: (restart["outcome"].as_str() == Some("unanswered"))
            .then(|| text(&restart["boot_nonce"]))
            .flatten(),
    }
}

/// Leaves a restart request for the gateway (its `--node-restart` file): the
/// node's boot nonce, written whole.
pub fn request_restart(path: &Path, nonce: &str) -> io::Result<()> {
    replace(path, format!("{nonce}\n").as_bytes())
}

/// Writes `bytes` to `path` whole or not at all: a file beside it, synced,
/// then renamed over it.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".next");
    let temporary = path.with_file_name(name);
    let mut file = fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        sync_dir(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
