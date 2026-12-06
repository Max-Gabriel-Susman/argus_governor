//! The checks a device makes on metadata, against files signed here with
//! keys made for the test.

use std::collections::BTreeMap;

use governor_updater::keys::SigningKey;
use governor_updater::metadata::{Fresh, Refused, Ring, Trust, assigned, sign};
use governor_updater::repo::{self, RoleKeys};
use proptest::prelude::*;

/// 2026-12-06T00:00:00Z.
const NOW: i64 = 1_796_515_200;
const LATER: &str = "2027-01-01T00:00:00Z";
const EARLIER: &str = "2026-12-05T00:00:00Z";

fn key() -> SigningKey {
    SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap()
}

struct Repo {
    root: SigningKey,
    targets: SigningKey,
    snapshot: SigningKey,
    timestamp: SigningKey,
    rollout: SigningKey,
}

/// One version of every file, with the versions and expiry chosen per test.
struct Files {
    root: Vec<u8>,
    timestamp: Vec<u8>,
    snapshot: Vec<u8>,
    targets: Vec<u8>,
    rollout: Vec<u8>,
}

struct Spec {
    versions: [u64; 4],
    expires: [&'static str; 4],
    rings: Vec<Ring>,
}

fn ring(name: &str, sites: &[&str], gateway: &str) -> Ring {
    Ring {
        name: name.into(),
        sites: sites.iter().map(|s| s.to_string()).collect(),
        versions: BTreeMap::from([("gateway".to_string(), gateway.to_string())]),
    }
}

fn spec() -> Spec {
    Spec {
        // timestamp, snapshot, targets, rollout
        versions: [1, 1, 1, 1],
        expires: [LATER; 4],
        rings: vec![
            ring("canary", &["bench-1"], "0.2.0"),
            ring("rest", &["bench-2"], "0.1.0"),
        ],
    }
}

impl Repo {
    fn new() -> Repo {
        Repo {
            root: key(),
            targets: key(),
            snapshot: key(),
            timestamp: key(),
            rollout: key(),
        }
    }

    fn root_meta(&self, version: u64, expires: &str) -> governor_updater::metadata::Root {
        repo::root(
            version,
            expires,
            &RoleKeys {
                root: &[self.root.public()],
                root_threshold: 1,
                targets: &[self.targets.public()],
                snapshot: &[self.snapshot.public()],
                timestamp: &[self.timestamp.public()],
            },
        )
    }

    fn files(&self, spec: &Spec) -> Files {
        let [ts, sn, tg, ro] = spec.versions;
        let [ts_e, sn_e, tg_e, ro_e] = spec.expires;
        let root = sign(&self.root_meta(1, LATER), &[&self.root]);
        let files = BTreeMap::from([
            (
                "gateway-0.1.0.tar.gz".to_string(),
                repo::target_file(b"old", "gateway", "0.1.0", 1),
            ),
            (
                "gateway-0.2.0.tar.gz".to_string(),
                repo::target_file(b"new", "gateway", "0.2.0", 2),
            ),
        ]);
        let targets = sign(
            &repo::targets(tg, tg_e, files, &[self.rollout.public()]),
            &[&self.targets],
        );
        let rollout = sign(
            &repo::rollout(ro, ro_e, spec.rings.clone(), None),
            &[&self.rollout],
        );
        let snapshot = sign(&repo::snapshot(sn, sn_e, tg, ro), &[&self.snapshot]);
        let timestamp = sign(
            &repo::timestamp(ts, ts_e, sn, &snapshot),
            &[&self.timestamp],
        );
        Files {
            root,
            timestamp,
            snapshot,
            targets,
            rollout,
        }
    }
}

/// The device's whole check, in TUF's order.
fn check(trust: &Trust, files: &Files, now: i64) -> Result<Fresh, Refused> {
    let timestamp = trust.timestamp(now, &files.timestamp)?;
    let snapshot = trust.snapshot(now, &timestamp, &files.snapshot)?;
    let targets = trust.targets(now, &snapshot, &files.targets)?;
    let rollout = trust.rollout(now, &snapshot, &targets, &files.rollout)?;
    Ok(Fresh {
        timestamp,
        snapshot,
        targets,
        rollout,
    })
}

fn trusting(repo: &Repo) -> Trust {
    Trust::from_shipped(&repo.files(&spec()).root).unwrap()
}

#[test]
fn a_good_repository_is_believed_and_assigns_each_ring_its_version() {
    let repo = Repo::new();
    let mut trust = trusting(&repo);
    let fresh = check(&trust, &repo.files(&spec()), NOW).unwrap();
    assert_eq!(
        assigned("bench-1", "gateway", &fresh).unwrap().version,
        "0.2.0"
    );
    let rest = assigned("bench-2", "gateway", &fresh).unwrap();
    assert_eq!((rest.version.as_str(), rest.security_version), ("0.1.0", 1));
    assert_eq!(rest.sha256, governor_updater::keys::sha256_hex(b"old"));
    assert!(assigned("elsewhere", "gateway", &fresh).is_none());
    assert!(assigned("bench-1", "host-os", &fresh).is_none());
    trust.accept(&fresh);
    assert_eq!(
        (
            trust.timestamp,
            trust.snapshot,
            trust.targets,
            trust.rollout
        ),
        (1, 1, 1, 1)
    );
}

#[test]
fn a_file_signed_by_the_wrong_key_is_refused() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    let snapshot = repo::snapshot(1, LATER, 1, 1);
    let impostor = key();
    files.snapshot = sign(&snapshot, &[&impostor]);
    files.timestamp = sign(
        &repo::timestamp(1, LATER, 1, &files.snapshot),
        &[&repo.timestamp],
    );
    assert!(matches!(
        check(&trust, &files, NOW),
        Err(Refused::Signatures {
            role: "snapshot",
            valid: 0,
            threshold: 1
        })
    ));
    // The timestamp key can't sign for snapshot either: each role its own key.
    files.snapshot = sign(&snapshot, &[&repo.timestamp]);
    files.timestamp = sign(
        &repo::timestamp(1, LATER, 1, &files.snapshot),
        &[&repo.timestamp],
    );
    assert!(matches!(
        check(&trust, &files, NOW),
        Err(Refused::Signatures {
            role: "snapshot",
            ..
        })
    ));
}

#[test]
fn a_changed_file_fails_its_signature() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    let text = String::from_utf8(files.rollout.clone()).unwrap();
    files.rollout = text.replace("\"bench-2\"", "\"bench-3\"").into_bytes();
    assert!(matches!(
        check(&trust, &files, NOW),
        Err(Refused::Signatures {
            role: "rollout",
            ..
        })
    ));
}

#[test]
fn the_rollout_must_be_signed_by_its_delegated_key_and_name_listed_bundles() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    files.rollout = sign(
        &repo::rollout(1, LATER, spec().rings, None),
        &[&repo.targets],
    );
    assert!(matches!(
        check(&trust, &files, NOW),
        Err(Refused::Signatures {
            role: "rollout",
            ..
        })
    ));
    let mut unlisted = spec();
    unlisted.rings = vec![ring("canary", &["bench-1"], "9.9.9")];
    let files = repo.files(&unlisted);
    assert_eq!(
        check(&trust, &files, NOW).unwrap_err(),
        Refused::Unlisted {
            part: "gateway".into(),
            version: "9.9.9".into()
        }
    );
}

#[test]
fn a_revocation_list_rides_in_the_rollout_and_a_bad_entry_is_refused() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let list = b"SSHKRL\n\0 the list";
    let with = |revocations| {
        let mut files = repo.files(&spec());
        files.rollout = sign(
            &repo::rollout(1, LATER, spec().rings, Some(revocations)),
            &[&repo.rollout],
        );
        check(&trust, &files, NOW)
    };
    let good = repo::revocations("revoked-0123456789abcdef.krl", list);
    let fresh = with(good.clone()).unwrap();
    let named = fresh.rollout.revocations.unwrap();
    assert_eq!(named, good);
    assert_eq!(named.length, list.len() as u64);
    assert_eq!(
        named.hashes.sha256,
        governor_updater::keys::sha256_hex(list)
    );

    let mut bad = Vec::new();
    for name in ["", ".hidden", "../targets.json", "a/b", &"x".repeat(129)] {
        let mut r = good.clone();
        r.name = name.into();
        bad.push(r);
    }
    let mut big = good.clone();
    big.length = governor_updater::metadata::REVOCATIONS_LIMIT + 1;
    bad.push(big);
    let mut hash = good.clone();
    hash.hashes.sha256 = "ABCD".into();
    bad.push(hash);
    for r in bad {
        assert!(
            matches!(
                with(r.clone()),
                Err(Refused::Malformed {
                    role: "rollout",
                    ..
                })
            ),
            "{r:?}"
        );
    }
}

#[test]
fn each_expired_file_is_refused() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    for (i, role) in ["timestamp", "snapshot", "targets", "rollout"]
        .into_iter()
        .enumerate()
    {
        let mut spec = spec();
        spec.expires[i] = EARLIER;
        let refused = check(&trust, &repo.files(&spec), NOW).unwrap_err();
        assert_eq!(
            refused,
            Refused::Expired {
                role,
                expires: EARLIER.into()
            }
        );
    }
    // Expiry is a strict bound: at the second named, the file has expired.
    let at = governor_updater::time::parse(LATER).unwrap();
    assert!(matches!(
        check(&trust, &repo.files(&spec()), at),
        Err(Refused::Expired { role: "root", .. })
    ));
    assert!(check(&trust, &repo.files(&spec()), at - 1).is_ok());
}

#[test]
fn an_expired_root_stops_every_check() {
    let repo = Repo::new();
    let root = sign(&repo.root_meta(1, EARLIER), &[&repo.root]);
    // A shipped root is trusted though expired, so a device built long ago
    // can still start and rotate forward.
    let trust = Trust::from_shipped(&root).unwrap();
    assert!(matches!(
        check(&trust, &repo.files(&spec()), NOW),
        Err(Refused::Expired { role: "root", .. })
    ));
}

#[test]
fn nothing_older_than_what_was_accepted_is_believed() {
    let repo = Repo::new();
    let mut trust = trusting(&repo);
    let mut newer = spec();
    newer.versions = [5, 5, 5, 5];
    trust.accept(&check(&trust, &repo.files(&newer), NOW).unwrap());
    // Each role in turn goes back a version, with the rest as they were.
    let cases: [([u64; 4], &str); 4] = [
        ([4, 5, 5, 5], "timestamp"),
        ([5, 4, 5, 5], "snapshot"),
        ([5, 5, 4, 5], "targets"),
        ([5, 5, 5, 4], "rollout"),
    ];
    for (versions, role) in cases {
        let mut old = spec();
        old.versions = versions;
        match check(&trust, &repo.files(&old), NOW).unwrap_err() {
            Refused::Rollback {
                role: r,
                trusted: 5,
                got: 4,
            } => assert_eq!(r, role),
            other => panic!("{role}: {other}"),
        }
    }
    // The same versions again are fine: a check that finds nothing new.
    assert!(check(&trust, &repo.files(&newer), NOW).is_ok());
}

#[test]
fn a_snapshot_that_isnt_the_one_timestamp_names_is_refused() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    files.snapshot = sign(
        &repo::snapshot(1, LATER, 1, 1),
        &[&repo.snapshot, &repo.snapshot],
    );
    assert_eq!(
        check(&trust, &files, NOW).unwrap_err(),
        Refused::WrongFile { role: "snapshot" }
    );
}

#[test]
fn a_snapshot_of_the_right_length_but_another_hash_is_refused() {
    // The same version and length as the one timestamp names, validly
    // signed by the snapshot key, but expiring a year later: only the hash
    // tells them apart.
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    let other = sign(
        &repo::snapshot(1, "2028-01-01T00:00:00Z", 1, 1),
        &[&repo.snapshot],
    );
    assert_eq!(other.len(), files.snapshot.len());
    files.snapshot = other;
    assert_eq!(
        check(&trust, &files, NOW).unwrap_err(),
        Refused::WrongFile { role: "snapshot" }
    );
}

#[test]
fn a_targets_file_must_be_the_version_snapshot_names() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    let mut other = spec();
    other.versions = [1, 1, 2, 1];
    files.targets = repo.files(&other).targets;
    assert_eq!(
        check(&trust, &files, NOW).unwrap_err(),
        Refused::WrongVersion {
            role: "targets",
            named: 1,
            got: 2
        }
    );
}

#[test]
fn one_key_counts_once_however_often_it_signs() {
    let repo = Repo::new();
    let mut root = repo.root_meta(1, LATER);
    root.roles.get_mut("root").unwrap().threshold = 2;
    let twice = sign(&root, &[&repo.root, &repo.root]);
    assert!(matches!(
        Trust::from_shipped(&twice),
        Err(Refused::Signatures {
            valid: 1,
            threshold: 2,
            ..
        })
    ));
}

#[test]
fn a_key_filed_under_another_keys_id_counts_for_nothing() {
    let repo = Repo::new();
    let mut root = repo.root_meta(1, LATER);
    // The root role names the real root key's ID, but the key stored under
    // that ID is the impostor's, which signed the file.
    let impostor = key();
    let id = repo.root.public().id();
    root.keys.insert(id, impostor.public());
    let forged = sign(&root, &[&impostor]);
    let text = String::from_utf8(forged).unwrap();
    let forged = text.replace(&impostor.public().id(), &repo.root.public().id());
    assert!(matches!(
        Trust::from_shipped(forged.as_bytes()),
        Err(Refused::Signatures { valid: 0, .. })
    ));
}

#[test]
fn a_file_of_one_role_cant_pass_as_another() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    // A timestamp file re-signed by the snapshot key, offered as the snapshot.
    let timestamp: serde_json::Value = serde_json::from_slice(&files.timestamp).unwrap();
    files.snapshot = sign(&timestamp["signed"], &[&repo.snapshot]);
    files.timestamp = sign(
        &repo::timestamp(1, LATER, 1, &files.snapshot),
        &[&repo.timestamp],
    );
    assert!(matches!(
        check(&trust, &files, NOW),
        Err(Refused::Malformed {
            role: "snapshot",
            ..
        })
    ));
}

#[test]
fn floats_are_refused_before_any_signature_is_checked() {
    let repo = Repo::new();
    let trust = trusting(&repo);
    let mut files = repo.files(&spec());
    let text = String::from_utf8(files.timestamp).unwrap();
    files.timestamp = text
        .replacen("\"version\": 1", "\"version\": 1.0", 1)
        .into_bytes();
    assert!(matches!(
        check(&trust, &files, NOW),
        Err(Refused::Malformed {
            role: "timestamp",
            ..
        })
    ));
}

#[test]
fn a_shipped_root_that_was_changed_is_refused() {
    let repo = Repo::new();
    let text = String::from_utf8(repo.files(&spec()).root).unwrap();
    let changed = text.replace(LATER, "2099-01-01T00:00:00Z");
    assert!(Trust::from_shipped(changed.as_bytes()).is_err());
}

#[test]
fn roots_rotate_one_version_at_a_time_signed_by_old_and_new() {
    let repo = Repo::new();
    let mut trust = trusting(&repo);
    trust.accept(&check(&trust, &repo.files(&spec()), NOW).unwrap());
    let next_root = key();
    let next_timestamp = key();
    let next = repo::root(
        2,
        LATER,
        &RoleKeys {
            root: &[next_root.public()],
            root_threshold: 1,
            targets: &[repo.targets.public()],
            snapshot: &[repo.snapshot.public()],
            timestamp: &[next_timestamp.public()],
        },
    );
    // Signed by the new root key alone, or the old alone: refused.
    assert!(matches!(
        trust.clone().rotate(&sign(&next, &[&next_root])),
        Err(Refused::Signatures { .. })
    ));
    assert!(matches!(
        trust.clone().rotate(&sign(&next, &[&repo.root])),
        Err(Refused::Signatures { .. })
    ));
    // Skipping a version: refused.
    let mut skip = next.clone();
    skip.version = 3;
    assert!(matches!(
        trust
            .clone()
            .rotate(&sign(&skip, &[&repo.root, &next_root])),
        Err(Refused::WrongVersion {
            named: 2,
            got: 3,
            ..
        })
    ));
    trust
        .rotate(&sign(&next, &[&repo.root, &next_root]))
        .unwrap();
    assert_eq!(trust.root.version, 2);
    // The timestamp key changed, so its trusted version starts over; the
    // snapshot key didn't, so its version holds.
    assert_eq!((trust.timestamp, trust.snapshot), (0, 1));
    // The old timestamp key is no longer believed.
    assert!(matches!(
        check(&trust, &repo.files(&spec()), NOW),
        Err(Refused::Signatures {
            role: "timestamp",
            ..
        })
    ));
}

proptest! {
    /// Change one byte of a signed file anywhere: either the file still says
    /// exactly what was signed (the byte was whitespace, say), or it's
    /// refused.
    #[test]
    fn a_changed_byte_is_never_believed_as_something_else(index in any::<prop::sample::Index>(), byte in any::<u8>()) {
        let repo = Repo::new();
        let trust = trusting(&repo);
        let files = repo.files(&spec());
        let original: serde_json::Value = serde_json::from_slice(&files.timestamp).unwrap();
        let mut changed = files.timestamp.clone();
        let at = index.index(changed.len());
        changed[at] = byte;
        if let Ok(timestamp) = trust.timestamp(NOW, &changed) {
            let parsed: serde_json::Value = serde_json::from_slice(&changed).unwrap();
            prop_assert_eq!(&parsed["signed"], &original["signed"]);
            prop_assert_eq!(timestamp.version, 1);
        }
    }
}
