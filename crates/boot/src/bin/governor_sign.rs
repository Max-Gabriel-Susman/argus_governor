//! governor_sign: the node release key, and kernels signed with it, on the
//! build machine (docs/signed-boot.md).
//!
//!     governor_sign key DIR
//!         makes DIR/node-release.key (the secret key's seed, mode 600) and
//!         DIR/node-release.pub, both as hex. DIR must exist, and neither
//!         file may: a key is never overwritten.
//!     governor_sign sign --key FILE --kernel ELF --version V
//!                        --security-version N --out FILE
//!         writes the kernel's detached signature.
//!     governor_sign verify --public FILE --kernel ELF --signature FILE
//!         checks one, and prints the version and security version.
//!
//! The secret key stays on the build machine. Nothing here sends it
//! anywhere, and test keys are made by tests, in temporary directories.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;

use governor_boot::signature::{self, Manifest};

const USAGE: &str = "\
usage: governor_sign key DIR
       governor_sign sign --key FILE --kernel ELF --version V --security-version N --out FILE
       governor_sign verify --public FILE --kernel ELF --signature FILE
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("key") if args.len() == 2 => key(Path::new(&args[1])),
        Some("sign") => sign(&args[1..]),
        Some("verify") => verify(&args[1..]),
        _ => Err(format!("unexpected arguments\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("governor_sign: {why}");
            ExitCode::FAILURE
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 32 bytes from a file holding 64 hex digits and an optional newline.
fn read_hex32(path: &str) -> Result<[u8; 32], String> {
    let text = fs::read_to_string(path).map_err(|e| format!("can't read {path}: {e}"))?;
    let text = text.trim_end_matches('\n');
    let bad = || format!("{path} doesn't hold 64 hex digits");
    if text.len() != 64 {
        return Err(bad());
    }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(text.get(2 * i..2 * i + 2).ok_or_else(bad)?, 16)
            .map_err(|_| bad())?;
    }
    Ok(out)
}

fn write_new(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|e| format!("can't create {}: {e}", path.display()))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("can't write {}: {e}", path.display()))
}

fn key(dir: &Path) -> Result<(), String> {
    let mut seed = [0; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut seed))
        .map_err(|e| format!("can't read /dev/urandom: {e}"))?;
    let public = signature::public_key(&seed);
    let secret_path = dir.join("node-release.key");
    let public_path = dir.join("node-release.pub");
    if public_path.exists() {
        return Err(format!("{} already exists", public_path.display()));
    }
    write_new(&secret_path, &format!("{}\n", hex(&seed)), 0o600)?;
    write_new(&public_path, &format!("{}\n", hex(&public)), 0o644)?;
    println!(
        "governor_sign: made {} (secret: keep it off every networked machine but the build machine) and {}",
        secret_path.display(),
        public_path.display()
    );
    println!("public key {}", hex(&public));
    Ok(())
}

/// The value after `flag`, once.
fn flag<'a>(args: &'a [String], name: &str) -> Result<&'a str, String> {
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if found.is_some() {
                return Err(format!("{name} given twice"));
            }
            found = Some(
                args.get(i + 1)
                    .ok_or_else(|| format!("{name} needs a value"))?
                    .as_str(),
            );
            i += 2;
        } else if args[i].starts_with("--") {
            i += 2;
        } else {
            return Err(format!("unexpected argument {}\n\n{USAGE}", args[i]));
        }
    }
    found.ok_or_else(|| format!("{name} is needed\n\n{USAGE}"))
}

fn only(args: &[String], known: &[&str]) -> Result<(), String> {
    for a in args.iter().step_by(2) {
        if !known.contains(&a.as_str()) {
            return Err(format!("unexpected argument {a}\n\n{USAGE}"));
        }
    }
    Ok(())
}

fn sign(args: &[String]) -> Result<(), String> {
    only(
        args,
        &[
            "--key",
            "--kernel",
            "--version",
            "--security-version",
            "--out",
        ],
    )?;
    let seed = read_hex32(flag(args, "--key")?)?;
    let kernel_path = flag(args, "--kernel")?;
    let kernel = fs::read(kernel_path).map_err(|e| format!("can't read {kernel_path}: {e}"))?;
    let version = flag(args, "--version")?;
    let sv: u32 = flag(args, "--security-version")?
        .parse()
        .map_err(|_| "--security-version takes a whole number".to_string())?;
    let manifest = Manifest::new(version, sv, kernel.len() as u64).ok_or_else(|| {
        format!(
            "the version must be 1 to {} bytes of text",
            signature::VERSION_LEN
        )
    })?;
    let file = signature::sign(&seed, &manifest, &kernel).ok_or("the kernel changed while read")?;
    let out = flag(args, "--out")?;
    // A new file renamed into place, so a reader never sees half of one.
    let tmp = format!("{out}.tmp");
    fs::write(&tmp, file)
        .and_then(|()| fs::rename(&tmp, out))
        .map_err(|e| format!("can't write {out}: {e}"))?;
    println!(
        "governor_sign: signed {kernel_path} as version {version}, security version {sv}, by {}",
        hex(&signature::public_key(&seed))
    );
    Ok(())
}

fn verify(args: &[String]) -> Result<(), String> {
    only(args, &["--public", "--kernel", "--signature"])?;
    let public = read_hex32(flag(args, "--public")?)?;
    let kernel_path = flag(args, "--kernel")?;
    let kernel = fs::read(kernel_path).map_err(|e| format!("can't read {kernel_path}: {e}"))?;
    let sig_path = flag(args, "--signature")?;
    let file = fs::read(sig_path).map_err(|e| format!("can't read {sig_path}: {e}"))?;
    let m =
        signature::verify(&public, &file, &kernel).map_err(|r| format!("{kernel_path}: {r}"))?;
    println!(
        "{kernel_path}: signed, version {}, security version {}",
        m.version(),
        m.security_version
    );
    Ok(())
}
