//! governor_fleet: the update server, and the commands that make and change
//! the repository it serves. Which machine runs which command is the point:
//! `keys`, `init`, `bundle` and `release` belong on the build machine, which
//! holds the root and targets keys; `publish`, `stage`, `promote` and `serve`
//! on the update server, which holds only the snapshot, timestamp and rollout
//! keys. On the bench both are the workstation.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use governor_fleet::repository::{self, Lives, Repository, expires, load_key, replace};
use governor_fleet::rollout::{self, Manifest};
use governor_fleet::server::{self, Server};
use governor_updater::bundle::Manifest as BundleManifest;
use governor_updater::keys::{SigningKey, hex, sha256_hex};
use governor_updater::metadata::{Rollout, Targets, sign};
use governor_updater::{pack, repo};
use tracing::{info, warn};

const USAGE: &str = "usage: governor_fleet COMMAND [OPTIONS]

On the build machine:
  keys DIR
      make the five keys (root, targets, snapshot, timestamp, rollout) in DIR,
      readable by you only; DIR must hold none yet
  init --repo DIR --keys DIR --manifest FILE
      a new repository: root version 1, no bundles, the manifest's rings with
      no versions; metadata/1.root.json is the root each site ships with
  bundle --part PART --version V --security-version N [--reads L,L] [--writes L]
         [--exec NAME,NAME] --out FILE NAME=PATH...
      packs the files given (each its name in the bundle and the file to read)
      into a bundle; --exec marks files executable
  release --repo DIR --keys DIR [BUNDLE...]
      copies each bundle into the repository and signs a new targets list
      with them (with none, re-signs the list as it is, to renew it)

On the update server:
  publish --repo DIR --keys DIR
      a new snapshot and timestamp, naming the newest targets and rollout
  stage --repo DIR --keys DIR --manifest FILE --part PART --version V
      gives the release to the first ring, then publishes
  promote --repo DIR --keys DIR --manifest FILE --part PART --version V
      gives it to the next ring, if every site of the ring before has
      reported it confirmed, then publishes
  revocations --repo DIR --keys DIR --krl FILE
      publishes an SSH key revocation list (governor_access revoke makes
      one) in the rollout, for every site's sshd, then publishes
  serve --repo DIR --listen ADDRESS --cert FILE --key FILE [--client-ca FILE]
        [--keys DIR] [--no-refresh] [--rate BYTES_PER_SECOND]
      serves the repository over HTTPS and takes the sites' reports; with
      --keys, re-signs the timestamp, snapshot and rollout before they expire

  --timestamp-life S  with publish, stage, promote, revocations or serve: how long a new
      timestamp is good for (default 86400)";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next().filter(|c| c != "--help" && c != "-h") else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };
    let args: Vec<String> = args.collect();
    let result = match command.as_str() {
        "keys" => keys(&args),
        "init" => init(&args),
        "bundle" => bundle(&args),
        "release" => release(&args),
        "publish" => publish(&args),
        "stage" => change_rollout(&args, false),
        "promote" => change_rollout(&args, true),
        "revocations" => revocations(&args),
        "serve" => serve(&args).await,
        other => Err(format!("unknown command {other}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("governor_fleet {command}: {message}");
            ExitCode::FAILURE
        }
    }
}

/// `--flag value` pairs, and whatever else is on the line, in order.
struct Args {
    flags: BTreeMap<String, String>,
    switches: Vec<String>,
    rest: Vec<String>,
}

const SWITCHES: [&str; 1] = ["--no-refresh"];

fn parse(args: &[String]) -> Result<Args, String> {
    let mut flags = BTreeMap::new();
    let mut switches = Vec::new();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if SWITCHES.contains(&arg.as_str()) {
            switches.push(arg.clone());
        } else if arg.starts_with("--") {
            let value = args
                .get(i + 1)
                .ok_or_else(|| format!("{arg} needs a value"))?;
            if flags.insert(arg.clone(), value.clone()).is_some() {
                return Err(format!("{arg} given twice"));
            }
            i += 1;
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }
    Ok(Args {
        flags,
        switches,
        rest,
    })
}

impl Args {
    fn get(&self, flag: &str) -> Result<&str, String> {
        self.flags
            .get(flag)
            .map(String::as_str)
            .ok_or_else(|| format!("{flag} is required"))
    }

    fn path(&self, flag: &str) -> Result<PathBuf, String> {
        self.get(flag).map(PathBuf::from)
    }

    fn number(&self, flag: &str) -> Result<Option<u64>, String> {
        self.flags
            .get(flag)
            .map(|v| {
                v.parse()
                    .map_err(|_| format!("{flag}: {v} isn't a whole number"))
            })
            .transpose()
    }

    /// Fails on any flag not in `known`, so a typo isn't silently ignored.
    fn only(&self, known: &[&str]) -> Result<(), String> {
        match self.flags.keys().find(|f| !known.contains(&f.as_str())) {
            Some(flag) => Err(format!("unknown option {flag}")),
            None => Ok(()),
        }
    }

    fn lives(&self) -> Result<Lives, String> {
        let mut lives = Lives::DEFAULT;
        if let Some(s) = self.number("--timestamp-life")? {
            lives.timestamp = s.max(1) as i64;
        }
        Ok(lives)
    }
}

fn now() -> i64 {
    (governor_updater::service::now_ms() / 1000) as i64
}

fn io(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn keys(args: &[String]) -> Result<(), String> {
    let [dir] = args else {
        return Err("give the directory to make the keys in".into());
    };
    let dir = Path::new(dir);
    repository::generate_keys(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for role in repository::ROLES {
        let key = load_key(dir, role)?;
        println!("{role:9} {}", key.public().id());
    }
    Ok(())
}

fn read_manifest(path: &Path) -> Result<Manifest, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    manifest
        .check()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(manifest)
}

fn init(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&["--repo", "--keys", "--manifest"])?;
    let dir = args.path("--repo")?;
    let keys = args.path("--keys")?;
    let manifest = read_manifest(&args.path("--manifest")?)?;
    let [root, targets, snapshot, timestamp, rollout] =
        repository::ROLES.map(|role| load_key(&keys, role));
    let (root, targets, snapshot, timestamp, rollout) =
        (root?, targets?, snapshot?, timestamp?, rollout?);
    let repository = Repository::create(&dir).map_err(io)?;
    let lives = Lives::DEFAULT;
    let now = now();
    let root_meta = repo::root(
        1,
        &expires(now, lives.root),
        &repo::RoleKeys {
            root: &[root.public()],
            root_threshold: 1,
            targets: &[targets.public()],
            snapshot: &[snapshot.public()],
            timestamp: &[timestamp.public()],
        },
    );
    repository
        .write("root", 1, &sign(&root_meta, &[&root]))
        .map_err(io)?;
    let list = repo::targets(
        1,
        &expires(now, lives.targets),
        BTreeMap::new(),
        &[rollout.public()],
    );
    repository
        .write("targets", 1, &sign(&list, &[&targets]))
        .map_err(io)?;
    let rings = rollout::apply(&manifest, &[]);
    let plan = repo::rollout(1, &expires(now, lives.rollout), rings, None);
    repository
        .write("rollout", 1, &sign(&plan, &[&rollout]))
        .map_err(io)?;
    repository
        .publish(&snapshot, &timestamp, &lives, now)
        .map_err(io)?;
    println!("{}", repository.metadata().join("1.root.json").display());
    Ok(())
}

fn bundle(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&[
        "--part",
        "--version",
        "--security-version",
        "--reads",
        "--writes",
        "--exec",
        "--out",
    ])?;
    let layouts = |text: &str| -> Result<Vec<u32>, String> {
        text.split(',')
            .map(|l| {
                l.trim()
                    .parse()
                    .map_err(|_| format!("{l} isn't a layout number"))
            })
            .collect()
    };
    let head = BundleManifest {
        part: args.get("--part")?.into(),
        version: args.get("--version")?.into(),
        security_version: args
            .number("--security-version")?
            .ok_or("--security-version is required")?,
        reads_layouts: args
            .flags
            .get("--reads")
            .map(|r| layouts(r))
            .transpose()?
            .unwrap_or_default(),
        writes_layout: args.number("--writes")?.map(|w| w as u32),
        files: Vec::new(),
    };
    let mut files = Vec::new();
    for item in &args.rest {
        let (name, path) = item
            .split_once('=')
            .ok_or_else(|| format!("{item}: give each file as NAME=PATH"))?;
        files.push((name, Path::new(path)));
    }
    if files.is_empty() {
        return Err("no files to pack".into());
    }
    let exec: Vec<&str> = args
        .flags
        .get("--exec")
        .map(|e| e.split(',').collect())
        .unwrap_or_default();
    let out = args.path("--out")?;
    let manifest =
        pack::pack(&out, head, &files, &exec).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{} {} {} ({} files)",
        out.display(),
        manifest.part,
        manifest.version,
        manifest.files.len()
    );
    Ok(())
}

fn release(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&["--repo", "--keys"])?;
    let repository = Repository::open(&args.path("--repo")?).map_err(io)?;
    let key = load_key(&args.path("--keys")?, "targets")?;
    let latest = repository.latest("targets").map_err(io)?;
    let mut list: Targets = repository.signed("targets", latest).map_err(io)?;
    for path in &args.rest {
        let path = Path::new(path);
        let manifest = pack::manifest(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = format!("{}-{}.tar.gz", manifest.part, manifest.version);
        let (length, sha256) = hash_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Some(listed) = list.targets.get(&name)
            && listed.hashes.sha256 != sha256
        {
            return Err(format!("{name} is listed already, with other contents"));
        }
        if list.targets.iter().any(|(n, t)| {
            n != &name && t.custom.part == manifest.part && t.custom.version == manifest.version
        }) {
            return Err(format!(
                "{} {} is listed already",
                manifest.part, manifest.version
            ));
        }
        let destination = repository.targets().join(&name);
        let temporary = destination.with_extension("next");
        std::fs::copy(path, &temporary).map_err(io)?;
        std::fs::File::open(&temporary)
            .and_then(|f| f.sync_all())
            .map_err(io)?;
        std::fs::rename(&temporary, &destination).map_err(io)?;
        let mut file = repo::target_file(
            &[],
            &manifest.part,
            &manifest.version,
            manifest.security_version,
        );
        file.length = length;
        file.hashes.sha256 = sha256;
        list.targets.insert(name.clone(), file);
        info!(%name, security_version = manifest.security_version, "listed");
    }
    list.version = latest + 1;
    list.expires = expires(now(), Lives::DEFAULT.targets);
    repository
        .write("targets", list.version, &sign(&list, &[&key]))
        .map_err(io)?;
    println!(
        "targets version {}, {} bundles",
        list.version,
        list.targets.len()
    );
    Ok(())
}

struct Online {
    snapshot: SigningKey,
    timestamp: SigningKey,
}

fn online(keys: &Path) -> Result<Online, String> {
    Ok(Online {
        snapshot: load_key(keys, "snapshot")?,
        timestamp: load_key(keys, "timestamp")?,
    })
}

fn publish(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&["--repo", "--keys", "--timestamp-life"])?;
    let repository = Repository::open(&args.path("--repo")?).map_err(io)?;
    let keys = online(&args.path("--keys")?)?;
    let version = repository
        .publish(&keys.snapshot, &keys.timestamp, &args.lives()?, now())
        .map_err(io)?;
    println!("snapshot version {version}");
    Ok(())
}

fn change_rollout(args: &[String], promote: bool) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&[
        "--repo",
        "--keys",
        "--manifest",
        "--part",
        "--version",
        "--timestamp-life",
    ])?;
    let repository = Repository::open(&args.path("--repo")?).map_err(io)?;
    let keys_dir = args.path("--keys")?;
    let key = load_key(&keys_dir, "rollout")?;
    let keys = online(&keys_dir)?;
    let manifest = read_manifest(&args.path("--manifest")?)?;
    let (part, version) = (args.get("--part")?, args.get("--version")?);
    let list: Targets = repository
        .signed("targets", repository.latest("targets").map_err(io)?)
        .map_err(io)?;
    if governor_updater::metadata::find(&list, part, version).is_none() {
        return Err(format!("{part} {version} isn't a released bundle"));
    }
    let latest = repository.latest("rollout").map_err(io)?;
    let current: Rollout = repository.signed("rollout", latest).map_err(io)?;
    let rings = rollout::apply(&manifest, &current.rings);
    let (rings, ring) = if promote {
        let reports = match std::fs::read_to_string(repository.reports()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.to_string()),
        };
        let confirmed = rollout::confirmed(&reports, part, version);
        rollout::promote(&rings, part, version, &confirmed).map_err(|held| held.to_string())?
    } else {
        let first = rings[0].name.clone();
        (rollout::stage(&rings, part, version), first)
    };
    let now = now();
    let plan = rollout::next(&current, &expires(now, Lives::DEFAULT.rollout), rings);
    repository
        .write("rollout", latest + 1, &sign(&plan, &[&key]))
        .map_err(io)?;
    repository
        .publish(&keys.snapshot, &keys.timestamp, &args.lives()?, now)
        .map_err(io)?;
    println!(
        "{part} {version} goes to ring {ring} (rollout version {})",
        latest + 1
    );
    Ok(())
}

/// The magic every OpenSSH key revocation list starts with (PROTOCOL.krl).
const KRL_MAGIC: &[u8] = b"SSHKRL\n\0";

fn revocations(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&["--repo", "--keys", "--krl", "--timestamp-life"])?;
    let repository = Repository::open(&args.path("--repo")?).map_err(io)?;
    let keys_dir = args.path("--keys")?;
    let key = load_key(&keys_dir, "rollout")?;
    let keys = online(&keys_dir)?;
    let krl = args.path("--krl")?;
    let bytes = std::fs::read(&krl).map_err(|e| format!("{}: {e}", krl.display()))?;
    if !bytes.starts_with(KRL_MAGIC) {
        return Err(format!(
            "{} isn't an OpenSSH key revocation list",
            krl.display()
        ));
    }
    if bytes.len() as u64 > governor_updater::metadata::REVOCATIONS_LIMIT {
        return Err(format!("{} is larger than a site fetches", krl.display()));
    }
    // Named by its hash, so a site never fetches one list under another's
    // name, and a list already published keeps its file.
    let name = format!("revoked-{}.krl", &sha256_hex(&bytes)[..16]);
    replace(&repository.targets().join(&name), &bytes).map_err(io)?;
    let latest = repository.latest("rollout").map_err(io)?;
    let current: Rollout = repository.signed("rollout", latest).map_err(io)?;
    let now = now();
    let plan = rollout::revoking(
        &current,
        &expires(now, Lives::DEFAULT.rollout),
        repo::revocations(&name, &bytes),
    );
    repository
        .write("rollout", latest + 1, &sign(&plan, &[&key]))
        .map_err(io)?;
    repository
        .publish(&keys.snapshot, &keys.timestamp, &args.lives()?, now)
        .map_err(io)?;
    println!(
        "{name} ({} bytes) goes to every site (rollout version {})",
        bytes.len(),
        latest + 1
    );
    Ok(())
}

async fn serve(args: &[String]) -> Result<(), String> {
    let args = parse(args)?;
    args.only(&[
        "--repo",
        "--listen",
        "--cert",
        "--key",
        "--client-ca",
        "--keys",
        "--rate",
        "--timestamp-life",
    ])?;
    let dir = args.path("--repo")?;
    let repository = Repository::open(&dir).map_err(io)?;
    let tls = server::tls(
        &args.path("--cert")?,
        &args.path("--key")?,
        args.flags.get("--client-ca").map(Path::new),
    )?;
    let listen = args.get("--listen")?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("{listen}: {e}"))?;
    let lives = args.lives()?;
    let refresh = !args.switches.iter().any(|s| s == "--no-refresh");
    if refresh && let Some(keys) = args.flags.get("--keys") {
        let keys = Path::new(keys);
        let online = online(keys)?;
        let rollout = load_key(keys, "rollout")?;
        tokio::spawn(async move {
            loop {
                if let Err(e) = renew(&repository, &online, &rollout, &lives) {
                    warn!("renewing the metadata: {e}");
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }
    let server = Arc::new(Server {
        repository: dir,
        rate: args.number("--rate")?.filter(|&r| r > 0),
        reports: tokio::sync::Mutex::new(()),
    });
    info!(%listen, refresh, "serving");
    server::serve(server, listener, tls).await.map_err(io)
}

/// Re-signs what is past half its life: the rollout (and with it a new
/// snapshot), or the timestamp alone.
fn renew(
    repository: &Repository,
    keys: &Online,
    rollout: &SigningKey,
    lives: &Lives,
) -> Result<(), String> {
    let now = now();
    let remaining = repository.remaining(now).map_err(io)?;
    let left = |role: &str| {
        remaining
            .iter()
            .find(|(r, _)| *r == role)
            .map_or(0, |(_, s)| *s)
    };
    if left("rollout") < lives.rollout / 2 || left("snapshot") < lives.snapshot / 2 {
        let latest = repository.latest("rollout").map_err(io)?;
        let current: Rollout = repository.signed("rollout", latest).map_err(io)?;
        let plan = rollout::next(
            &current,
            &expires(now, lives.rollout),
            current.rings.clone(),
        );
        repository
            .write("rollout", latest + 1, &sign(&plan, &[rollout]))
            .map_err(io)?;
        repository
            .publish(&keys.snapshot, &keys.timestamp, lives, now)
            .map_err(io)?;
        info!(rollout = latest + 1, "renewed the rollout and snapshot");
    } else if left("timestamp") < lives.timestamp / 2 {
        repository
            .refresh_timestamp(&keys.timestamp, lives, now)
            .map_err(io)?;
        info!("renewed the timestamp");
    }
    Ok(())
}

/// A bundle's length and SHA-256, read in pieces so a large bundle isn't held
/// in memory.
fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = governor_updater::keys::Sha256::new();
    let mut length = 0u64;
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        length += n as u64;
        hasher.update(&chunk[..n]);
    }
    Ok((length, hex(&hasher.finish())))
}
