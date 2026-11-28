//! The build tool: `cargo xtask [command]`.
//!
//! Cargo on stable can't build different crates of one workspace for
//! different targets in a single invocation, and this workspace needs two:
//! the loader is a UEFI application, the kernel a bare-metal ELF. So this
//! program runs cargo once per crate, with the right `--target`, and lays the
//! results out as an ESP directory:
//!
//! ```text
//! target/boot/<profile>/esp/EFI/BOOT/BOOTX64.EFI      the loader
//! target/boot/<profile>/esp/EFI/governor/kernel.elf   the kernel
//! ```
//!
//! `run` boots that directory with scripts/qemu-run.sh. It is the default
//! command, and this crate is the workspace's default member, so plain
//! `cargo run` builds and boots as well. The same directory is what goes onto
//! the board's USB stick later.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};

const USAGE: &str = "\
usage: cargo xtask [command] [--release] [-- <extra QEMU arguments>]

commands:
  run     build, then boot the ESP in QEMU (exit status as in the README).
          The default, so plain `cargo run` does the same.
  build   build the loader and the kernel, and lay out the ESP
  help    print this text
";

/// The command on the command line.
#[derive(Clone, Copy)]
enum Action {
    Run,
    Build,
    Help,
}

impl Action {
    fn parse(word: &str) -> Option<Action> {
        match word {
            "run" => Some(Action::Run),
            "build" => Some(Action::Build),
            "help" | "-h" | "--help" => Some(Action::Help),
            _ => None,
        }
    }
}

/// One crate to build, the file cargo produces, and where it goes on the ESP.
struct Artifact {
    package: &'static str,
    target: &'static str,
    file: &'static str,
    esp_path: &'static str,
}

const KERNEL: Artifact = Artifact {
    package: "governor_kernel",
    target: "x86_64-unknown-none",
    file: "governor_kernel",
    esp_path: "EFI/governor/kernel.elf",
};

const LOADER: Artifact = Artifact {
    package: "governor_loader",
    target: "x86_64-unknown-uefi",
    file: "governor_loader.efi",
    esp_path: "EFI/BOOT/BOOTX64.EFI",
};

fn main() -> ExitCode {
    let mut action = None;
    let mut release = false;
    let mut qemu_args: Vec<OsString> = Vec::new();
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let word = arg.to_str();
        if word == Some("--release") {
            release = true;
        } else if word == Some("--") {
            qemu_args.extend(args.by_ref());
        } else if let Some(parsed) = word.and_then(Action::parse).filter(|_| action.is_none()) {
            // At most one command, before or after the options.
            action = Some(parsed);
        } else {
            return usage_error(&format!("unexpected argument {}", arg.to_string_lossy()));
        }
    }

    // No command means run, so that plain `cargo run` builds and boots.
    let result = match action.unwrap_or(Action::Run) {
        Action::Run => build(release).and_then(|esp| run(&esp, &qemu_args)),
        Action::Build if qemu_args.is_empty() => build(release).map(|_| ExitCode::SUCCESS),
        Action::Build => return usage_error("only run takes QEMU arguments"),
        Action::Help => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
    };
    match result {
        Ok(code) | Err(code) => code,
    }
}

/// A bad command line: the reason, then the usage text, then exit status 2.
fn usage_error(reason: &str) -> ExitCode {
    eprintln!("xtask: {reason}\n");
    eprint!("{USAGE}");
    ExitCode::from(2)
}

/// Builds the kernel and the loader, copies them into the ESP directory and
/// returns its path.
fn build(release: bool) -> Result<PathBuf, ExitCode> {
    let root = workspace_root();
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let profile = if release { "release" } else { "debug" };
    let esp = target_dir.join("boot").join(profile).join("esp");

    for artifact in [&KERNEL, &LOADER] {
        cargo_build(&root, artifact, release)?;
        let built = target_dir
            .join(artifact.target)
            .join(profile)
            .join(artifact.file);
        copy(&built, &esp.join(artifact.esp_path))?;
    }

    println!(
        "xtask: ESP ready at {}",
        esp.strip_prefix(&root).unwrap_or(&esp).display()
    );
    for artifact in [&LOADER, &KERNEL] {
        let bytes = fs::metadata(esp.join(artifact.esp_path)).map_or(0, |m| m.len());
        println!("  {:<26} {bytes:>8} bytes", artifact.esp_path);
    }
    Ok(esp)
}

/// Runs `cargo build` for one crate and its target.
fn cargo_build(root: &Path, artifact: &Artifact, release: bool) -> Result<(), ExitCode> {
    // Cargo sets CARGO for the programs it runs, so the nested builds use the
    // same cargo, and the same pinned toolchain, as `cargo xtask` itself.
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args([
        "build",
        "--package",
        artifact.package,
        "--target",
        artifact.target,
    ]);
    if release {
        cmd.arg("--release");
    }
    let status = cmd.status().map_err(|err| {
        eprintln!("xtask: can't run cargo: {err}");
        ExitCode::FAILURE
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(exit_code(status))
    }
}

/// Boots the ESP with scripts/qemu-run.sh and passes its exit status on.
fn run(esp: &Path, qemu_args: &[OsString]) -> Result<ExitCode, ExitCode> {
    let script = workspace_root().join("scripts/qemu-run.sh");
    let status = Command::new(&script)
        .arg(esp)
        .args(qemu_args)
        .status()
        .map_err(|err| {
            eprintln!("xtask: can't run {}: {err}", script.display());
            ExitCode::FAILURE
        })?;
    Ok(exit_code(status))
}

fn copy(from: &Path, to: &Path) -> Result<(), ExitCode> {
    let parent = to.parent().expect("every ESP path has a directory");
    fs::create_dir_all(parent)
        .and_then(|()| fs::copy(from, to))
        .map(drop)
        .map_err(|err| {
            eprintln!(
                "xtask: copying {} to {}: {err}",
                from.display(),
                to.display()
            );
            ExitCode::FAILURE
        })
}

/// A child's exit status as ours. A child killed by a signal has no code, so
/// that becomes a plain failure.
fn exit_code(status: ExitStatus) -> ExitCode {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from)
}

fn workspace_root() -> PathBuf {
    // xtask/ sits directly under the workspace root.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .expect("xtask/ has a parent directory")
        .to_path_buf()
}
