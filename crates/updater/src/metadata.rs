//! The Update Framework's metadata (TUF 1.0), the part the updater needs, and
//! the checks a device makes before it believes any of it.
//!
//! Five roles, each a file signed by its own keys:
//!
//! - `root` lists every role's keys and threshold. Devices ship with one and
//!   move forward one version at a time, each new root signed by enough keys
//!   of the old one and of itself.
//! - `timestamp` names the current snapshot, with its length and hash, and
//!   expires within a day, so a frozen server is noticed within a day.
//! - `snapshot` names the version of every other file, so a server can't
//!   pair an old targets file with a new rollout.
//! - `targets` lists every bundle by length and SHA-256, with its part, version
//!   and security version, and delegates the rollout to its own keys.
//! - `rollout` (delegated by targets) says which version each ring of sites
//!   runs. It can only name bundles targets lists.
//!
//! Each file is `{"signed": {...}, "signatures": [{"keyid", "sig"}]}`, the
//! signatures over the canonical form of `signed`. The checks here take the
//! wall-clock time as seconds since the epoch and do no I/O; the updater
//! fetches the files and hands their bytes in.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical;
use crate::keys::{Key, SigningKey, sha256_hex, unhex};
use crate::time;
use crate::version;

pub const SPEC_VERSION: &str = "1.0";

/// A file's outer layer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub signed: Value,
    pub signatures: Vec<Signature>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub keyid: String,
    /// The Ed25519 signature, in hex.
    pub sig: String,
}

/// Which keys may sign a role, and how many of them must.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub keyids: Vec<String>,
    pub threshold: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    #[serde(rename = "_type")]
    pub kind: String,
    pub spec_version: String,
    pub version: u64,
    pub expires: String,
    pub keys: BTreeMap<String, Key>,
    pub roles: BTreeMap<String, Role>,
}

/// A file named in the timestamp or the snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaFile {
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hashes: Option<Hashes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hashes {
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timestamp {
    #[serde(rename = "_type")]
    pub kind: String,
    pub spec_version: String,
    pub version: u64,
    pub expires: String,
    pub meta: BTreeMap<String, MetaFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(rename = "_type")]
    pub kind: String,
    pub spec_version: String,
    pub version: u64,
    pub expires: String,
    pub meta: BTreeMap<String, MetaFile>,
}

/// A bundle, as targets lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetFile {
    pub length: u64,
    pub hashes: Hashes,
    pub custom: TargetCustom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetCustom {
    /// What the bundle is for: `gateway` or `host-os`.
    pub part: String,
    pub version: String,
    pub security_version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegations {
    pub keys: BTreeMap<String, Key>,
    pub roles: Vec<DelegatedRole>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedRole {
    pub name: String,
    pub keyids: Vec<String>,
    pub threshold: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Targets {
    #[serde(rename = "_type")]
    pub kind: String,
    pub spec_version: String,
    pub version: u64,
    pub expires: String,
    pub targets: BTreeMap<String, TargetFile>,
    pub delegations: Delegations,
}

/// One ring of sites, and the version of each part it should run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ring {
    pub name: String,
    pub sites: Vec<String>,
    pub versions: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollout {
    #[serde(rename = "_type")]
    pub kind: String,
    pub spec_version: String,
    pub version: u64,
    pub expires: String,
    pub rings: Vec<Ring>,
    /// The SSH key revocation list every site's sshd refuses certificates
    /// from (docs/remote-access.md), if one has been published. It rides
    /// in the rollout, signed by the online key, so a revocation reaches
    /// the sites at their next check, without a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocations: Option<Revocations>,
}

/// The revocation list's file, served under `/targets/` by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revocations {
    pub name: String,
    pub length: u64,
    pub hashes: Hashes,
}

/// The largest revocation list a site fetches. A list of a few thousand
/// serials and keys is tens of kilobytes.
pub const REVOCATIONS_LIMIT: u64 = 1024 * 1024;

/// Whether `name` can be the revocation list's file name: one plain file
/// name, which the server serves and nothing can turn into a path.
pub fn revocations_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// Why metadata wasn't believed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not JSON, not the shape the role has, or a float where only whole
    /// numbers go.
    Malformed {
        role: &'static str,
        why: String,
    },
    /// Fewer valid signatures from the role's keys than its threshold.
    Signatures {
        role: &'static str,
        valid: u32,
        threshold: u32,
    },
    Expired {
        role: &'static str,
        expires: String,
    },
    /// A version below one already trusted.
    Rollback {
        role: &'static str,
        trusted: u64,
        got: u64,
    },
    /// Not the version the file above it named.
    WrongVersion {
        role: &'static str,
        named: u64,
        got: u64,
    },
    /// Not the length or hash the file above it named.
    WrongFile {
        role: &'static str,
    },
    /// The rollout names a version targets doesn't list.
    Unlisted {
        part: String,
        version: String,
    },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Malformed { role, why } => write!(f, "{role}: malformed: {why}"),
            Refused::Signatures {
                role,
                valid,
                threshold,
            } => write!(f, "{role}: {valid} valid signatures, {threshold} needed"),
            Refused::Expired { role, expires } => write!(f, "{role}: expired at {expires}"),
            Refused::Rollback { role, trusted, got } => write!(
                f,
                "{role}: version {got} is below the trusted version {trusted}"
            ),
            Refused::WrongVersion { role, named, got } => {
                write!(f, "{role}: version {got}, but {named} was named")
            }
            Refused::WrongFile { role } => {
                write!(f, "{role}: not the length or hash it was named with")
            }
            Refused::Unlisted { part, version } => {
                write!(f, "rollout: {part} {version} isn't a listed bundle")
            }
        }
    }
}

/// Parses a file and checks its signatures against `keys` and `role`, then
/// reads `signed` as `T`.
fn open<T: DeserializeOwned>(
    name: &'static str,
    bytes: &[u8],
    keys: &BTreeMap<String, Key>,
    role: &Role,
) -> Result<T, Refused> {
    let malformed = |why: String| Refused::Malformed { role: name, why };
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|e| malformed(e.to_string()))?;
    let message = canonical::encode(&envelope.signed).ok_or_else(|| malformed("a float".into()))?;
    let valid = count_valid(&message, &envelope.signatures, keys, role);
    if role.threshold == 0 || valid < role.threshold {
        return Err(Refused::Signatures {
            role: name,
            valid,
            threshold: role.threshold,
        });
    }
    let kind = envelope.signed.get("_type").and_then(Value::as_str);
    if kind != Some(name) {
        return Err(malformed(format!("_type is {kind:?}")));
    }
    serde_json::from_value(envelope.signed).map_err(|e| malformed(e.to_string()))
}

/// How many of the role's keys signed `message`. A key counts once however
/// many signatures name it, and a key the role doesn't list counts for
/// nothing.
fn count_valid(
    message: &[u8],
    signatures: &[Signature],
    keys: &BTreeMap<String, Key>,
    role: &Role,
) -> u32 {
    let mut counted: Vec<&str> = Vec::new();
    for signature in signatures {
        let id = signature.keyid.as_str();
        if counted.contains(&id) || !role.keyids.iter().any(|k| k == id) {
            continue;
        }
        let (Some(key), Some(sig)) = (keys.get(id), unhex(&signature.sig)) else {
            continue;
        };
        // The map's key must be the key's own ID, or a role could list one
        // key under another's name.
        if key.id() == id && key.verifies(message, &sig) {
            counted.push(id);
        }
    }
    counted.len() as u32
}

fn fresh(role: &'static str, expires: &str, now: i64) -> Result<(), Refused> {
    match time::parse(expires) {
        Some(at) if now < at => Ok(()),
        _ => Err(Refused::Expired {
            role,
            expires: expires.into(),
        }),
    }
}

fn role<'a>(root: &'a Root, name: &'static str) -> Result<&'a Role, Refused> {
    root.roles.get(name).ok_or_else(|| Refused::Malformed {
        role: "root",
        why: format!("no {name} role"),
    })
}

/// What a device trusts between checks: the root, and the highest version it
/// has accepted of each other role. It's kept in the updater's state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trust {
    pub root: Root,
    pub timestamp: u64,
    pub snapshot: u64,
    pub targets: u64,
    pub rollout: u64,
}

/// One check's worth of metadata that passed: what the device may act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fresh {
    pub timestamp: Timestamp,
    pub snapshot: Snapshot,
    pub targets: Targets,
    pub rollout: Rollout,
}

impl Trust {
    /// Trust in a root shipped with the device. Its signatures are checked
    /// against itself, so a damaged copy is refused, but not its expiry:
    /// a device may first start long after it was built, and the next root
    /// it fetches says how things stand.
    pub fn from_shipped(bytes: &[u8]) -> Result<Trust, Refused> {
        let envelope: Envelope = serde_json::from_slice(bytes).map_err(|e| Refused::Malformed {
            role: "root",
            why: e.to_string(),
        })?;
        let root: Root =
            serde_json::from_value(envelope.signed).map_err(|e| Refused::Malformed {
                role: "root",
                why: e.to_string(),
            })?;
        let keys = root.keys.clone();
        let own = role(&root, "root")?.clone();
        let root: Root = open("root", bytes, &keys, &own)?;
        Ok(Trust {
            root,
            timestamp: 0,
            snapshot: 0,
            targets: 0,
            rollout: 0,
        })
    }

    /// The next root, version N + 1, signed by a threshold of the current
    /// root's root keys and of its own. A new timestamp or snapshot key
    /// forgets the versions trusted under the old one (TUF's defence after a
    /// compromised key is rotated out).
    pub fn rotate(&mut self, bytes: &[u8]) -> Result<(), Refused> {
        let old = role(&self.root, "root")?.clone();
        let next: Root = open("root", bytes, &self.root.keys, &old)?;
        let own = role(&next, "root")?.clone();
        let next: Root = open("root", bytes, &next.keys, &own)?;
        if next.version != self.root.version + 1 {
            return Err(Refused::WrongVersion {
                role: "root",
                named: self.root.version + 1,
                got: next.version,
            });
        }
        for name in ["targets", "snapshot", "timestamp"] {
            role(&next, name)?;
        }
        if role(&next, "timestamp")? != role(&self.root, "timestamp")? {
            self.timestamp = 0;
        }
        if role(&next, "snapshot")? != role(&self.root, "snapshot")? {
            self.snapshot = 0;
        }
        self.root = next;
        Ok(())
    }

    /// Checks the trusted root's expiry, once the device has rotated as far
    /// as the server has roots.
    pub fn root_fresh(&self, now: i64) -> Result<(), Refused> {
        fresh("root", &self.root.expires, now)
    }

    pub fn timestamp(&self, now: i64, bytes: &[u8]) -> Result<Timestamp, Refused> {
        self.root_fresh(now)?;
        let t: Timestamp = open(
            "timestamp",
            bytes,
            &self.root.keys,
            role(&self.root, "timestamp")?,
        )?;
        if t.version < self.timestamp {
            return Err(Refused::Rollback {
                role: "timestamp",
                trusted: self.timestamp,
                got: t.version,
            });
        }
        fresh("timestamp", &t.expires, now)?;
        let snapshot = t
            .meta
            .get("snapshot.json")
            .ok_or_else(|| Refused::Malformed {
                role: "timestamp",
                why: "no snapshot.json".into(),
            })?;
        if snapshot.length.is_none() || snapshot.hashes.is_none() {
            return Err(Refused::Malformed {
                role: "timestamp",
                why: "snapshot.json without its length and hash".into(),
            });
        }
        if snapshot.version < self.snapshot {
            return Err(Refused::Rollback {
                role: "snapshot",
                trusted: self.snapshot,
                got: snapshot.version,
            });
        }
        Ok(t)
    }

    pub fn snapshot(
        &self,
        now: i64,
        timestamp: &Timestamp,
        bytes: &[u8],
    ) -> Result<Snapshot, Refused> {
        let named = &timestamp.meta["snapshot.json"];
        let hashes = named.hashes.as_ref().expect("checked in timestamp");
        if Some(bytes.len() as u64) != named.length || sha256_hex(bytes) != hashes.sha256 {
            return Err(Refused::WrongFile { role: "snapshot" });
        }
        let s: Snapshot = open(
            "snapshot",
            bytes,
            &self.root.keys,
            role(&self.root, "snapshot")?,
        )?;
        if s.version != named.version {
            return Err(Refused::WrongVersion {
                role: "snapshot",
                named: named.version,
                got: s.version,
            });
        }
        fresh("snapshot", &s.expires, now)?;
        for (file, trusted, role) in [
            ("targets.json", self.targets, "targets"),
            ("rollout.json", self.rollout, "rollout"),
        ] {
            let got = s
                .meta
                .get(file)
                .ok_or_else(|| Refused::Malformed {
                    role: "snapshot",
                    why: format!("no {file}"),
                })?
                .version;
            if got < trusted {
                return Err(Refused::Rollback { role, trusted, got });
            }
        }
        Ok(s)
    }

    pub fn targets(&self, now: i64, snapshot: &Snapshot, bytes: &[u8]) -> Result<Targets, Refused> {
        let t: Targets = open(
            "targets",
            bytes,
            &self.root.keys,
            role(&self.root, "targets")?,
        )?;
        let named = snapshot.meta["targets.json"].version;
        if t.version != named {
            return Err(Refused::WrongVersion {
                role: "targets",
                named,
                got: t.version,
            });
        }
        fresh("targets", &t.expires, now)?;
        Ok(t)
    }

    pub fn rollout(
        &self,
        now: i64,
        snapshot: &Snapshot,
        targets: &Targets,
        bytes: &[u8],
    ) -> Result<Rollout, Refused> {
        let delegated = targets
            .delegations
            .roles
            .iter()
            .find(|r| r.name == "rollout")
            .ok_or_else(|| Refused::Malformed {
                role: "targets",
                why: "no rollout delegation".into(),
            })?;
        let role = Role {
            keyids: delegated.keyids.clone(),
            threshold: delegated.threshold,
        };
        let r: Rollout = open("rollout", bytes, &targets.delegations.keys, &role)?;
        let named = snapshot.meta["rollout.json"].version;
        if r.version != named {
            return Err(Refused::WrongVersion {
                role: "rollout",
                named,
                got: r.version,
            });
        }
        fresh("rollout", &r.expires, now)?;
        if let Some(list) = &r.revocations {
            let hash_ok = list.hashes.sha256.len() == 64
                && list
                    .hashes
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !revocations_name_ok(&list.name) || !hash_ok || list.length > REVOCATIONS_LIMIT {
                return Err(Refused::Malformed {
                    role: "rollout",
                    why: format!("a revocation list named {:?} can't be fetched", list.name),
                });
            }
        }
        for ring in &r.rings {
            for (part, version) in &ring.versions {
                if find(targets, part, version).is_none() {
                    return Err(Refused::Unlisted {
                        part: part.clone(),
                        version: version.clone(),
                    });
                }
            }
        }
        Ok(r)
    }

    /// Records what passed, so nothing older is believed again.
    pub fn accept(&mut self, fresh: &Fresh) {
        self.timestamp = fresh.timestamp.version;
        self.snapshot = fresh.snapshot.version;
        self.targets = fresh.targets.version;
        self.rollout = fresh.rollout.version;
    }
}

/// The bundle targets lists for `part` at `version`, and its file name.
pub fn find<'a>(
    targets: &'a Targets,
    part: &str,
    version: &str,
) -> Option<(&'a str, &'a TargetFile)> {
    targets
        .targets
        .iter()
        .find(|(_, t)| t.custom.part == part && t.custom.version == version)
        .map(|(name, t)| (name.as_str(), t))
}

/// A bundle the device may be asked to install.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub part: String,
    pub version: String,
    pub security_version: u64,
    pub length: u64,
    pub sha256: String,
}

/// What the rollout asks of `site` for `part`: the bundle its ring should
/// run, if the site is in a ring that names one.
pub fn assigned(site: &str, part: &str, fresh: &Fresh) -> Option<Target> {
    let ring = fresh
        .rollout
        .rings
        .iter()
        .find(|ring| ring.sites.iter().any(|s| s == site))?;
    let version = ring.versions.get(part)?;
    let (name, file) = find(&fresh.targets, part, version)?;
    Some(Target {
        name: name.into(),
        part: part.into(),
        version: version.clone(),
        security_version: file.custom.security_version,
        length: file.length,
        sha256: file.hashes.sha256.clone(),
    })
}

/// Whether `candidate` is newer than `active`, by version.
pub fn newer(candidate: &str, active: &str) -> bool {
    version::compare(candidate, active).is_gt()
}

/// Signs `signed` with each key, as a file. For the build machine and the
/// update server.
pub fn sign<T: Serialize>(signed: &T, keys: &[&SigningKey]) -> Vec<u8> {
    let value = serde_json::to_value(signed).expect("metadata is plain JSON");
    let message = canonical::encode(&value).expect("metadata holds whole numbers only");
    let signatures = keys
        .iter()
        .map(|k| Signature {
            keyid: k.public().id(),
            sig: crate::keys::hex(&k.sign(&message)),
        })
        .collect();
    let mut out = serde_json::to_vec_pretty(&Envelope {
        signed: value,
        signatures,
    })
    .expect("metadata is plain JSON");
    out.push(b'\n');
    out
}
