//! The bundle archive: a gzip-compressed tar with `bundle.json` first, then
//! each file it lists. Unpacking takes only regular files that the manifest
//! names, each once, at a path inside the slot, and checks each one's length
//! and SHA-256 as it writes it.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use ring::digest::{Context, SHA256};

use crate::bundle::{FileEntry, MANIFEST, Manifest, path_ok};
use crate::keys::{hex, sha256_hex};

/// The most `bundle.json` may hold.
const MANIFEST_LIMIT: u64 = 64 * 1024;

/// Packs `files` (each its path in the bundle and the file to read) into
/// `out`, with a manifest made from `head` and the files' lengths and hashes.
/// Every file goes in with mode 0644, or 0755 if `executable` names it.
pub fn pack(
    out: &Path,
    head: Manifest,
    files: &[(&str, &Path)],
    executable: &[&str],
) -> io::Result<Manifest> {
    let mut manifest = head;
    manifest.files.clear();
    let mut contents = Vec::new();
    for (name, source) in files {
        if !path_ok(name) {
            return Err(io::Error::other(format!(
                "{name}: not a path inside a slot"
            )));
        }
        let bytes = fs::read(source)?;
        manifest.files.push(FileEntry {
            path: name.to_string(),
            length: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            mode: if executable.contains(name) {
                0o755
            } else {
                0o644
            },
        });
        contents.push(bytes);
    }
    let json = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    let gz = GzEncoder::new(File::create(out)?, Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.mode(tar::HeaderMode::Deterministic);
    append(&mut tar, MANIFEST, &json, 0o644)?;
    for (entry, bytes) in manifest.files.iter().zip(&contents) {
        append(&mut tar, &entry.path, bytes, entry.mode)?;
    }
    tar.into_inner()?.finish()?.sync_all()?;
    Ok(manifest)
}

fn append<W: Write>(
    tar: &mut tar::Builder<W>,
    path: &str,
    bytes: &[u8],
    mode: u32,
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(mode);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mtime(0);
    tar.append_data(&mut header, path, bytes)
}

/// Reads only the manifest of the bundle at `path`.
pub fn manifest(path: &Path) -> io::Result<Manifest> {
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(path)?));
    let mut entries = archive.entries()?;
    let first = entries
        .next()
        .ok_or_else(|| io::Error::other("an empty archive"))??;
    read_manifest(first)
}

fn read_manifest<R: Read>(entry: tar::Entry<'_, R>) -> io::Result<Manifest> {
    if entry.path()?.to_str() != Some(MANIFEST)
        || entry.header().entry_type() != tar::EntryType::Regular
    {
        return Err(io::Error::other(
            "the archive doesn't start with bundle.json",
        ));
    }
    let mut json = Vec::new();
    entry.take(MANIFEST_LIMIT + 1).read_to_end(&mut json)?;
    if json.len() as u64 > MANIFEST_LIMIT {
        return Err(io::Error::other("bundle.json is too long"));
    }
    serde_json::from_slice(&json).map_err(|e| io::Error::other(format!("bundle.json: {e}")))
}

/// Unpacks the bundle at `path` into `dir`, which must be empty, and returns
/// its manifest, which is written into `dir` too. `check` sees the manifest
/// before any file is written, and can refuse it.
pub fn unpack(
    path: &Path,
    dir: &Path,
    check: impl FnOnce(&Manifest) -> Result<(), String>,
) -> Result<Manifest, String> {
    let fail = |e: io::Error| e.to_string();
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(path).map_err(fail)?));
    let mut entries = archive.entries().map_err(fail)?;
    let first = entries.next().ok_or("an empty archive")?.map_err(fail)?;
    let manifest = read_manifest(first).map_err(fail)?;
    check(&manifest)?;
    for file in &manifest.files {
        if !path_ok(&file.path) {
            return Err(format!("{}: not a path inside a slot", file.path));
        }
    }
    let mut done: Vec<&str> = Vec::new();
    for entry in entries {
        let mut entry = entry.map_err(fail)?;
        let name = entry
            .path()
            .map_err(fail)?
            .to_str()
            .ok_or("a path that isn't UTF-8")?
            .to_string();
        if entry.header().entry_type() != tar::EntryType::Regular {
            return Err(format!("{name}: not a regular file"));
        }
        let listed = manifest
            .files
            .iter()
            .find(|f| f.path == name)
            .ok_or_else(|| format!("{name}: not in bundle.json"))?;
        if done.contains(&listed.path.as_str()) {
            return Err(format!("{name}: in the archive twice"));
        }
        let target = dir.join(&name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(fail)?;
        }
        let mut out = File::options()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        let mut hash = Context::new(&SHA256);
        let mut length = 0u64;
        let mut chunk = vec![0; 64 * 1024];
        let mut limited = (&mut entry).take(listed.length + 1);
        loop {
            let n = limited.read(&mut chunk).map_err(fail)?;
            if n == 0 {
                break;
            }
            length += n as u64;
            if length > listed.length {
                return Err(format!("{name}: longer than bundle.json says"));
            }
            hash.update(&chunk[..n]);
            out.write_all(&chunk[..n]).map_err(fail)?;
        }
        if length != listed.length || hex(hash.finish().as_ref()) != listed.sha256 {
            return Err(format!("{name}: not the length and hash bundle.json lists"));
        }
        out.set_permissions(fs::Permissions::from_mode(listed.mode & 0o755))
            .map_err(fail)?;
        out.sync_all().map_err(fail)?;
        done.push(&listed.path);
    }
    if let Some(missing) = manifest
        .files
        .iter()
        .find(|f| !done.contains(&f.path.as_str()))
    {
        return Err(format!(
            "{}: listed in bundle.json but not in the archive",
            missing.path
        ));
    }
    let json = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let mut out = File::create(dir.join(MANIFEST)).map_err(fail)?;
    out.write_all(&json).map_err(fail)?;
    out.sync_all().map_err(fail)?;
    sync_dir(dir).map_err(fail)?;
    Ok(manifest)
}

/// Syncs a directory, so a file just made or renamed in it survives a power
/// cut.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("governor-pack-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn head() -> Manifest {
        Manifest {
            part: "gateway".into(),
            version: "0.2.0".into(),
            security_version: 1,
            reads_layouts: vec![3],
            writes_layout: Some(3),
            files: vec![],
        }
    }

    #[test]
    fn a_packed_bundle_unpacks_to_the_same_files() {
        let dir = scratch("roundtrip");
        fs::write(dir.join("bin"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::write(dir.join("data"), b"x").unwrap();
        let bundle = dir.join("b.tar.gz");
        let packed = pack(
            &bundle,
            head(),
            &[
                ("governor_gateway", &dir.join("bin")),
                ("share/data", &dir.join("data")),
            ],
            &["governor_gateway"],
        )
        .unwrap();
        assert_eq!(manifest(&bundle).unwrap(), packed);
        let slot = dir.join("slot");
        fs::create_dir(&slot).unwrap();
        let got = unpack(&bundle, &slot, |_| Ok(())).unwrap();
        assert_eq!(got, packed);
        assert_eq!(
            fs::read(slot.join("governor_gateway")).unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            fs::metadata(slot.join("governor_gateway"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(fs::read(slot.join("share/data")).unwrap(), b"x");
        assert!(slot.join(MANIFEST).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_doesnt_match_its_manifest_is_refused() {
        let dir = scratch("mismatch");
        fs::write(dir.join("bin"), b"real").unwrap();
        // A manifest that lists other contents than the archive carries.
        let mut lying = head();
        lying.files.push(FileEntry {
            path: "governor_gateway".into(),
            length: 4,
            sha256: sha256_hex(b"fake"),
            mode: 0o755,
        });
        let bundle = dir.join("b.tar.gz");
        let gz = GzEncoder::new(File::create(&bundle).unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);
        append(
            &mut tar,
            MANIFEST,
            &serde_json::to_vec(&lying).unwrap(),
            0o644,
        )
        .unwrap();
        append(&mut tar, "governor_gateway", b"real", 0o755).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let slot = dir.join("slot");
        fs::create_dir(&slot).unwrap();
        let err = unpack(&bundle, &slot, |_| Ok(())).unwrap_err();
        assert!(err.contains("not the length and hash"), "{err}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_entry_bundle_json_doesnt_list_is_refused() {
        let dir = scratch("unlisted");
        let bundle = dir.join("b.tar.gz");
        let gz = GzEncoder::new(File::create(&bundle).unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);
        append(
            &mut tar,
            MANIFEST,
            &serde_json::to_vec(&head()).unwrap(),
            0o644,
        )
        .unwrap();
        append(&mut tar, "extra", b"x", 0o644).unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        let slot = dir.join("slot");
        fs::create_dir(&slot).unwrap();
        let err = unpack(&bundle, &slot, |_| Ok(())).unwrap_err();
        assert!(err.contains("not in bundle.json"), "{err}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_check_can_refuse_before_anything_is_written() {
        let dir = scratch("check");
        fs::write(dir.join("bin"), b"x").unwrap();
        let bundle = dir.join("b.tar.gz");
        pack(
            &bundle,
            head(),
            &[("governor_gateway", &dir.join("bin"))],
            &[],
        )
        .unwrap();
        let slot = dir.join("slot");
        fs::create_dir(&slot).unwrap();
        assert_eq!(
            unpack(&bundle, &slot, |_| Err("no".into())),
            Err("no".into())
        );
        assert_eq!(fs::read_dir(&slot).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
