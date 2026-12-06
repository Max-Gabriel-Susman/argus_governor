//! A bundle's own description, `bundle.json`, at the head of its archive, and
//! the rules for installing one.

use serde::{Deserialize, Serialize};

use crate::metadata::Target;

pub const MANIFEST: &str = "bundle.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub part: String,
    pub version: String,
    pub security_version: u64,
    /// For the gateway: the telemetry store layouts this release can open,
    /// and the one it writes. Empty and `None` for a part with no store.
    #[serde(default)]
    pub reads_layouts: Vec<u32>,
    #[serde(default)]
    pub writes_layout: Option<u32>,
    pub files: Vec<FileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub length: u64,
    pub sha256: String,
    /// Unix permission bits, such as 0o755 for the gateway's binary.
    pub mode: u32,
}

/// Why a bundle wasn't installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unfit {
    /// The bundle says it's something other than what targets listed.
    NotTheTarget(String),
    /// A file's path could reach outside the slot.
    Path(String),
    /// The release running now couldn't open the store the new one writes,
    /// so a rollback would strand it.
    Layout { writes: u32, active_reads: Vec<u32> },
}

impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unfit::NotTheTarget(what) => write!(f, "bundle.json doesn't match the target: {what}"),
            Unfit::Path(path) => write!(f, "a file's path leaves the slot: {path}"),
            Unfit::Layout {
                writes,
                active_reads,
            } => write!(
                f,
                "it writes store layout {writes}, which the running release (reads {active_reads:?}) can't open after a rollback"
            ),
        }
    }
}

/// Whether `manifest` is fit to install as `target` over the release whose
/// manifest is `active` (`None` on a first install).
pub fn fit(manifest: &Manifest, target: &Target, active: Option<&Manifest>) -> Result<(), Unfit> {
    if manifest.part != target.part {
        return Err(Unfit::NotTheTarget(format!("part {}", manifest.part)));
    }
    if manifest.version != target.version {
        return Err(Unfit::NotTheTarget(format!("version {}", manifest.version)));
    }
    if manifest.security_version != target.security_version {
        return Err(Unfit::NotTheTarget(format!(
            "security version {}",
            manifest.security_version
        )));
    }
    for file in &manifest.files {
        if !path_ok(&file.path) {
            return Err(Unfit::Path(file.path.clone()));
        }
    }
    if let (Some(active), Some(writes)) = (active, manifest.writes_layout)
        && !active.reads_layouts.contains(&writes)
    {
        return Err(Unfit::Layout {
            writes,
            active_reads: active.reads_layouts.clone(),
        });
    }
    Ok(())
}

/// A path inside the slot: relative, plain names separated by `/`, none of
/// them `.` or `..`, and not the manifest's own name.
pub fn path_ok(path: &str) -> bool {
    !path.is_empty()
        && path != MANIFEST
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && !part.contains('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            name: "gateway-0.2.0.tar.gz".into(),
            part: "gateway".into(),
            version: "0.2.0".into(),
            security_version: 2,
            length: 10,
            sha256: "00".into(),
        }
    }

    fn manifest(reads: &[u32], writes: u32) -> Manifest {
        Manifest {
            part: "gateway".into(),
            version: "0.2.0".into(),
            security_version: 2,
            reads_layouts: reads.to_vec(),
            writes_layout: Some(writes),
            files: vec![FileEntry {
                path: "governor_gateway".into(),
                length: 1,
                sha256: "00".into(),
                mode: 0o755,
            }],
        }
    }

    #[test]
    fn a_bundle_that_matches_its_target_fits() {
        assert_eq!(
            fit(&manifest(&[3, 4], 3), &target(), Some(&manifest(&[3], 3))),
            Ok(())
        );
        assert_eq!(fit(&manifest(&[3], 3), &target(), None), Ok(()));
    }

    #[test]
    fn a_bundle_that_says_it_is_something_else_doesnt() {
        let mut m = manifest(&[3], 3);
        m.security_version = 1;
        assert!(matches!(
            fit(&m, &target(), None),
            Err(Unfit::NotTheTarget(_))
        ));
        let mut m = manifest(&[3], 3);
        m.version = "0.2.1".into();
        assert!(matches!(
            fit(&m, &target(), None),
            Err(Unfit::NotTheTarget(_))
        ));
    }

    #[test]
    fn a_layout_the_running_release_cant_read_is_refused() {
        // Step two of a layout change, sent before step one was everywhere.
        assert_eq!(
            fit(&manifest(&[3, 4], 4), &target(), Some(&manifest(&[3], 3))),
            Err(Unfit::Layout {
                writes: 4,
                active_reads: vec![3]
            })
        );
        // Step two after step one, which reads 4 already.
        assert_eq!(
            fit(
                &manifest(&[3, 4], 4),
                &target(),
                Some(&manifest(&[3, 4], 3))
            ),
            Ok(())
        );
    }

    #[test]
    fn paths_stay_in_the_slot() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "bundle.json",
            "a\\b",
        ] {
            assert!(!path_ok(bad), "{bad}");
        }
        for good in ["governor_gateway", "share/profiles/sunspec.json"] {
            assert!(path_ok(good), "{good}");
        }
    }
}
