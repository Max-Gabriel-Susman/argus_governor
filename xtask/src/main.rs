//! The build tool: `cargo xtask [command]`.
//!
//! Cargo on stable can't build different crates of one workspace for
//! different targets in a single invocation, and this workspace needs two:
//! the loader is a UEFI application, the kernel a bare-metal ELF. So this
//! program runs cargo once per crate, with the right `--target`, and lays the
//! results out as an ESP directory:
//!
//! ```text
//! target/boot/<image>/<profile>/esp/EFI/BOOT/BOOTX64.EFI      the loader
//! target/boot/<image>/<profile>/esp/EFI/governor/kernel.elf   the kernel
//! ```
//!
//! There are two images. `qemu` turns on the loader's `qemu` feature, so a run
//! ends through QEMU's isa-debug-exit device. `hardware` leaves it off, so the
//! loader halts at the end, as it must on the real box.
//!
//! `run` builds the QEMU image and boots it with scripts/qemu-run.sh. It is the
//! default command, and this crate is the workspace's default member, so plain
//! `cargo run` builds and boots as well.
//!
//! `bundle` and `release` are the build machine's half of updates
//! (docs/ota.md): `bundle` builds the gateway and the reaper and packs them
//! with their `bundle.json`, and `release` signs a new targets list naming the bundles.
//! Both run `governor_fleet`, which holds the archive and the signing code, so
//! this crate keeps its no-dependency build.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};

const USAGE: &str = "\
usage: cargo xtask [command] [--release] [--tcg] [-- <extra QEMU arguments>]

commands:
  run     build the QEMU image and boot it (exit status as in the README).
          The default, so plain `cargo run` does the same.
  build   build both images, for QEMU and for the hardware
  bundle --version V --security-version N --out FILE [--release]
          build the gateway and the reaper and pack them as an update
          bundle, the store layouts asked of the gateway itself
  release --repo DIR --keys DIR BUNDLE...
          copy the bundles into the update repository and sign a new targets
          list with them, with the targets key in DIR (governor_fleet release)
  help    print this text

options:
  --release  optimized builds
  --tcg      run under TCG instead of KVM: slower, but it checks every
             instruction against the CPU model, so it is the strict test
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

/// Which machine an image is for.
#[derive(Clone, Copy)]
enum Image {
    /// QEMU: the loader's `qemu` feature is on, so runs end through
    /// isa-debug-exit.
    Qemu,
    /// The real box: no `qemu` feature, so the loader halts at the end.
    Hardware,
}

impl Image {
    fn name(self) -> &'static str {
        match self {
            Image::Qemu => "qemu",
            Image::Hardware => "hardware",
        }
    }
}

/// One crate to build, the file cargo produces, and where it goes on the ESP.
struct Artifact {
    package: &'static str,
    target: &'static str,
    file: &'static str,
    esp_path: &'static str,
    /// Whether the crate has the `qemu` feature, which the QEMU image enables.
    has_qemu_feature: bool,
}

const KERNEL: Artifact = Artifact {
    package: "governor_kernel",
    target: "x86_64-unknown-none",
    file: "governor_kernel",
    esp_path: "EFI/governor/kernel.elf",
    has_qemu_feature: false,
};

const LOADER: Artifact = Artifact {
    package: "governor_loader",
    target: "x86_64-unknown-uefi",
    file: "governor_loader.efi",
    esp_path: "EFI/BOOT/BOOTX64.EFI",
    has_qemu_feature: true,
};

/// The CPUs code may be built for. The target box's Atom x5-E3940 has Goldmont
/// cores, so `goldmont` is the newest allowed.
const ALLOWED_TARGET_CPUS: [&str; 3] = ["x86-64", "x86-64-v2", "goldmont"];

fn main() -> ExitCode {
    let first = env::args().nth(1);
    match first.as_deref() {
        Some("bundle") => return bundle(env::args().skip(2).collect()).unwrap_or_else(|code| code),
        Some("release") => {
            return release(env::args().skip(2).collect()).unwrap_or_else(|code| code);
        }
        _ => {}
    }
    let mut action = None;
    let mut release = false;
    let mut tcg = false;
    let mut qemu_args: Vec<OsString> = Vec::new();
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let word = arg.to_str();
        if word == Some("--release") {
            release = true;
        } else if word == Some("--tcg") {
            tcg = true;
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
        Action::Run => build(Image::Qemu, release).and_then(|esp| run(&esp, tcg, &qemu_args)),
        Action::Build if tcg || !qemu_args.is_empty() => {
            return usage_error("only run takes --tcg and QEMU arguments");
        }
        Action::Build => build(Image::Qemu, release)
            .and_then(|_| build(Image::Hardware, release))
            .map(|_| ExitCode::SUCCESS),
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

/// Builds the kernel and the loader for `image`, copies them into that image's
/// ESP directory and returns its path.
fn build(image: Image, release: bool) -> Result<PathBuf, ExitCode> {
    check_target_cpu()?;
    let root = workspace_root();
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let profile = if release { "release" } else { "debug" };
    let esp = target_dir
        .join("boot")
        .join(image.name())
        .join(profile)
        .join("esp");

    for artifact in [&KERNEL, &LOADER] {
        cargo_build(&root, artifact, image, release)?;
        // Both images build to the same file under target/<triple>, so the
        // copy has to happen right after each build.
        let built = target_dir
            .join(artifact.target)
            .join(profile)
            .join(artifact.file);
        copy(&built, &esp.join(artifact.esp_path))?;
    }

    println!(
        "xtask: {} ESP ready at {}",
        image.name(),
        esp.strip_prefix(&root).unwrap_or(&esp).display()
    );
    for artifact in [&LOADER, &KERNEL] {
        let bytes = fs::metadata(esp.join(artifact.esp_path)).map_or(0, |m| m.len());
        println!("  {:<26} {bytes:>8} bytes", artifact.esp_path);
    }
    Ok(esp)
}

/// Refuses a `target-cpu` in RUSTFLAGS that the box can't run. Its Goldmont
/// cores have no AVX, AVX2 or BMI, and code built for a newer CPU, such as
/// the dev box with `target-cpu=native`, faults on them with #UD.
fn check_target_cpu() -> Result<(), ExitCode> {
    let rustflags = env::var("RUSTFLAGS").unwrap_or_default();
    let encoded = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    // `-C target-cpu=x`, `-Ctarget-cpu=x` and `--codegen target-cpu=x` all
    // carry the value in a flag containing `target-cpu=x`.
    let flags = rustflags.split_whitespace().chain(encoded.split('\x1f'));
    for flag in flags {
        if let Some((_, cpu)) = flag.split_once("target-cpu=")
            && !ALLOWED_TARGET_CPUS.contains(&cpu)
        {
            eprintln!(
                "xtask: RUSTFLAGS asks for target-cpu={cpu}, which the Atom x5-E3940 \
                 can't run: its Goldmont cores lack AVX, AVX2 and BMI, and stray \
                 instructions fault with #UD. Unset it. If a target-cpu is needed, \
                 use one of: {}.",
                ALLOWED_TARGET_CPUS.join(", ")
            );
            return Err(ExitCode::from(2));
        }
    }
    Ok(())
}

/// Runs `cargo build` for one crate and its target.
fn cargo_build(
    root: &Path,
    artifact: &Artifact,
    image: Image,
    release: bool,
) -> Result<(), ExitCode> {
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
    if artifact.has_qemu_feature && matches!(image, Image::Qemu) {
        cmd.args(["--features", "qemu"]);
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
fn run(esp: &Path, tcg: bool, qemu_args: &[OsString]) -> Result<ExitCode, ExitCode> {
    let script = workspace_root().join("scripts/qemu-run.sh");
    let mut cmd = Command::new(&script);
    if tcg {
        cmd.arg("--tcg");
    }
    let status = cmd.arg(esp).args(qemu_args).status().map_err(|err| {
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
    // xtask/ sits directly under the workspace root. `cargo run` also sets
    // CARGO_MANIFEST_DIR while the program runs, which stays right if the
    // checkout was moved after this binary was built; the value compiled in
    // is the fallback.
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    manifest_dir
        .parent()
        .expect("xtask/ has a parent directory")
        .to_path_buf()
}

/// `cargo build` of a host package, release or not, and the path of its
/// binary.
fn build_host(root: &Path, package: &str, release: bool) -> Result<PathBuf, ExitCode> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args(["build", "--package", package]);
    // `cargo run` gives xtask its own package's variables. A build script
    // that watches one (ring's watches CARGO_MANIFEST_DIR) would then rerun,
    // and everything above it rebuild, each time a plain `cargo build` and
    // this one take turns.
    for (name, _) in env::vars_os() {
        if let Some(name) = name.to_str()
            && (name.starts_with("CARGO_PKG_")
                || matches!(
                    name,
                    "CARGO_MANIFEST_DIR"
                        | "CARGO_MANIFEST_PATH"
                        | "CARGO_CRATE_NAME"
                        | "CARGO_BIN_NAME"
                        | "CARGO_PRIMARY_PACKAGE"
                ))
        {
            cmd.env_remove(name);
        }
    }
    if release {
        cmd.arg("--release");
    }
    let status = cmd.status().map_err(|err| {
        eprintln!("xtask: can't run cargo: {err}");
        ExitCode::FAILURE
    })?;
    if !status.success() {
        return Err(exit_code(status));
    }
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    Ok(target_dir
        .join(if release { "release" } else { "debug" })
        .join(package))
}

/// Runs `program` with `args`, and fails as it does.
fn run_tool(program: &Path, args: &[String]) -> Result<String, ExitCode> {
    let output = Command::new(program).args(args).output().map_err(|err| {
        eprintln!("xtask: can't run {}: {err}", program.display());
        ExitCode::FAILURE
    })?;
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(exit_code(output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The value after `flag` in `args`, taken out of them.
fn take(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let at = args.iter().position(|a| a == flag)?;
    if at + 1 >= args.len() {
        return None;
    }
    let value = args.remove(at + 1);
    args.remove(at);
    Some(value)
}

fn bundle(mut args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let release = match args.iter().position(|a| a == "--release") {
        Some(at) => {
            args.remove(at);
            true
        }
        None => false,
    };
    let (Some(version), Some(security_version), Some(out)) = (
        take(&mut args, "--version"),
        take(&mut args, "--security-version"),
        take(&mut args, "--out"),
    ) else {
        return Err(usage_error(
            "bundle needs --version, --security-version and --out",
        ));
    };
    if let Some(extra) = args.first() {
        return Err(usage_error(&format!("unexpected argument {extra}")));
    }
    check_target_cpu()?;
    let root = workspace_root();
    let gateway = build_host(&root, "governor_gateway", release)?;
    // The reaper ships with the gateway: it ends remote sessions on the same
    // host (docs/remote-access.md), and comes through the same signed updates.
    let reaper = build_host(&root, "governor_access", release)?.with_file_name("governor_reaper");
    let fleet = build_host(&root, "governor_fleet", false)?;
    // The layouts come from the build itself, so bundle.json can't claim
    // what the binary doesn't do.
    let layouts = run_tool(&gateway, &["--store-layouts".into()])?;
    let field = |name: &str| -> Option<String> {
        let start = layouts.find(&format!("\"{name}\":"))? + name.len() + 3;
        let rest = &layouts[start..];
        let end = rest.find(if rest.starts_with('[') { ']' } else { '}' })?;
        Some(
            rest[..=end]
                .trim_matches(|c| c == '[' || c == ']' || c == '}')
                .to_string(),
        )
    };
    let (Some(reads), Some(writes)) = (field("reads"), field("writes")) else {
        eprintln!("xtask: the gateway's --store-layouts said {layouts:?}");
        return Err(ExitCode::FAILURE);
    };
    let printed = run_tool(
        &fleet,
        &[
            "bundle".into(),
            "--part".into(),
            "gateway".into(),
            "--version".into(),
            version,
            "--security-version".into(),
            security_version,
            "--reads".into(),
            reads,
            "--writes".into(),
            writes,
            "--exec".into(),
            "governor_gateway,governor_reaper".into(),
            "--out".into(),
            out,
            format!("governor_gateway={}", gateway.display()),
            format!("governor_reaper={}", reaper.display()),
        ],
    )?;
    print!("{printed}");
    Ok(ExitCode::SUCCESS)
}

fn release(args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let root = workspace_root();
    let fleet = build_host(&root, "governor_fleet", false)?;
    let mut line = vec!["release".to_string()];
    line.extend(args);
    print!("{}", run_tool(&fleet, &line)?);
    Ok(ExitCode::SUCCESS)
}
