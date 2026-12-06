//! The staged rollout's rules, with no I/O: which ring runs which version,
//! and when a release may move on to the next ring.
//!
//! The rings and their sites come from a manifest kept in the repository
//! (fleet/rollout.json for the bench), canary first. What each ring runs
//! lives in the signed rollout metadata. `stage` gives a release to the first
//! ring; `promote` gives it to the next ring that doesn't run it yet, and only
//! once every site of the ring before has reported it confirmed.

use std::collections::{BTreeMap, BTreeSet};

use governor_updater::metadata::{Revocations, Ring, Rollout};
use governor_updater::repo;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub rings: Vec<RingSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RingSpec {
    pub name: String,
    pub sites: Vec<String>,
}

impl Manifest {
    /// At least one ring, no ring empty, no name or site twice.
    pub fn check(&self) -> Result<(), String> {
        if self.rings.is_empty() {
            return Err("no rings".into());
        }
        let mut names = BTreeSet::new();
        let mut sites = BTreeSet::new();
        for ring in &self.rings {
            if !names.insert(ring.name.as_str()) {
                return Err(format!("ring {} is listed twice", ring.name));
            }
            if ring.sites.is_empty() {
                return Err(format!("ring {} has no sites", ring.name));
            }
            for site in &ring.sites {
                if !sites.insert(site.as_str()) {
                    return Err(format!("site {site} is in two rings"));
                }
            }
        }
        Ok(())
    }
}

/// The manifest's rings, each keeping the versions `current` gives the ring
/// of the same name.
pub fn apply(manifest: &Manifest, current: &[Ring]) -> Vec<Ring> {
    manifest
        .rings
        .iter()
        .map(|spec| Ring {
            name: spec.name.clone(),
            sites: spec.sites.clone(),
            versions: current
                .iter()
                .find(|r| r.name == spec.name)
                .map(|r| r.versions.clone())
                .unwrap_or_default(),
        })
        .collect()
}

/// Why a release didn't move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// `stage` hasn't given it to the first ring.
    NotStaged,
    /// Every ring runs it already.
    Everywhere,
    /// These sites of the ring before haven't confirmed it.
    Waiting { ring: String, sites: Vec<String> },
}

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Held::NotStaged => write!(f, "not staged: the first ring doesn't run it"),
            Held::Everywhere => write!(f, "every ring runs it already"),
            Held::Waiting { ring, sites } => {
                write!(f, "ring {ring} hasn't confirmed it: {}", sites.join(", "))
            }
        }
    }
}

/// Gives `version` of `part` to the first ring.
pub fn stage(rings: &[Ring], part: &str, version: &str) -> Vec<Ring> {
    let mut rings = rings.to_vec();
    if let Some(first) = rings.first_mut() {
        first.versions.insert(part.into(), version.into());
    }
    rings
}

/// Gives `version` of `part` to the next ring that doesn't run it, if every
/// site of the ring before has confirmed it. Returns the new rings and the
/// name of the ring that moved.
pub fn promote(
    rings: &[Ring],
    part: &str,
    version: &str,
    confirmed: &BTreeSet<String>,
) -> Result<(Vec<Ring>, String), Held> {
    let runs = |ring: &Ring| ring.versions.get(part).is_some_and(|v| v == version);
    let next = rings
        .iter()
        .position(|r| !runs(r))
        .ok_or(Held::Everywhere)?;
    if next == 0 {
        return Err(Held::NotStaged);
    }
    let before = &rings[next - 1];
    let waiting: Vec<String> = before
        .sites
        .iter()
        .filter(|s| !confirmed.contains(*s))
        .cloned()
        .collect();
    if !waiting.is_empty() {
        return Err(Held::Waiting {
            ring: before.name.clone(),
            sites: waiting,
        });
    }
    let mut rings = rings.to_vec();
    rings[next].versions.insert(part.into(), version.into());
    let name = rings[next].name.clone();
    Ok((rings, name))
}

/// The sites whose latest report on what they run of `part` says `version`
/// is confirmed, from the reports file's lines. A confirm, a rollback or an
/// interrupted trial says what a site runs; a refused or unfit bundle, which
/// never ran, doesn't change it.
pub fn confirmed(reports: &str, part: &str, version: &str) -> BTreeSet<String> {
    #[derive(Deserialize)]
    struct Line {
        site: String,
        part: String,
        version: String,
        outcome: String,
    }
    let mut latest: BTreeMap<String, bool> = BTreeMap::new();
    for line in reports.lines() {
        let Ok(line) = serde_json::from_str::<Line>(line) else {
            continue;
        };
        let runs = matches!(
            line.outcome.as_str(),
            "confirmed" | "rolled_back" | "interrupted"
        );
        if line.part == part && runs {
            latest.insert(
                line.site,
                line.version == version && line.outcome == "confirmed",
            );
        }
    }
    latest
        .into_iter()
        .filter_map(|(site, ok)| ok.then_some(site))
        .collect()
}

/// The rollout after `current`, with new rings. The revocation list is
/// carried forward: every rollout that changes the rings, and every renewal,
/// keeps naming it, so a site never takes a stage or a renewal as a list
/// withdrawn.
pub fn next(current: &Rollout, expires: &str, rings: Vec<Ring>) -> Rollout {
    repo::rollout(
        current.version + 1,
        expires,
        rings,
        current.revocations.clone(),
    )
}

/// The rollout after `current`, with the same rings and a new revocation
/// list.
pub fn revoking(current: &Rollout, expires: &str, revocations: Revocations) -> Rollout {
    repo::rollout(
        current.version + 1,
        expires,
        current.rings.clone(),
        Some(revocations),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            rings: vec![
                RingSpec {
                    name: "canary".into(),
                    sites: vec!["bench-1".into()],
                },
                RingSpec {
                    name: "fleet".into(),
                    sites: vec!["bench-2".into(), "bench-3".into()],
                },
                RingSpec {
                    name: "last".into(),
                    sites: vec!["bench-4".into()],
                },
            ],
        }
    }

    fn sites(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_release_moves_one_ring_at_a_time_behind_its_confirmations() {
        let rings = apply(&manifest(), &[]);
        assert_eq!(
            promote(&rings, "gateway", "0.2.0", &sites(&[])),
            Err(Held::NotStaged)
        );
        let rings = stage(&rings, "gateway", "0.2.0");
        assert_eq!(
            promote(&rings, "gateway", "0.2.0", &sites(&[])),
            Err(Held::Waiting {
                ring: "canary".into(),
                sites: vec!["bench-1".into()]
            })
        );
        let (rings, moved) = promote(&rings, "gateway", "0.2.0", &sites(&["bench-1"])).unwrap();
        assert_eq!(moved, "fleet");
        // Half the fleet ring isn't enough.
        assert!(matches!(
            promote(&rings, "gateway", "0.2.0", &sites(&["bench-1", "bench-2"])),
            Err(Held::Waiting { sites, .. }) if sites == ["bench-3"]
        ));
        let all = sites(&["bench-1", "bench-2", "bench-3"]);
        let (rings, moved) = promote(&rings, "gateway", "0.2.0", &all).unwrap();
        assert_eq!(moved, "last");
        assert_eq!(
            promote(&rings, "gateway", "0.2.0", &all),
            Err(Held::Everywhere)
        );
        // Each part moves on its own.
        assert_eq!(promote(&rings, "host-os", "x", &all), Err(Held::NotStaged));
    }

    #[test]
    fn staging_a_new_release_leaves_the_other_rings_where_they_are() {
        let rings = stage(&apply(&manifest(), &[]), "gateway", "0.2.0");
        let (rings, _) = promote(&rings, "gateway", "0.2.0", &sites(&["bench-1"])).unwrap();
        let rings = stage(&rings, "gateway", "0.3.0");
        assert_eq!(rings[0].versions["gateway"], "0.3.0");
        assert_eq!(rings[1].versions["gateway"], "0.2.0");
        assert!(rings[2].versions.is_empty());
    }

    #[test]
    fn a_new_manifest_keeps_each_rings_versions_by_name() {
        let rings = stage(&apply(&manifest(), &[]), "gateway", "0.2.0");
        let mut changed = manifest();
        changed.rings[0].sites.push("bench-5".into());
        let rings = apply(&changed, &rings);
        assert_eq!(rings[0].sites, ["bench-1", "bench-5"]);
        assert_eq!(rings[0].versions["gateway"], "0.2.0");
    }

    #[test]
    fn only_a_sites_latest_report_on_the_part_counts() {
        let reports = [
            r#"{"site":"bench-1","part":"gateway","version":"0.2.0","outcome":"confirmed"}"#,
            r#"{"site":"bench-2","part":"gateway","version":"0.2.0","outcome":"confirmed"}"#,
            r#"{"site":"bench-2","part":"gateway","version":"0.3.0","outcome":"rolled_back"}"#,
            r#"{"site":"bench-3","part":"gateway","version":"0.2.0","outcome":"rolled_back"}"#,
            r#"{"site":"bench-1","part":"host-os","version":"x","outcome":"confirmed"}"#,
            r#"{"site":"bench-1","part":"gateway","version":"0.4.0","outcome":"below_floor"}"#,
            "not json",
        ]
        .join("\n");
        assert_eq!(confirmed(&reports, "gateway", "0.2.0"), sites(&["bench-1"]));
    }

    #[test]
    fn manifests_are_checked() {
        assert!(manifest().check().is_ok());
        let mut twice = manifest();
        twice.rings[2].sites.push("bench-1".into());
        assert!(twice.check().is_err());
        let mut empty = manifest();
        empty.rings[1].sites.clear();
        assert!(empty.check().is_err());
        assert!(Manifest { rings: vec![] }.check().is_err());
    }

    #[test]
    fn a_new_rollout_keeps_the_revocation_list() {
        let first = repo::rollout(1, "2027-01-01T00:00:00Z", Vec::new(), None);
        let list = repo::revocations("revoked-00.krl", b"SSHKRL\n\0");
        let revoked = revoking(&first, "2027-01-01T00:00:00Z", list.clone());
        assert_eq!(revoked.version, 2);
        assert_eq!(revoked.revocations.as_ref(), Some(&list));
        let staged = next(
            &revoked,
            "2027-01-02T00:00:00Z",
            apply(&manifest(), &revoked.rings),
        );
        assert_eq!(staged.version, 3);
        assert_eq!(staged.revocations, Some(list));
        assert_eq!(staged.rings.len(), manifest().rings.len());
    }
}
