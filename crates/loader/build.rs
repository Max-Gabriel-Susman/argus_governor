//! Puts the kernel, its signature and the key to check it with where
//! `include_bytes!` finds them.
//!
//! `cargo xtask` builds and signs the kernel first, and names its ELF in
//! GOVERNOR_KERNEL_ELF, its detached signature in GOVERNOR_KERNEL_SIG and the
//! node release key's public half (64 hex digits) in GOVERNOR_NODE_PUBLIC.
//! This copies them to OUT_DIR as kernel.elf, kernel.sig and node-release.key
//! (the key's 32 bytes), which src/kernel.rs embeds. A plain `cargo build` or
//! `cargo clippy` of the loader, with nothing named, embeds empty files and a
//! key of zeros instead, and the loader then stops with a line saying the
//! image has no kernel.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    for name in [
        "GOVERNOR_KERNEL_ELF",
        "GOVERNOR_KERNEL_SIG",
        "GOVERNOR_NODE_PUBLIC",
    ] {
        println!("cargo::rerun-if-env-changed={name}");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    copy_or_empty("GOVERNOR_KERNEL_ELF", &out.join("kernel.elf"));
    copy_or_empty("GOVERNOR_KERNEL_SIG", &out.join("kernel.sig"));
    let key = match env::var_os("GOVERNOR_NODE_PUBLIC") {
        Some(path) => {
            let path = PathBuf::from(path);
            println!("cargo::rerun-if-changed={}", path.display());
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("can't read {}: {err}", path.display()));
            parse_key(text.trim_end())
                .unwrap_or_else(|| panic!("{} doesn't hold 64 hex digits", path.display()))
        }
        None => [0; 32],
    };
    let target = out.join("node-release.key");
    if let Err(err) = fs::write(&target, key) {
        panic!("can't write {}: {err}", target.display());
    }
}

fn copy_or_empty(variable: &str, to: &Path) {
    match env::var_os(variable) {
        Some(from) => {
            let from = PathBuf::from(from);
            println!("cargo::rerun-if-changed={}", from.display());
            if let Err(err) = fs::copy(&from, to) {
                panic!("can't copy {}: {err}", from.display());
            }
        }
        None => {
            if let Err(err) = fs::write(to, []) {
                panic!("can't write {}: {err}", to.display());
            }
        }
    }
}

fn parse_key(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut key = [0; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(key)
}
