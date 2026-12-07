//! The build tool: `cargo xtask [command]`.
//!
//! Cargo on stable can't build different crates of one workspace for
//! different targets in a single invocation, and this workspace needs two:
//! the loader is a UEFI application, the kernel a bare-metal ELF. So this
//! program runs cargo once per crate, with the right `--target`: the kernel
//! first, then the loader, which carries the kernel inside itself (its
//! build script embeds the file GOVERNOR_KERNEL_ELF names). The ESP holds
//! one file:
//!
//! ```text
//! target/boot/<image>/<profile>/esp/EFI/BOOT/BOOTX64.EFI   the loader, with the kernel
//! target/boot/<image>/<profile>/kernel.elf                 the kernel it embeds
//! target/boot/<image>/<profile>/kernel.sig                 its signature, embedded too
//! target/boot/<image>/<profile>/enroll/EFI/BOOT/BOOTX64.EFI
//!                                                          the Secure Boot key enrollment app
//! ```
//!
//! The kernel is signed with the node release key before the loader is
//! built around it (docs/signed-boot.md): GOVERNOR_NODE_KEY's, or a
//! development key of this checkout's own under the target directory.
//! `node-key` makes a release key, and `sign-kernel` signs a kernel into a
//! slot directory for the updates' image path. `sign-loader` signs a loader
//! for UEFI Secure Boot with the project's db key (docs/secure-boot.md),
//! through sbsign.
//!
//! There are two images. `qemu` turns on the loader's and the kernel's `qemu`
//! features, so a run ends through QEMU's isa-debug-exit device. `hardware`
//! leaves them off, so the kernel halts at the end, as it must on the real
//! box.
//!
//! `run` builds the QEMU image and boots it with scripts/qemu-run.sh. It is the
//! default command, and this crate is the workspace's default member, so plain
//! `cargo run` builds and boots as well.
//!
//! `usb` copies the hardware image onto a FAT32 stick that is already
//! mounted, and `console` opens the box's serial console, both for the
//! steps in the README's "On the box". `usb` only ever writes files under
//! the mount point it is given: it never formats anything, never opens a
//! block device, and refuses a mount that isn't vfat, or that is this
//! machine's own ESP.
//!
//! `netboot` stages an image as a TFTP root, for the box to PXE-boot from
//! the bench's dnsmasq (deploy/netboot/) or for QEMU to boot from its own
//! TFTP server (`scripts/qemu-run.sh --netboot`). It writes one file under
//! the root it is given, and replaces it in one rename.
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
  usb <mount point>
          build the hardware image (release) and copy its ESP, and
          scripts/linux-report.sh, onto a FAT32 stick that is already
          mounted there. It refuses anything that isn't a vfat mount, and
          never formats or writes a device
  netboot [--qemu] [--release] [--root DIR]
          build an image and stage it in DIR as a TFTP root for a PXE
          boot: the hardware image (always release), or with --qemu the
          QEMU image (debug unless --release). DIR must exist; by default
          it is target/netboot/<image>, made if needed. For the bench's
          dnsmasq it is /srv/governor/esp (docs/netboot.md). Only
          EFI/BOOT/BOOTX64.EFI under DIR is written, swapped in with one
          rename, so a box booting meanwhile gets the old file or the new
  console [--adapter NAME] [--log FILE]
          open the box's console on the USB serial adapter at 115200 8N1
          with picocom, or tio, logging to FILE (by default a new
          console-<date>-<time>.log here). NAME is the adapter's name in
          /dev/serial/by-id, or part of it, needed when there are several
  bundle --version V --security-version N --out FILE [--release]
          build the gateway and the reaper and pack them as an update
          bundle, the store layouts asked of the gateway itself
  node-key DIR
          make the node release key in DIR, an existing directory:
          node-release.key (secret, mode 600) and node-release.pub. Keep
          DIR off every networked machine but the build machine
  sign-kernel --kernel ELF --version V --security-version N --slot DIR
          copy a kernel into the slot directory DIR as kernel.elf and sign
          it there as kernel.sig (docs/signed-boot.md)
  sign-loader --key FILE --cert FILE --in EFI --out EFI
          sign a loader for Secure Boot with the db key and its certificate
          (scripts/secure-boot-keys.sh made them), through sbsign, and
          check it with sbverify; OUT is written under a temporary name and
          renamed into place, so it can be the TFTP root's loader
          (docs/secure-boot.md)
  release --repo DIR --keys DIR BUNDLE...
          copy the bundles into the update repository and sign a new targets
          list with them, with the targets key in DIR (governor_fleet release)
  help    print this text

options:
  --release  optimized builds
  --tcg      run under TCG instead of KVM: slower, but it checks every
             instruction against the CPU model, so it is the strict test

environment:
  GOVERNOR_NODE_CONFIG=FILE
             embed the node's configuration, as node-config wrote it, in
             the hardware image (build, usb, netboot), which then runs the
             node; without it the hardware image boots and halts. The QEMU
             image takes its configuration from fw_cfg instead
  GOVERNOR_NODE_KEY=DIR
             sign kernels with the node release key in DIR, as node-key
             made it, and build it into the loader; without it, a
             development key of this checkout's own, made under the target
             directory, which is fine for QEMU and never for a site
  GOVERNOR_KERNEL_VERSION=V, GOVERNOR_SECURITY_VERSION=N
             the version and security version the built-in kernel is
             signed as: by default the workspace's version and 1
  GOVERNOR_STALL=tasks:S or masked:S
             a bench build only: the hardware image's node hangs on purpose
             S seconds after its tasks start, with a task that never yields
             or with interrupts masked, to check that its watchdog resets
             the box. The QEMU image takes the same words from fw_cfg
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// One crate to build and the file cargo produces.
struct Artifact {
    package: &'static str,
    target: &'static str,
    file: &'static str,
    /// Whether the crate has the `qemu` feature, which the QEMU image enables.
    has_qemu_feature: bool,
}

const KERNEL: Artifact = Artifact {
    package: "governor_kernel",
    target: "x86_64-unknown-none",
    file: "governor_kernel",
    has_qemu_feature: true,
};

const LOADER: Artifact = Artifact {
    package: "governor_loader",
    target: "x86_64-unknown-uefi",
    file: "governor_loader.efi",
    has_qemu_feature: true,
};

const ENROLL: Artifact = Artifact {
    package: "governor_enroll",
    target: "x86_64-unknown-uefi",
    file: "governor_enroll.efi",
    has_qemu_feature: true,
};

/// Where the loader goes on the ESP: the fallback path firmware boots from a
/// disk with no boot entry of its own.
const LOADER_ESP_PATH: &str = "EFI/BOOT/BOOTX64.EFI";

/// The enrollment app's own ESP, next to the image's: the same fallback
/// path, for a stick of its own.
const ENROLL_DIR: &str = "enroll";

/// The kernel the loader embeds, next to the image's ESP. It stays there
/// for the instruction scan and for reading with objdump.
const KERNEL_FILE: &str = "kernel.elf";

/// The variable the loader's build script reads the kernel's path from.
const KERNEL_VARIABLE: &str = "GOVERNOR_KERNEL_ELF";

/// The kernel's detached signature, next to it.
const SIGNATURE_FILE: &str = "kernel.sig";

/// The variables the loader's build script reads the signature's path and
/// the node release key's public half from.
const SIGNATURE_VARIABLE: &str = "GOVERNOR_KERNEL_SIG";
const PUBLIC_VARIABLE: &str = "GOVERNOR_NODE_PUBLIC";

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
        Some("usb") => return usb(env::args().skip(2).collect()).unwrap_or_else(|code| code),
        Some("netboot") => {
            return netboot(env::args().skip(2).collect()).unwrap_or_else(|code| code);
        }
        Some("console") => {
            return console(env::args().skip(2).collect()).unwrap_or_else(|code| code);
        }
        Some("node-key") => {
            return node_key_command(env::args().skip(2).collect()).unwrap_or_else(|code| code);
        }
        Some("sign-kernel") => {
            return sign_kernel_command(env::args().skip(2).collect()).unwrap_or_else(|code| code);
        }
        Some("sign-loader") => {
            return sign_loader_command(env::args().skip(2).collect()).unwrap_or_else(|code| code);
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

/// Builds the kernel, then the loader with the kernel inside it, for
/// `image`, puts the loader in that image's ESP directory and returns its
/// path.
fn build(image: Image, release: bool) -> Result<PathBuf, ExitCode> {
    check_target_cpu()?;
    let root = workspace_root();
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let profile = if release { "release" } else { "debug" };
    let boot = target_dir.join("boot").join(image.name()).join(profile);
    let esp = boot.join("esp");
    // Both images build to the same file under target/<triple>, so each copy
    // has to happen right after its build.
    let built = |artifact: &Artifact| {
        target_dir
            .join(artifact.target)
            .join(profile)
            .join(artifact.file)
    };

    cargo_build(&root, &KERNEL, image, release, None)?;
    let kernel = boot.join(KERNEL_FILE);
    copy(&built(&KERNEL), &kernel)?;
    // The kernel is signed before the loader is built around it, and the
    // loader carries the signature and the node release key's public half
    // with it (docs/signed-boot.md).
    let key = node_key(&root, &target_dir)?;
    let signature = boot.join(SIGNATURE_FILE);
    let version = env::var("GOVERNOR_KERNEL_VERSION")
        .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
    let security_version =
        env::var("GOVERNOR_SECURITY_VERSION").unwrap_or_else(|_| "1".to_string());
    sign_kernel(
        &root,
        &key,
        &kernel,
        &version,
        &security_version,
        &signature,
    )?;
    let embedded = Embedded {
        kernel: &kernel,
        signature: &signature,
        public: &key.public,
    };
    cargo_build(&root, &LOADER, image, release, Some(&embedded))?;
    copy(&built(&LOADER), &esp.join(LOADER_ESP_PATH))?;
    cargo_build(&root, &ENROLL, image, release, None)?;
    copy(
        &built(&ENROLL),
        &boot.join(ENROLL_DIR).join(LOADER_ESP_PATH),
    )?;

    println!(
        "xtask: {} ESP ready at {}",
        image.name(),
        esp.strip_prefix(&root).unwrap_or(&esp).display()
    );
    let size = |path: &Path| fs::metadata(path).map_or(0, |m| m.len());
    println!(
        "  {LOADER_ESP_PATH:<26} {:>8} bytes, with the kernel inside ({} bytes)",
        size(&esp.join(LOADER_ESP_PATH)),
        size(&kernel)
    );
    println!(
        "  the kernel signed as version {version}, security version {security_version}, \
         by {}",
        if key.development {
            "this checkout's development key (not for a site)"
        } else {
            "the node release key in GOVERNOR_NODE_KEY"
        }
    );
    Ok(esp)
}

/// The node release key's files.
struct NodeKey {
    secret: PathBuf,
    public: PathBuf,
    /// Made by xtask for this checkout, under the target directory.
    development: bool,
}

/// The key in GOVERNOR_NODE_KEY's directory, as `node-key` made it, or else
/// a development key of this checkout's own, made the first time under the
/// target directory, which nothing tracks. A box only boots kernels signed
/// by the key its loader was built with, so a site's loader and kernels are
/// built with GOVERNOR_NODE_KEY.
fn node_key(root: &Path, target_dir: &Path) -> Result<NodeKey, ExitCode> {
    let (dir, development) = match env::var_os("GOVERNOR_NODE_KEY") {
        Some(dir) => (PathBuf::from(dir), false),
        None => (target_dir.join("boot").join("dev-key"), true),
    };
    let key = NodeKey {
        secret: dir.join("node-release.key"),
        public: dir.join("node-release.pub"),
        development,
    };
    if !key.public.exists() {
        if !development {
            eprintln!(
                "xtask: GOVERNOR_NODE_KEY names {}, which holds no node-release.pub. \
                 Make a key with: cargo xtask node-key DIR",
                dir.display()
            );
            return Err(ExitCode::from(2));
        }
        fs::create_dir_all(&dir).map_err(|err| {
            eprintln!("xtask: can't make {}: {err}", dir.display());
            ExitCode::FAILURE
        })?;
        let sign = signer(root)?;
        run_tool(&sign, &["key".into(), dir.display().to_string()])?;
    }
    Ok(key)
}

/// Builds governor_sign and returns its path.
fn signer(root: &Path) -> Result<PathBuf, ExitCode> {
    Ok(build_host_with(root, "governor_boot", false, &["std"])?.with_file_name("governor_sign"))
}

fn sign_kernel(
    root: &Path,
    key: &NodeKey,
    kernel: &Path,
    version: &str,
    security_version: &str,
    out: &Path,
) -> Result<(), ExitCode> {
    let sign = signer(root)?;
    run_tool(
        &sign,
        &[
            "sign".into(),
            "--key".into(),
            key.secret.display().to_string(),
            "--kernel".into(),
            kernel.display().to_string(),
            "--version".into(),
            version.into(),
            "--security-version".into(),
            security_version.into(),
            "--out".into(),
            out.display().to_string(),
        ],
    )?;
    Ok(())
}

/// What the loader's build script embeds.
struct Embedded<'a> {
    kernel: &'a Path,
    signature: &'a Path,
    public: &'a Path,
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
///
/// `embedded` is the kernel for the loader to embed, with its signature and
/// the public key to check it with, given to its build script in
/// GOVERNOR_KERNEL_ELF, GOVERNOR_KERNEL_SIG and GOVERNOR_NODE_PUBLIC.
fn cargo_build(
    root: &Path,
    artifact: &Artifact,
    image: Image,
    release: bool,
    embedded: Option<&Embedded>,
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
    match embedded {
        Some(e) => cmd
            .env(KERNEL_VARIABLE, e.kernel)
            .env(SIGNATURE_VARIABLE, e.signature)
            .env(PUBLIC_VARIABLE, e.public),
        None => cmd
            .env_remove(KERNEL_VARIABLE)
            .env_remove(SIGNATURE_VARIABLE)
            .env_remove(PUBLIC_VARIABLE),
    };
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
    build_host_with(root, package, release, &[])
}

/// [`build_host`] with some of the package's features turned on.
fn build_host_with(
    root: &Path,
    package: &str,
    release: bool,
    features: &[&str],
) -> Result<PathBuf, ExitCode> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args(["build", "--package", package]);
    if !features.is_empty() {
        cmd.args(["--features", &features.join(",")]);
    }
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

fn node_key_command(args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let [dir] = args.as_slice() else {
        return Err(usage_error("node-key takes one directory"));
    };
    let sign = signer(&workspace_root())?;
    print!("{}", run_tool(&sign, &["key".into(), dir.clone()])?);
    Ok(ExitCode::SUCCESS)
}

/// Signs a kernel into a slot directory: DIR/kernel.elf and DIR/kernel.sig,
/// the kernel copied and the signature written, each to a temporary name
/// renamed into place.
fn sign_kernel_command(mut args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let (Some(kernel), Some(version), Some(security_version), Some(slot)) = (
        take(&mut args, "--kernel"),
        take(&mut args, "--version"),
        take(&mut args, "--security-version"),
        take(&mut args, "--slot"),
    ) else {
        return Err(usage_error(
            "sign-kernel needs --kernel, --version, --security-version and --slot",
        ));
    };
    if let Some(extra) = args.first() {
        return Err(usage_error(&format!("unexpected argument {extra}")));
    }
    let root = workspace_root();
    let target_dir =
        env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let key = node_key(&root, &target_dir)?;
    let slot = PathBuf::from(slot);
    if !slot.is_dir() {
        eprintln!("xtask: {} isn't a directory", slot.display());
        return Err(ExitCode::from(2));
    }
    let tmp = slot.join("kernel.elf.tmp");
    copy(Path::new(&kernel), &tmp)?;
    fs::rename(&tmp, slot.join(KERNEL_FILE)).map_err(|err| {
        eprintln!("xtask: can't rename into {}: {err}", slot.display());
        ExitCode::FAILURE
    })?;
    sign_kernel(
        &root,
        &key,
        &slot.join(KERNEL_FILE),
        &version,
        &security_version,
        &slot.join(SIGNATURE_FILE),
    )?;
    if key.development {
        println!("xtask: signed with this checkout's development key (not for a site)");
    }
    Ok(ExitCode::SUCCESS)
}

/// Signs a loader for Secure Boot: sbsign with the db key, written to a
/// temporary name next to OUT, checked with sbverify against the
/// certificate, then renamed into place.
fn sign_loader_command(mut args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let (Some(key), Some(cert), Some(input), Some(out)) = (
        take(&mut args, "--key"),
        take(&mut args, "--cert"),
        take(&mut args, "--in"),
        take(&mut args, "--out"),
    ) else {
        return Err(usage_error(
            "sign-loader needs --key, --cert, --in and --out",
        ));
    };
    if let Some(extra) = args.first() {
        return Err(usage_error(&format!("unexpected argument {extra}")));
    }
    for tool in ["sbsign", "sbverify"] {
        if !on_path(tool) {
            eprintln!("xtask: {tool} isn't installed (Ubuntu's sbsigntool package)");
            return Err(ExitCode::FAILURE);
        }
    }
    let out = PathBuf::from(out);
    let tmp = out.with_extension("efi.tmp");
    run_tool(
        Path::new("sbsign"),
        &[
            "--key".into(),
            key,
            "--cert".into(),
            cert.clone(),
            "--output".into(),
            tmp.display().to_string(),
            input,
        ],
    )?;
    run_tool(
        Path::new("sbverify"),
        &["--cert".into(), cert, tmp.display().to_string()],
    )?;
    fs::rename(&tmp, &out).map_err(|err| {
        eprintln!("xtask: can't rename {} into place: {err}", tmp.display());
        ExitCode::FAILURE
    })?;
    println!("xtask: signed loader at {}", out.display());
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

// ---- usb ---------------------------------------------------------------------

/// One line of /proc/self/mountinfo, the parts `usb` looks at.
#[derive(Debug, PartialEq, Eq)]
struct Mount {
    /// The device's major:minor numbers.
    device: String,
    point: String,
    read_only: bool,
    fs_type: String,
    source: String,
}

/// Undoes the kernel's escapes in mountinfo: a space is \040, a tab \011, a
/// newline \012 and a backslash \134.
fn unescape(field: &str) -> String {
    let mut out = String::new();
    let mut rest = field;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let code = rest
            .get(at + 1..at + 4)
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match code {
            Some(byte) => {
                out.push(char::from(byte));
                rest = &rest[at + 4..];
            }
            None => {
                out.push('\\');
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The mounts in mountinfo's text (proc(5)): ID, parent, major:minor, root,
/// mount point, options, optional fields up to "-", then the type, the
/// source and the superblock's options.
fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            let fields: Vec<&str> = before.split(' ').collect();
            let mut after = after.split(' ');
            let fs_type = after.next()?.to_string();
            let source = unescape(after.next()?);
            let options = fields.get(5)?;
            Some(Mount {
                device: fields.get(2)?.to_string(),
                point: unescape(fields.get(4)?),
                read_only: options.split(',').any(|o| o == "ro"),
                fs_type,
                source,
            })
        })
        .collect()
}

/// This machine's own ESP lives at /boot/efi on Ubuntu (or /efi, or /boot
/// itself, elsewhere), and /boot holds the kernel: `usb` writes under none
/// of them.
const FORBIDDEN: [&str; 2] = ["/boot", "/efi"];

/// Where a running system mounts its own ESP.
const ESP_POINTS: [&str; 3] = ["/boot/efi", "/efi", "/boot"];

/// Checks that `point` is a writable vfat mount that isn't this machine's
/// ESP, and returns it, or why not.
fn usb_target(mounts: &[Mount], point: &str) -> Result<String, String> {
    if FORBIDDEN
        .iter()
        .any(|f| point == *f || point.starts_with(&format!("{f}/")))
    {
        return Err(format!(
            "{point} is this machine's own boot partition, not a stick"
        ));
    }
    // The last mount on a path is the one in effect.
    let Some(mount) = mounts.iter().rev().find(|m| m.point == point) else {
        return Err(format!(
            "{point} isn't a mount point. Mount the stick first (the file manager does \
             when you plug it in) and give the directory it's mounted on, such as \
             /media/$USER/<label>"
        ));
    };
    if mount.fs_type != "vfat" {
        return Err(format!(
            "{point} is {}, not vfat. The box's firmware boots only from FAT, and this \
             command doesn't format sticks: format it as FAT32 yourself, with care to \
             pick the right device, then mount it again",
            mount.fs_type
        ));
    }
    if mount.read_only {
        return Err(format!("{point} is mounted read-only"));
    }
    // A bind mount of the ESP elsewhere is still the ESP.
    let esp = mounts
        .iter()
        .rev()
        .find(|m| ESP_POINTS.contains(&m.point.as_str()) && m.fs_type == "vfat");
    if let Some(esp) = esp
        && esp.device == mount.device
    {
        return Err(format!(
            "{point} is the same partition as {}, this machine's own ESP",
            esp.point
        ));
    }
    Ok(mount.source.clone())
}

/// Copies `files` (paths relative to `from`) into `to`, making directories as
/// needed, and flushes each file and directory to the stick.
fn copy_flushed(from: &Path, to: &Path, files: &[(&str, &Path)]) -> Result<(), String> {
    for (name, source) in files {
        let source = from.join(source);
        let target = to.join(name);
        let parent = target.parent().expect("every file has a directory");
        fs::create_dir_all(parent)
            .and_then(|()| fs::copy(&source, &target))
            .and_then(|_| fs::File::open(&target)?.sync_all())
            .map_err(|err| {
                format!(
                    "copying {} to {}: {err}",
                    source.display(),
                    target.display()
                )
            })?;
        println!("  {name}");
    }
    // The directory entries too, so nothing is left only in the cache.
    for dir in ["EFI/BOOT", "EFI", ""] {
        if let Ok(handle) = fs::File::open(to.join(dir)) {
            let _ = handle.sync_all();
        }
    }
    Ok(())
}

fn usb(args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let [point] = args.as_slice() else {
        return Err(usage_error(
            "usb takes one argument: the stick's mount point",
        ));
    };
    let point = fs::canonicalize(point).map_err(|err| {
        eprintln!("xtask: {point}: {err}");
        ExitCode::FAILURE
    })?;
    let point_text = point.to_string_lossy().into_owned();
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").map_err(|err| {
        eprintln!("xtask: can't read /proc/self/mountinfo: {err}");
        ExitCode::FAILURE
    })?;
    let source = usb_target(&parse_mountinfo(&mountinfo), &point_text).map_err(|reason| {
        eprintln!("xtask: {reason}");
        ExitCode::from(2)
    })?;

    let esp = build(Image::Hardware, true)?;
    println!("xtask: copying to {point_text} (vfat, {source}):");
    let report = workspace_root().join("scripts/linux-report.sh");
    let files: [(&str, &Path); 2] = [
        (LOADER_ESP_PATH, Path::new(LOADER_ESP_PATH)),
        ("linux-report.sh", &report),
    ];
    copy_flushed(&esp, &point, &files).map_err(|reason| {
        eprintln!("xtask: {reason}");
        ExitCode::FAILURE
    })?;
    println!(
        "xtask: done. Unmount it before pulling it out: eject it in the file manager, \
         or run umount {point_text}"
    );
    Ok(ExitCode::SUCCESS)
}

// ---- netboot -----------------------------------------------------------------

/// What `netboot` was asked for.
#[derive(Debug, PartialEq, Eq)]
struct Netboot {
    image: Image,
    release: bool,
    /// The TFTP root, or None for the default under the target directory.
    root: Option<PathBuf>,
}

fn parse_netboot(args: &[String]) -> Result<Netboot, String> {
    let mut qemu = false;
    let mut release = false;
    let mut root = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--qemu" => qemu = true,
            "--release" => release = true,
            "--root" if root.is_none() => {
                let dir = args.next().ok_or("--root needs a directory")?;
                root = Some(PathBuf::from(dir));
            }
            other => return Err(format!("netboot doesn't take {other}")),
        }
    }
    Ok(if qemu {
        Netboot {
            image: Image::Qemu,
            release,
            root,
        }
    } else {
        // The box only ever runs optimized builds, as with `usb`.
        Netboot {
            image: Image::Hardware,
            release: true,
            root,
        }
    })
}

/// Puts the loader from `esp` at EFI/BOOT/BOOTX64.EFI under `root` and
/// returns its path. It is copied to a temporary name in the same directory,
/// flushed, made readable by everyone (dnsmasq serves files as its own user)
/// and renamed over the old file, so a TFTP read sees one file or the other,
/// never a half-written one.
fn stage(esp: &Path, root: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;

    if !root.is_dir() {
        return Err(format!(
            "{} isn't a directory. Make it first (docs/netboot.md says how)",
            root.display()
        ));
    }
    let target = root.join(LOADER_ESP_PATH);
    let dir = target.parent().expect("the loader's path has a directory");
    let temporary = dir.join(format!(".BOOTX64.EFI.{}", std::process::id()));
    let result = fs::create_dir_all(dir)
        .and_then(|()| fs::copy(esp.join(LOADER_ESP_PATH), &temporary))
        .and_then(|_| fs::set_permissions(&temporary, fs::Permissions::from_mode(0o644)))
        .and_then(|()| fs::File::open(&temporary)?.sync_all())
        .and_then(|()| fs::rename(&temporary, &target))
        .and_then(|()| fs::File::open(dir)?.sync_all());
    result.map(|()| target).map_err(|err| {
        let _ = fs::remove_file(&temporary);
        format!("staging {}: {err}", root.join(LOADER_ESP_PATH).display())
    })
}

fn netboot(args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let asked = parse_netboot(&args).map_err(|reason| usage_error(&reason))?;
    let root = match asked.root {
        Some(root) => root,
        None => {
            let target_dir = env::var_os("CARGO_TARGET_DIR")
                .map_or_else(|| workspace_root().join("target"), PathBuf::from);
            let root = target_dir.join("netboot").join(asked.image.name());
            fs::create_dir_all(&root).map_err(|err| {
                eprintln!("xtask: making {}: {err}", root.display());
                ExitCode::FAILURE
            })?;
            root
        }
    };
    // Checked before the build too, so a typo fails at once.
    if !root.is_dir() {
        eprintln!(
            "xtask: {} isn't a directory. Make it first (docs/netboot.md says how)",
            root.display()
        );
        return Err(ExitCode::from(2));
    }
    let esp = build(asked.image, asked.release)?;
    let staged = stage(&esp, &root).map_err(|reason| {
        eprintln!("xtask: {reason}");
        ExitCode::FAILURE
    })?;
    println!(
        "xtask: {} image staged for netboot at {}",
        asked.image.name(),
        staged.display()
    );
    match asked.image {
        Image::Qemu => println!(
            "  boot it with: scripts/qemu-run.sh --netboot {}",
            root.display()
        ),
        Image::Hardware => println!(
            "  dnsmasq serves it when its tftp-root is {}",
            root.display()
        ),
    }
    Ok(ExitCode::SUCCESS)
}

// ---- console -----------------------------------------------------------------

/// Where udev names serial adapters by their USB identity, which stays the
/// same from boot to boot, unlike /dev/ttyUSB0 and its kin.
const BY_ID: &str = "/dev/serial/by-id";

const DIALOUT_HINT: &str = "Serial ports belong to the dialout group. Add yourself to it: \
sudo usermod -aG dialout \"$USER\", then log out and back in.";

/// Picks the adapter: the one asked for, by its by-id name or a part of it,
/// or the only one there is.
fn pick_adapter(names: &[String], asked: Option<&str>) -> Result<String, String> {
    if let Some(asked) = asked {
        if asked.starts_with("/dev/tty") {
            return Err(format!(
                "{asked} is a number the kernel hands out in plug-in order, so it can name \
                 another adapter next time. Use the adapter's name in {BY_ID}"
            ));
        }
        let asked = asked.strip_prefix(&format!("{BY_ID}/")).unwrap_or(asked);
        if let Some(exact) = names.iter().find(|n| *n == asked) {
            return Ok(exact.clone());
        }
        let matching: Vec<&String> = names.iter().filter(|n| n.contains(asked)).collect();
        return match matching.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!("no adapter in {BY_ID} matches {asked}")),
            _ => Err(format!(
                "{asked} matches several adapters: {}",
                matching
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    }
    match names {
        [one] => Ok(one.clone()),
        [] => Err(format!(
            "no serial adapter in {BY_ID}. Plug in the console adapter, the one with the \
             null-modem cable to the connector labeled COM4"
        )),
        _ => Err(format!(
            "there are several adapters; pick one with --adapter: {}",
            names.join(", ")
        )),
    }
}

/// The terminal program and its arguments, at 115200 8N1, which is how the
/// box's firmware sets up its console redirection, and what the loader uses.
/// tio 1.x, Ubuntu 22.04's, takes the log's name after --log; from 2.0 on,
/// --log only switches logging on and --log-file names it.
fn terminal_command(program: &str, tio_major: u32, device: &str, log: &str) -> Vec<String> {
    let mut args = vec![program.to_string(), "-b".into(), "115200".into()];
    match (program, tio_major) {
        ("picocom", _) => args.extend(["--logfile".into(), log.into()]),
        (_, 1) => args.extend(["--log".into(), log.into()]),
        _ => args.extend(["--log".into(), "--log-file".into(), log.into()]),
    }
    args.push(device.into());
    args
}

/// A date and time from seconds since 1970 (UTC), as YYYYMMDD-HHMMSS, for log
/// names. The date is from Howard Hinnant's days-to-civil algorithm.
fn timestamp(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

fn on_path(program: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// tio's major version, from `tio --version`, which prints "tio v1.32" or
/// "tio 2.7".
fn tio_major() -> u32 {
    let output = Command::new("tio").arg("--version").output();
    let text = output
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    text.split(|c: char| !c.is_ascii_digit())
        .find(|part| !part.is_empty())
        .and_then(|part| part.parse().ok())
        .unwrap_or(2)
}

fn console(mut args: Vec<String>) -> Result<ExitCode, ExitCode> {
    let asked = take(&mut args, "--adapter");
    let log = take(&mut args, "--log");
    if let Some(extra) = args.first() {
        return Err(usage_error(&format!("unexpected argument {extra}")));
    }
    let mut names: Vec<String> = fs::read_dir(BY_ID)
        .map(|dir| {
            dir.filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let name = pick_adapter(&names, asked.as_deref()).map_err(|reason| {
        eprintln!("xtask: {reason}");
        ExitCode::from(2)
    })?;
    let device = format!("{BY_ID}/{name}");

    let log = log.unwrap_or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        format!("console-{}.log", timestamp(now))
    });
    if Path::new(&log).exists() {
        eprintln!(
            "xtask: {log} exists, and the terminal would add to it. Give each boot a new \
             log, so scripts/inventory.sh reads one boot"
        );
        return Err(ExitCode::from(2));
    }

    // Opening the port shows whether this user may, before the terminal
    // program fails with a less helpful message. O_NONBLOCK (0o4000 on
    // Linux) so the open doesn't wait for a carrier.
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Err(err) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0o4000)
            .open(&device)
        {
            eprintln!("xtask: can't open {device}: {err}");
            if err.kind() == std::io::ErrorKind::PermissionDenied {
                eprintln!("{DIALOUT_HINT}");
            }
            return Err(ExitCode::FAILURE);
        }
    }

    let (program, quit) = if on_path("picocom") {
        ("picocom", "Ctrl-A then Ctrl-X")
    } else if on_path("tio") {
        ("tio", "Ctrl-T then q")
    } else {
        eprintln!("xtask: neither picocom nor tio is installed: sudo apt install picocom");
        return Err(ExitCode::FAILURE);
    };
    let major = if program == "tio" { tio_major() } else { 0 };
    let command = terminal_command(program, major, &device, &log);
    println!(
        "xtask: {} (logging to {log}; {quit} quits)",
        command.join(" ")
    );
    let status = Command::new(&command[0])
        .args(&command[1..])
        .status()
        .map_err(|err| {
            eprintln!("xtask: can't run {program}: {err}");
            ExitCode::FAILURE
        })?;
    if !status.success() {
        eprintln!("xtask: {program} failed. If it was refused the port: {DIALOUT_HINT}");
    }
    Ok(exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines as in /proc/self/mountinfo on an Ubuntu workstation with a stick
    /// plugged in.
    const MOUNTINFO: &str = "\
26 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro
30 26 259:1 / /boot/efi rw,relatime shared:3 - vfat /dev/nvme0n1p1 rw,fmask=0077,dmask=0077
41 26 0:35 / /tmp rw,nosuid,nodev shared:20 - tmpfs tmpfs rw
512 26 8:17 / /media/prometheus/ARGUS rw,nosuid,nodev,relatime shared:300 - vfat /dev/sdb1 rw,uid=1000
513 26 8:33 / /media/prometheus/My\\040Stick rw,nosuid,nodev,relatime shared:301 - vfat /dev/sdc1 rw
514 26 8:49 / /media/prometheus/BACKUP rw,nosuid,nodev,relatime shared:302 - ext4 /dev/sdd1 rw
515 26 8:65 / /media/prometheus/RO ro,nosuid,nodev,relatime shared:303 - vfat /dev/sde1 ro
516 26 259:1 / /mnt/esp rw,relatime shared:304 - vfat /dev/nvme0n1p1 rw
";

    fn target(point: &str) -> Result<String, String> {
        usb_target(&parse_mountinfo(MOUNTINFO), point)
    }

    #[test]
    fn a_vfat_stick_is_accepted() {
        assert_eq!(target("/media/prometheus/ARGUS"), Ok("/dev/sdb1".into()));
        assert_eq!(target("/media/prometheus/My Stick"), Ok("/dev/sdc1".into()));
    }

    #[test]
    fn anything_else_is_refused() {
        let refused = |point: &str, why: &str| {
            let reason = target(point).unwrap_err();
            assert!(reason.contains(why), "{point}: {reason}");
        };
        refused("/media/prometheus/BACKUP", "is ext4, not vfat");
        refused("/media/prometheus/RO", "read-only");
        refused("/media/prometheus/ARGUS/EFI", "isn't a mount point");
        refused("/media/prometheus", "isn't a mount point");
        refused("/tmp", "is tmpfs, not vfat");
        refused("/boot/efi", "own boot partition");
        refused("/efi", "own boot partition");
        refused("/mnt/esp", "same partition as /boot/efi");
    }

    #[test]
    fn the_last_mount_on_a_path_counts() {
        let text = format!(
            "{MOUNTINFO}517 512 7:0 / /media/prometheus/ARGUS rw - squashfs /dev/loop0 ro\n"
        );
        let reason = usb_target(&parse_mountinfo(&text), "/media/prometheus/ARGUS").unwrap_err();
        assert!(reason.contains("squashfs"), "{reason}");
    }

    #[test]
    fn escapes_are_undone() {
        assert_eq!(unescape("a\\040b\\011c\\134d"), "a b\tc\\d");
        assert_eq!(unescape("trailing\\"), "trailing\\");
        assert_eq!(unescape("bad\\9zz"), "bad\\9zz");
    }

    #[test]
    fn copying_writes_only_the_named_files_under_the_target() {
        let base = env::temp_dir().join(format!("xtask-usb-{}", std::process::id()));
        let from = base.join("esp");
        let to = base.join("stick");
        fs::create_dir_all(from.join("EFI/BOOT")).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(from.join("EFI/BOOT/BOOTX64.EFI"), b"loader").unwrap();
        fs::write(base.join("report.sh"), b"report").unwrap();
        let report = base.join("report.sh");
        let files: [(&str, &Path); 2] = [
            ("EFI/BOOT/BOOTX64.EFI", Path::new("EFI/BOOT/BOOTX64.EFI")),
            ("linux-report.sh", &report),
        ];
        copy_flushed(&from, &to, &files).unwrap();
        assert_eq!(
            fs::read(to.join("EFI/BOOT/BOOTX64.EFI")).unwrap(),
            b"loader"
        );
        assert_eq!(fs::read(to.join("linux-report.sh")).unwrap(), b"report");
        let mut found: Vec<_> = fs::read_dir(&to)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        found.sort();
        assert_eq!(found, ["EFI", "linux-report.sh"]);
        fs::remove_dir_all(&base).unwrap();
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn netboot_stages_the_optimized_hardware_image_by_default() {
        let hardware = |root: Option<&str>| Netboot {
            image: Image::Hardware,
            release: true,
            root: root.map(PathBuf::from),
        };
        assert_eq!(parse_netboot(&[]), Ok(hardware(None)));
        assert_eq!(parse_netboot(&words("--release")), Ok(hardware(None)));
        assert_eq!(
            parse_netboot(&words("--root /srv/governor/esp")),
            Ok(hardware(Some("/srv/governor/esp")))
        );
        assert_eq!(
            parse_netboot(&words("--qemu")),
            Ok(Netboot {
                image: Image::Qemu,
                release: false,
                root: None
            })
        );
        assert_eq!(
            parse_netboot(&words("--release --qemu --root here")),
            Ok(Netboot {
                image: Image::Qemu,
                release: true,
                root: Some(PathBuf::from("here"))
            })
        );
    }

    #[test]
    fn netboot_refuses_what_it_doesnt_know() {
        assert!(parse_netboot(&words("--root")).is_err());
        assert!(parse_netboot(&words("--root a --root b")).is_err());
        assert!(parse_netboot(&words("--tcg")).is_err());
        assert!(parse_netboot(&words("/srv/governor/esp")).is_err());
    }

    #[test]
    fn staging_replaces_only_the_loader_and_leaves_it_readable() {
        use std::os::unix::fs::PermissionsExt;

        let base = env::temp_dir().join(format!("xtask-netboot-{}", std::process::id()));
        let esp = base.join("esp");
        let root = base.join("root");
        fs::create_dir_all(esp.join("EFI/BOOT")).unwrap();
        fs::create_dir_all(root.join("EFI/BOOT")).unwrap();
        fs::write(esp.join(LOADER_ESP_PATH), b"new loader").unwrap();
        fs::set_permissions(esp.join(LOADER_ESP_PATH), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(root.join(LOADER_ESP_PATH), b"old loader").unwrap();
        fs::write(root.join("other"), b"left alone").unwrap();

        let staged = stage(&esp, &root).unwrap();
        assert_eq!(staged, root.join(LOADER_ESP_PATH));
        assert_eq!(fs::read(&staged).unwrap(), b"new loader");
        let mode = fs::metadata(&staged).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        assert_eq!(fs::read(root.join("other")).unwrap(), b"left alone");
        let names: Vec<_> = fs::read_dir(root.join("EFI/BOOT"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["BOOTX64.EFI"], "no temporary file is left");

        assert!(stage(&esp, &base.join("missing")).is_err());
        fs::remove_dir_all(&esp).unwrap();
        assert!(stage(&esp, &root).is_err());
        let names: Vec<_> = fs::read_dir(root.join("EFI/BOOT"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            ["BOOTX64.EFI"],
            "a failed copy leaves nothing behind"
        );
        assert_eq!(fs::read(&staged).unwrap(), b"new loader");
        fs::remove_dir_all(&base).unwrap();
    }

    const FTDI: &str = "usb-FTDI_FT232R_USB_UART_A10K1234-if00-port0";
    const PL2303: &str = "usb-Prolific_Technology_Inc._USB-Serial_Controller-if00-port0";

    #[test]
    fn the_only_adapter_is_picked() {
        assert_eq!(pick_adapter(&[FTDI.into()], None), Ok(FTDI.into()));
    }

    #[test]
    fn several_adapters_need_a_name() {
        let names = [FTDI.to_string(), PL2303.to_string()];
        assert!(
            pick_adapter(&names, None)
                .unwrap_err()
                .contains("--adapter")
        );
        assert_eq!(pick_adapter(&names, Some("FTDI")), Ok(FTDI.into()));
        assert_eq!(
            pick_adapter(&names, Some(&format!("{BY_ID}/{PL2303}"))),
            Ok(PL2303.into())
        );
        assert!(
            pick_adapter(&names, Some("usb-"))
                .unwrap_err()
                .contains("several")
        );
        assert!(
            pick_adapter(&names, Some("CH340"))
                .unwrap_err()
                .contains("no adapter")
        );
    }

    #[test]
    fn a_tty_number_is_refused() {
        for path in ["/dev/ttyUSB0", "/dev/ttyACM1"] {
            let reason = pick_adapter(&[FTDI.into()], Some(path)).unwrap_err();
            assert!(reason.contains(BY_ID), "{reason}");
            assert!(reason.contains("plug-in order"), "{reason}");
        }
    }

    #[test]
    fn no_adapter_says_which_to_plug_in() {
        assert!(pick_adapter(&[], None).unwrap_err().contains("COM4"));
    }

    #[test]
    fn terminal_command_lines() {
        let device = format!("{BY_ID}/{FTDI}");
        assert_eq!(
            terminal_command("picocom", 0, &device, "a.log"),
            [
                "picocom",
                "-b",
                "115200",
                "--logfile",
                "a.log",
                device.as_str()
            ]
        );
        assert_eq!(
            terminal_command("tio", 1, &device, "a.log"),
            ["tio", "-b", "115200", "--log", "a.log", device.as_str()]
        );
        assert_eq!(
            terminal_command("tio", 2, &device, "a.log"),
            [
                "tio",
                "-b",
                "115200",
                "--log",
                "--log-file",
                "a.log",
                device.as_str()
            ]
        );
    }

    #[test]
    fn timestamps() {
        assert_eq!(timestamp(0), "19700101-000000");
        assert_eq!(timestamp(951_782_400), "20000229-000000");
        assert_eq!(timestamp(1_796_597_999), "20261206-225959");
    }
}
