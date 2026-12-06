//! The repository on disk, as the update server serves it:
//!
//! ```text
//! DIR/metadata/N.root.json       every root
//! DIR/metadata/N.snapshot.json   every version of the other roles, never
//! DIR/metadata/N.targets.json    rewritten, so a site that read version N
//! DIR/metadata/N.rollout.json    of one can always fetch it again
//! DIR/metadata/timestamp.json    replaced in one rename each time
//! DIR/targets/NAME               the bundles
//! DIR/reports.jsonl              what the sites reported, one per line
//! ```
//!
//! And the keys, one PKCS#8 file per role (`root.key`, `targets.key`,
//! `snapshot.key`, `timestamp.key`, `rollout.key`) in a directory readable by
//! their owner only. Which keys are where is the point: root and targets stay
//! on the build machine (root offline, in practice), and the server holds
//! only snapshot, timestamp and rollout.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use governor_updater::keys::SigningKey;
use governor_updater::metadata::{Envelope, Snapshot, Timestamp, sign};
use governor_updater::pack::sync_dir;
use governor_updater::{repo, time};
use serde::de::DeserializeOwned;

/// How long each role's files are good for, in seconds.
#[derive(Clone, Copy, Debug)]
pub struct Lives {
    pub root: i64,
    pub targets: i64,
    pub snapshot: i64,
    pub rollout: i64,
    pub timestamp: i64,
}

impl Lives {
    /// A year for the offline root, 90 days for a release, a week for what
    /// the server re-signs by itself, and a day for the timestamp, so a frozen
    /// server is noticed within a day (docs/ota.md).
    pub const DEFAULT: Lives = Lives {
        root: 365 * 86_400,
        targets: 90 * 86_400,
        snapshot: 7 * 86_400,
        rollout: 7 * 86_400,
        timestamp: 86_400,
    };
}

pub fn expires(now: i64, life: i64) -> String {
    time::format(now + life)
}

pub const ROLES: [&str; 5] = ["root", "targets", "snapshot", "timestamp", "rollout"];

/// Makes the five keys in `dir`, which must not hold any yet.
pub fn generate_keys(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    for role in ROLES {
        if dir.join(format!("{role}.key")).exists() {
            return Err(io::Error::other(format!("{role}.key is there already")));
        }
    }
    for role in ROLES {
        let document = SigningKey::generate().map_err(io::Error::other)?;
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(format!("{role}.key")))?;
        file.write_all(&document)?;
        file.sync_all()?;
    }
    sync_dir(dir)
}

/// Loads `ROLE.key` from `dir`. A key anyone but its owner can read is
/// refused.
pub fn load_key(dir: &Path, role: &str) -> Result<SigningKey, String> {
    let path = dir.join(format!("{role}.key"));
    let meta = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{}: readable by others; chmod 600 it",
            path.display()
        ));
    }
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    SigningKey::from_pkcs8(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub struct Repository {
    dir: PathBuf,
}

impl Repository {
    pub fn create(dir: &Path) -> io::Result<Repository> {
        let repository = Repository { dir: dir.into() };
        if repository.metadata().join("1.root.json").exists() {
            return Err(io::Error::other(format!(
                "{} holds a repository already",
                dir.display()
            )));
        }
        fs::create_dir_all(repository.metadata())?;
        fs::create_dir_all(repository.targets())?;
        Ok(repository)
    }

    pub fn open(dir: &Path) -> io::Result<Repository> {
        let repository = Repository { dir: dir.into() };
        if !repository.metadata().join("1.root.json").is_file() {
            return Err(io::Error::other(format!(
                "{} holds no repository (no metadata/1.root.json)",
                dir.display()
            )));
        }
        Ok(repository)
    }

    pub fn metadata(&self) -> PathBuf {
        self.dir.join("metadata")
    }

    pub fn targets(&self) -> PathBuf {
        self.dir.join("targets")
    }

    pub fn reports(&self) -> PathBuf {
        self.dir.join("reports.jsonl")
    }

    /// The highest version of `role` there is, or 0.
    pub fn latest(&self, role: &str) -> io::Result<u64> {
        let suffix = format!(".{role}.json");
        let mut latest = 0;
        for entry in fs::read_dir(self.metadata())? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(n) = name
                .strip_suffix(&suffix)
                .and_then(|n| n.parse::<u64>().ok())
            {
                latest = latest.max(n);
            }
        }
        Ok(latest)
    }

    pub fn read(&self, role: &str, version: u64) -> io::Result<Vec<u8>> {
        fs::read(self.metadata().join(format!("{version}.{role}.json")))
    }

    /// The `signed` part of a file, as `T`.
    pub fn signed<T: DeserializeOwned>(&self, role: &str, version: u64) -> io::Result<T> {
        signed(&self.read(role, version)?)
    }

    /// Writes version `version` of `role`. A version, once written, is never
    /// replaced.
    pub fn write(&self, role: &str, version: u64, bytes: &[u8]) -> io::Result<()> {
        let path = self.metadata().join(format!("{version}.{role}.json"));
        let mut file = File::options().write(true).create_new(true).open(&path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        sync_dir(&self.metadata())
    }

    pub fn timestamp(&self) -> io::Result<Option<Timestamp>> {
        match fs::read(self.metadata().join("timestamp.json")) {
            Ok(bytes) => signed(&bytes).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write_timestamp(&self, bytes: &[u8]) -> io::Result<()> {
        replace(&self.metadata().join("timestamp.json"), bytes)
    }

    /// A new snapshot naming the latest targets and rollout, then a new
    /// timestamp naming it: what makes a release or a rollout change visible.
    pub fn publish(
        &self,
        snapshot_key: &SigningKey,
        timestamp_key: &SigningKey,
        lives: &Lives,
        now: i64,
    ) -> io::Result<u64> {
        let version = self.latest("snapshot")? + 1;
        let snapshot = repo::snapshot(
            version,
            &expires(now, lives.snapshot),
            self.latest("targets")?,
            self.latest("rollout")?,
        );
        let bytes = sign(&snapshot, &[snapshot_key]);
        self.write("snapshot", version, &bytes)?;
        self.stamp(version, &bytes, timestamp_key, lives, now)?;
        Ok(version)
    }

    /// A new timestamp naming the same snapshot, to keep it fresh.
    pub fn refresh_timestamp(
        &self,
        timestamp_key: &SigningKey,
        lives: &Lives,
        now: i64,
    ) -> io::Result<()> {
        let version = self.latest("snapshot")?;
        let bytes = self.read("snapshot", version)?;
        self.stamp(version, &bytes, timestamp_key, lives, now)
    }

    fn stamp(
        &self,
        snapshot_version: u64,
        snapshot: &[u8],
        key: &SigningKey,
        lives: &Lives,
        now: i64,
    ) -> io::Result<()> {
        let version = self.timestamp()?.map_or(0, |t| t.version) + 1;
        let timestamp = repo::timestamp(
            version,
            &expires(now, lives.timestamp),
            snapshot_version,
            snapshot,
        );
        self.write_timestamp(&sign(&timestamp, &[key]))
    }

    /// Seconds until the first of the timestamp, snapshot or rollout expires,
    /// with the life each was given, for the server's refresher.
    pub fn remaining(&self, now: i64) -> io::Result<[(&'static str, i64); 3]> {
        let left = |expires: &str| time::parse(expires).map_or(0, |at| at - now);
        let timestamp = self.timestamp()?.map_or(0, |t| left(&t.expires));
        let snapshot: Snapshot = self.signed("snapshot", self.latest("snapshot")?)?;
        let rollout: governor_updater::metadata::Rollout =
            self.signed("rollout", self.latest("rollout")?)?;
        Ok([
            ("timestamp", timestamp),
            ("snapshot", left(&snapshot.expires)),
            ("rollout", left(&rollout.expires)),
        ])
    }
}

pub fn signed<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(io::Error::other)?;
    serde_json::from_value(envelope.signed).map_err(io::Error::other)
}

/// Writes `bytes` to `path` through a temporary file and a rename, synced.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("next");
    let mut file = File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}
