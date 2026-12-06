//! The repository's side of the metadata: making each role's file, for the
//! build machine (`cargo xtask release`), the update server (`governor_fleet`)
//! and the tests. Every role has a threshold of one key on the bench; the
//! root's threshold is the caller's.

use std::collections::BTreeMap;

use crate::keys::{Key, sha256_hex};
use crate::metadata::{
    DelegatedRole, Delegations, Hashes, MetaFile, Revocations, Ring, Role, Rollout, Root,
    SPEC_VERSION, Snapshot, TargetCustom, TargetFile, Targets, Timestamp,
};

/// The keys each top-level role signs with.
pub struct RoleKeys<'a> {
    pub root: &'a [Key],
    pub root_threshold: u32,
    pub targets: &'a [Key],
    pub snapshot: &'a [Key],
    pub timestamp: &'a [Key],
}

fn role(keys: &[Key], threshold: u32) -> Role {
    Role {
        keyids: keys.iter().map(Key::id).collect(),
        threshold,
    }
}

pub fn root(version: u64, expires: &str, keys: &RoleKeys) -> Root {
    let mut all = BTreeMap::new();
    for key in keys
        .root
        .iter()
        .chain(keys.targets)
        .chain(keys.snapshot)
        .chain(keys.timestamp)
    {
        all.insert(key.id(), key.clone());
    }
    let roles = BTreeMap::from([
        ("root".to_string(), role(keys.root, keys.root_threshold)),
        ("targets".to_string(), role(keys.targets, 1)),
        ("snapshot".to_string(), role(keys.snapshot, 1)),
        ("timestamp".to_string(), role(keys.timestamp, 1)),
    ]);
    Root {
        kind: "root".into(),
        spec_version: SPEC_VERSION.into(),
        version,
        expires: expires.into(),
        keys: all,
        roles,
    }
}

/// A bundle's entry in targets.
pub fn target_file(bundle: &[u8], part: &str, version: &str, security_version: u64) -> TargetFile {
    TargetFile {
        length: bundle.len() as u64,
        hashes: Hashes {
            sha256: sha256_hex(bundle),
        },
        custom: TargetCustom {
            part: part.into(),
            version: version.into(),
            security_version,
        },
    }
}

pub fn targets(
    version: u64,
    expires: &str,
    files: BTreeMap<String, TargetFile>,
    rollout: &[Key],
) -> Targets {
    Targets {
        kind: "targets".into(),
        spec_version: SPEC_VERSION.into(),
        version,
        expires: expires.into(),
        targets: files,
        delegations: Delegations {
            keys: rollout.iter().map(|k| (k.id(), k.clone())).collect(),
            roles: vec![DelegatedRole {
                name: "rollout".into(),
                keyids: rollout.iter().map(Key::id).collect(),
                threshold: 1,
            }],
        },
    }
}

pub fn rollout(
    version: u64,
    expires: &str,
    rings: Vec<Ring>,
    revocations: Option<Revocations>,
) -> Rollout {
    Rollout {
        kind: "rollout".into(),
        spec_version: SPEC_VERSION.into(),
        version,
        expires: expires.into(),
        rings,
        revocations,
    }
}

/// The rollout's entry for a revocation list published as `name`.
pub fn revocations(name: &str, bytes: &[u8]) -> Revocations {
    Revocations {
        name: name.into(),
        length: bytes.len() as u64,
        hashes: Hashes {
            sha256: sha256_hex(bytes),
        },
    }
}

pub fn snapshot(version: u64, expires: &str, targets: u64, rollout: u64) -> Snapshot {
    let meta = |version| MetaFile {
        version,
        length: None,
        hashes: None,
    };
    Snapshot {
        kind: "snapshot".into(),
        spec_version: SPEC_VERSION.into(),
        version,
        expires: expires.into(),
        meta: BTreeMap::from([
            ("targets.json".to_string(), meta(targets)),
            ("rollout.json".to_string(), meta(rollout)),
        ]),
    }
}

/// A timestamp naming `snapshot`, the signed file's bytes, at version
/// `snapshot_version`.
pub fn timestamp(version: u64, expires: &str, snapshot_version: u64, snapshot: &[u8]) -> Timestamp {
    Timestamp {
        kind: "timestamp".into(),
        spec_version: SPEC_VERSION.into(),
        version,
        expires: expires.into(),
        meta: BTreeMap::from([(
            "snapshot.json".to_string(),
            MetaFile {
                version: snapshot_version,
                length: Some(snapshot.len() as u64),
                hashes: Some(Hashes {
                    sha256: sha256_hex(snapshot),
                }),
            },
        )]),
    }
}
