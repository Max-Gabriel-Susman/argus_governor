//! Puts the node's configuration where `include_bytes!` finds it.
//!
//! The hardware image has no fw_cfg, so its configuration comes with the
//! build: `cargo xtask` names the file `node-config` wrote in
//! GOVERNOR_NODE_CONFIG, and this copies it to OUT_DIR/node-config.bin,
//! which src/main.rs embeds. With none named, it embeds an empty file, and
//! the kernel then runs without the node, as before it had one. QEMU runs
//! take theirs from fw_cfg instead (src/qemu.rs).
//!
//! It also checks GOVERNOR_STALL, which src/main.rs reads with
//! `option_env!`, so a bench build that's meant to hang its node on purpose
//! fails here with a typo rather than at boot on the box. GOVERNOR_NIC, the
//! bench build's port check (src/nic.rs), gets the same treatment.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-env-changed=GOVERNOR_NODE_CONFIG");
    println!("cargo::rerun-if-env-changed=GOVERNOR_STALL");
    println!("cargo::rerun-if-env-changed=GOVERNOR_NIC");
    if let Some(nic) = env::var_os("GOVERNOR_NIC")
        && nic != "reflect"
    {
        panic!("GOVERNOR_NIC is reflect, not {}", nic.to_string_lossy());
    }
    if let Some(stall) = env::var_os("GOVERNOR_STALL") {
        let stall = stall.to_string_lossy();
        let good = stall.split_once(':').is_some_and(|(how, after)| {
            matches!(how, "tasks" | "masked") && after.parse::<u32>().is_ok()
        });
        if !good {
            panic!("GOVERNOR_STALL is tasks:<s> or masked:<s>, not {stall}");
        }
    }
    let out =
        PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("node-config.bin");
    match env::var_os("GOVERNOR_NODE_CONFIG") {
        Some(config) => {
            let config = PathBuf::from(config);
            println!("cargo::rerun-if-changed={}", config.display());
            if let Err(err) = fs::copy(&config, &out) {
                panic!(
                    "can't copy the node's configuration from {}: {err}",
                    config.display()
                );
            }
        }
        None => {
            if let Err(err) = fs::write(&out, []) {
                panic!("can't write {}: {err}", out.display());
            }
        }
    }
}
