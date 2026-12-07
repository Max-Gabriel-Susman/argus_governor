//! Puts the kernel where `include_bytes!` finds it.
//!
//! `cargo xtask` builds the kernel first and names its ELF in
//! GOVERNOR_KERNEL_ELF. This copies it to OUT_DIR/kernel.elf, which
//! src/kernel.rs embeds. A plain `cargo build` or `cargo clippy` of the
//! loader, with no kernel named, embeds an empty file instead, and the
//! loader then stops with a line saying the image has no kernel.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-env-changed=GOVERNOR_KERNEL_ELF");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("kernel.elf");
    match env::var_os("GOVERNOR_KERNEL_ELF") {
        Some(kernel) => {
            let kernel = PathBuf::from(kernel);
            println!("cargo::rerun-if-changed={}", kernel.display());
            if let Err(err) = fs::copy(&kernel, &out) {
                panic!("can't copy the kernel from {}: {err}", kernel.display());
            }
        }
        None => {
            if let Err(err) = fs::write(&out, []) {
                panic!("can't write {}: {err}", out.display());
            }
        }
    }
}
