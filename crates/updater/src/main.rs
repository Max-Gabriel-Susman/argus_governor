//! governor_updater: the site's updater. It looks for updates on the fleet's
//! update server, checks them against TUF metadata, installs the gateway into
//! its inactive slot, switches it in, runs it on trial and rolls it back if
//! the trial fails; and it moves the host OS to a new archive snapshot when
//! the rollout says so. docs/ota.md is the design.
//!
//!     governor_updater --server https://HOST:PORT --ca FILE
//!         [--cert FILE (--key FILE | --key-command COMMAND)]
//!         --site NAME --root FILE --state DIR --slots DIR --health FILE
//!         (--systemd UNIT | --run PROGRAM [ARGS...])

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_updater::bundle;
use governor_updater::check::{check, report_path, target_path};
use governor_updater::http::{Client, Key, Ranged};
use governor_updater::keys::{hex, sha256_hex};
use governor_updater::machine::{
    Action, Config, GATEWAY, HOST_OS, Input, Outcome, State, Window, step,
};
use governor_updater::metadata::{Revocations, Trust, assigned};
use governor_updater::pack;
use governor_updater::service::{Backend, Service};
use governor_updater::slots::Slots;
use governor_updater::store::{Saved, Store};
use ring::digest::{Context, SHA256};
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{info, warn};

const USAGE: &str = "usage: governor_updater --server https://HOST:PORT --ca FILE
                        [--cert FILE (--key FILE | --key-command COMMAND)]
                        --site NAME --root FILE
                        --state DIR --slots DIR --health FILE
                        [--poll S] [--trial S] [--hold S] [--probe S] [--retry S]
                        [--window HH:MM-HH:MM] [--host-os-command PROGRAM]
                        [--revocations FILE]
                        (--systemd UNIT | --run PROGRAM [ARGS...])
  --server   the update server
  --ca       the certificate authority the server's certificate is checked
             against
  --cert, --key  the site's own certificate and key, if the server asks
  --key-command  instead of --key, a program and its arguments (split at
             spaces) that signs for the site's key: it reads what to sign on
             stdin and writes a DER ECDSA P-256 signature on stdout, as
             deploy/tpm-site-key.sh sign DIR does for a key the TPM holds
  --site     this site's name, as the rollout's rings list it
  --root     the root metadata the site was shipped with, trusted on the first
             start only; after that, the root in the state directory
  --state    the updater's own directory: its state and the download in
             progress
  --slots    the gateway's slots: DIR/a, DIR/b and the symlink DIR/current
  --health   the health file the gateway writes (its --health)
  --poll     seconds between checks while idle (default 900)
  --trial    seconds a new gateway has to become healthy (default 600)
  --hold     seconds it must then stay healthy (default 120)
  --probe    seconds between health readings on trial (default 5)
  --retry    seconds to wait after a failed download, before jitter (default 30)
  --window   when a new gateway may be switched in, in UTC (default any time)
  --host-os-command  the program that moves the host to an archive snapshot,
             given the snapshot's date (deploy/host-os-update.sh); without it,
             host OS bundles are refused
  --revocations  where to keep the SSH key revocation list the rollout names,
             for the gateway's sshd (its RevokedKeys); without it, the list
             isn't fetched
  --systemd  run the gateway as this systemd unit, the way a site does
  --run      run the gateway as a child process, the way the update drill
             does: PROGRAM and its arguments, the rest of the command line";

struct Options {
    server: String,
    ca: PathBuf,
    identity: Option<(PathBuf, Key)>,
    site: String,
    root: PathBuf,
    state: PathBuf,
    slots: PathBuf,
    health: PathBuf,
    config: Config,
    host_os_command: Option<PathBuf>,
    revocations: Option<PathBuf>,
    backend: Backend,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut server = None;
    let mut ca = None;
    let mut cert = None;
    let mut key = None;
    let mut site = None;
    let mut root = None;
    let mut state = None;
    let mut slots = None;
    let mut health = None;
    let mut config = Config::DEFAULT;
    let mut host_os_command = None;
    let mut revocations = None;
    let mut backend = None;
    while let Some(flag) = args.next() {
        if flag == "--help" || flag == "-h" {
            return Ok(None);
        }
        if flag == "--run" {
            let program = args.next().ok_or("--run needs a program")?;
            backend = Some(Backend::Process {
                program: program.into(),
                args: args.by_ref().collect(),
            });
            break;
        }
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let seconds = |v: &str| {
            v.parse::<u64>()
                .ok()
                .filter(|&s| s > 0)
                .ok_or_else(|| format!("{flag}: {v} isn't a whole number of seconds above 0"))
        };
        match flag.as_str() {
            "--server" => server = Some(value),
            "--ca" => ca = Some(PathBuf::from(value)),
            "--cert" => cert = Some(PathBuf::from(value)),
            "--key" => key = Some(Key::File(PathBuf::from(value))),
            "--key-command" => {
                key = Some(Key::Command(
                    value.split_whitespace().map(String::from).collect(),
                ))
            }
            "--site" => site = Some(value),
            "--root" => root = Some(PathBuf::from(value)),
            "--state" => state = Some(PathBuf::from(value)),
            "--slots" => slots = Some(PathBuf::from(value)),
            "--health" => health = Some(PathBuf::from(value)),
            "--poll" => config.poll_s = seconds(&value)?,
            "--trial" => config.trial_deadline_s = seconds(&value)?,
            "--hold" => config.hold_s = seconds(&value)?,
            "--probe" => config.probe_s = seconds(&value)?,
            "--retry" => config.retry_s = seconds(&value)?,
            "--window" => config.window = Some(window(&value)?),
            "--host-os-command" => host_os_command = Some(PathBuf::from(value)),
            "--revocations" => revocations = Some(PathBuf::from(value)),
            "--systemd" => backend = Some(Backend::Systemd { unit: value }),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let need = |name: &str| format!("{name} is required");
    let identity = match (cert, key) {
        (Some(cert), Some(key)) => Some((cert, key)),
        (None, None) => None,
        _ => return Err("--cert goes with --key or --key-command".into()),
    };
    Ok(Some(Options {
        server: server.ok_or_else(|| need("--server"))?,
        ca: ca.ok_or_else(|| need("--ca"))?,
        identity,
        site: site.ok_or_else(|| need("--site"))?,
        root: root.ok_or_else(|| need("--root"))?,
        state: state.ok_or_else(|| need("--state"))?,
        slots: slots.ok_or_else(|| need("--slots"))?,
        health: health.ok_or_else(|| need("--health"))?,
        config,
        host_os_command,
        revocations,
        backend: backend.ok_or("--systemd or --run is required")?,
    }))
}

/// `HH:MM-HH:MM`, in UTC.
fn window(text: &str) -> Result<Window, String> {
    let minute = |t: &str| -> Option<u32> {
        let (h, m) = t.split_once(':')?;
        let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let (start, end) = text
        .split_once('-')
        .and_then(|(s, e)| Some((minute(s)?, minute(e)?)))
        .filter(|(s, e)| s != e)
        .ok_or_else(|| format!("--window: {text} isn't HH:MM-HH:MM"))?;
    Ok(Window { start, end })
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let options = match parse(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("governor_updater: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("governor_updater: {message}");
            ExitCode::FAILURE
        }
    }
}

struct Updater {
    client: Client,
    site: String,
    store: Store,
    slots: Slots,
    service: Service,
    host_os_command: Option<PathBuf>,
    revocations: Option<PathBuf>,
    saved: Saved,
}

async fn run(options: Options) -> Result<(), String> {
    let identity = options
        .identity
        .as_ref()
        .map(|(cert, key)| (cert.as_path(), key));
    let client = Client::new(&options.server, &options.ca, identity)?;
    let store =
        Store::new(&options.state).map_err(|e| format!("{}: {e}", options.state.display()))?;
    let slots =
        Slots::new(&options.slots).map_err(|e| format!("{}: {e}", options.slots.display()))?;
    let saved = match store.load().map_err(|e| e.to_string())? {
        Some(saved) => saved,
        None => first_start(&options.root, &slots)?,
    };
    let process = matches!(options.backend, Backend::Process { .. });
    let mut updater = Updater {
        client,
        site: options.site,
        store,
        slots,
        service: Service::new(options.backend, options.health),
        host_os_command: options.host_os_command,
        revocations: options.revocations,
        saved,
    };
    updater.save()?;
    info!(
        site = %updater.site,
        gateway = updater.saved.state.gateway.active.as_deref().unwrap_or("none"),
        floor = updater.saved.state.gateway.floor,
        root = updater.saved.trust.root.version,
        "updater started"
    );
    // Run as the drill runs it, the updater is the gateway's supervisor, so
    // it starts the release `current` names. Under systemd the unit is
    // already running.
    if process && updater.slots.current().is_some() {
        updater.service.start().await?;
    }
    let mut stop = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let config = options.config;
    updater.feed(&config, Input::Started).await?;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
        updater.service.supervise().await;
        updater.feed(&config, Input::Tick).await?;
    }
    info!("stopping");
    if process {
        updater.service.stop().await?;
    }
    Ok(())
}

/// The first start: trust the shipped root, and take what the slots hold as
/// confirmed, since the site was built with it.
fn first_start(root: &Path, slots: &Slots) -> Result<Saved, String> {
    let bytes = std::fs::read(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let trust = Trust::from_shipped(&bytes).map_err(|e| format!("{}: {e}", root.display()))?;
    let mut state = State::new();
    if let Some(slot) = slots.current() {
        state.slot = slot;
        if let Some(manifest) = slots.manifest(slot) {
            state.gateway.active = Some(manifest.version);
            state.gateway.floor = manifest.security_version;
        }
    }
    Ok(Saved { state, trust })
}

impl Updater {
    fn save(&self) -> Result<(), String> {
        self.store
            .save(&self.saved)
            .map_err(|e| format!("saving the state: {e}"))
    }

    /// Steps the rules with `input`, then carries out what they ask in order,
    /// stepping again with each result. The state is saved after each step,
    /// before its actions run.
    async fn feed(&mut self, config: &Config, input: Input) -> Result<(), String> {
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(input);
        while let Some(input) = queue.pop_front() {
            let actions = step(&mut self.saved.state, config, now(), input);
            self.save()?;
            for action in actions {
                if let Some(result) = self.act(action).await? {
                    queue.push_back(result);
                }
            }
        }
        Ok(())
    }

    async fn act(&mut self, action: Action) -> Result<Option<Input>, String> {
        Ok(match action {
            Action::Check => Some(self.check().await?),
            Action::Download { target } => {
                let partial = self.store.partial();
                let mut file = tokio::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&partial)
                    .await
                    .map_err(|e| format!("{}: {e}", partial.display()))?;
                let have = file.metadata().await.map_err(|e| e.to_string())?.len();
                if have > 0 {
                    info!(target = %target.name, from = have, of = target.length, "resuming the download");
                } else {
                    info!(target = %target.name, length = target.length, "downloading");
                }
                match self
                    .client
                    .get_range(&target_path(&target.name), &mut file, have, target.length)
                    .await
                {
                    Ok(Ranged::Have(n)) if n >= target.length => Some(Input::Downloaded),
                    Ok(Ranged::Have(n)) => {
                        warn!(have = n, of = target.length, "the download stopped short");
                        Some(Input::DownloadFailed { jitter_s: jitter() })
                    }
                    Ok(Ranged::NotFound) => {
                        warn!(target = %target.name, "the server has no such bundle");
                        Some(Input::DownloadFailed { jitter_s: jitter() })
                    }
                    Err(e) => {
                        warn!("the download failed: {e}");
                        Some(Input::DownloadFailed { jitter_s: jitter() })
                    }
                }
            }
            Action::Hash { .. } => {
                let (length, sha256) = hash(&self.store.partial()).await?;
                Some(Input::Hashed { length, sha256 })
            }
            Action::Discard => {
                self.store.discard_partial().map_err(|e| e.to_string())?;
                None
            }
            Action::Install { target, slot } => {
                let result = if target.part == GATEWAY {
                    self.install_gateway(&target, slot)
                } else if target.part == HOST_OS {
                    self.install_host_os(&target).await
                } else {
                    Err(format!("{}: not a part this updater installs", target.part))
                };
                Some(match result {
                    Ok(()) => {
                        info!(part = %target.part, version = %target.version, "installed");
                        Input::Installed
                    }
                    Err(why) => {
                        warn!(part = %target.part, version = %target.version, "not installed: {why}");
                        Input::InstallFailed { why }
                    }
                })
            }
            Action::Switch { slot } => {
                info!(slot = slot.name(), "switching the gateway");
                self.service.stop().await?;
                self.slots.point(slot).map_err(|e| e.to_string())?;
                self.service.start().await?;
                Some(Input::Switched)
            }
            Action::Probe => {
                let since_ms = match &self.saved.state.phase {
                    governor_updater::machine::Phase::Trial { since, .. } => (*since as u64) * 1000,
                    _ => u64::MAX,
                };
                let healthy = self.service.healthy(since_ms).await;
                let restarts = self.service.restarts().await;
                Some(Input::Health { healthy, restarts })
            }
            Action::RollBack { slot } => {
                warn!(slot = slot.name(), "rolling the gateway back");
                self.service.stop().await?;
                if self.slots.manifest(slot).is_some() {
                    self.slots.point(slot).map_err(|e| e.to_string())?;
                    self.service.start().await?;
                } else {
                    // Nothing confirmed to go back to: a first install's trial.
                    self.slots.unpoint().map_err(|e| e.to_string())?;
                }
                Some(Input::RolledBack)
            }
            Action::Report {
                part,
                version,
                outcome,
            } => {
                self.report(&part, &version, &outcome).await;
                None
            }
        })
    }

    async fn check(&mut self) -> Result<Input, String> {
        let roots = self.saved.trust.root.version;
        let mut trust = self.saved.trust.clone();
        let result = check(&self.client, &mut trust, now()).await;
        if trust.root.version != roots {
            info!(
                from = roots,
                to = trust.root.version,
                "rotated to a new root"
            );
        }
        // A new root is kept even when a later file failed.
        self.saved.trust.root = trust.root.clone();
        self.saved.trust.timestamp = trust.timestamp;
        self.saved.trust.snapshot = trust.snapshot;
        Ok(match result {
            Ok(fresh) => {
                self.saved.trust.accept(&fresh);
                self.save()?;
                if let (Some(path), Some(list)) = (&self.revocations, &fresh.rollout.revocations) {
                    // A list that can't be fetched now leaves the one in
                    // place, and is tried again at the next check.
                    if let Err(why) = self.fetch_revocations(path, list).await {
                        warn!("revocation list not installed: {why}");
                    }
                }
                let offers: Vec<_> = [GATEWAY, HOST_OS]
                    .into_iter()
                    .filter_map(|part| assigned(&self.site, part, &fresh))
                    .collect();
                Input::Checked { offers }
            }
            Err(why) => {
                self.save()?;
                warn!("metadata refused: {why}");
                Input::CheckFailed { why }
            }
        })
    }

    /// Installs the revocation list the rollout names at `path`, unless the
    /// file there is already that list. It's checked against the rollout's
    /// length and hash before it replaces anything.
    async fn fetch_revocations(&self, path: &Path, list: &Revocations) -> Result<(), String> {
        if std::fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == list.hashes.sha256) {
            return Ok(());
        }
        let response = self
            .client
            .get(&target_path(&list.name), list.length)
            .await?;
        if response.status != 200 {
            return Err(format!("{}: status {}", list.name, response.status));
        }
        if response.body.len() as u64 != list.length
            || sha256_hex(&response.body) != list.hashes.sha256
        {
            return Err(format!("{} isn't the list the rollout names", list.name));
        }
        replace_file(path, &response.body).map_err(|e| format!("{}: {e}", path.display()))?;
        info!(name = %list.name, length = list.length, "revocation list installed");
        Ok(())
    }

    fn install_gateway(
        &self,
        target: &governor_updater::metadata::Target,
        slot: governor_updater::machine::Slot,
    ) -> Result<(), String> {
        let active = self.slots.manifest(self.saved.state.slot);
        let dir = self.slots.clear(slot).map_err(|e| e.to_string())?;
        pack::unpack(&self.store.partial(), &dir, |manifest| {
            bundle::fit(manifest, target, active.as_ref()).map_err(|e| e.to_string())
        })
        .map(|_| ())
    }

    async fn install_host_os(
        &self,
        target: &governor_updater::metadata::Target,
    ) -> Result<(), String> {
        let command = self
            .host_os_command
            .as_ref()
            .ok_or("no --host-os-command to apply it with")?;
        let staging = self.store.staging().map_err(|e| e.to_string())?;
        pack::unpack(&self.store.partial(), &staging, |manifest| {
            bundle::fit(manifest, target, None).map_err(|e| e.to_string())
        })?;
        let stamp = std::fs::read_to_string(staging.join("snapshot.txt"))
            .map_err(|e| format!("snapshot.txt: {e}"))?;
        let stamp = stamp.trim();
        if stamp.len() != 16 || !stamp.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(format!(
                "snapshot.txt: {stamp:?} isn't a snapshot date like 20261201T000000Z"
            ));
        }
        info!(stamp, command = %command.display(), "moving the host to an archive snapshot");
        let status = tokio::process::Command::new(command)
            .arg(stamp)
            .status()
            .await
            .map_err(|e| format!("{}: {e}", command.display()))?;
        if !status.success() {
            return Err(format!("{} {stamp}: {status}", command.display()));
        }
        Ok(())
    }

    async fn report(&self, part: &str, version: &str, outcome: &Outcome) {
        #[derive(Serialize)]
        struct Report<'a> {
            site: &'a str,
            part: &'a str,
            version: &'a str,
            #[serde(flatten)]
            outcome: &'a Outcome,
            gateway: Option<&'a str>,
            host_os: Option<&'a str>,
            time: i64,
        }
        let state = &self.saved.state;
        let report = Report {
            site: &self.site,
            part,
            version,
            outcome,
            gateway: state.gateway.active.as_deref(),
            host_os: state.host_os.active.as_deref(),
            time: now(),
        };
        let body = serde_json::to_vec(&report).expect("a report is plain JSON");
        info!(part, version, report = %String::from_utf8_lossy(&body), "reporting");
        match self.client.post_json(&report_path(&self.site), &body).await {
            Ok(r) if (200..300).contains(&r.status) => {}
            Ok(r) => warn!(status = r.status, "the report wasn't taken"),
            Err(e) => warn!("the report couldn't be sent: {e}"),
        }
    }
}

/// A random wait of up to 15 s, so sites that lost the server together don't
/// all come back in the same second.
fn jitter() -> u64 {
    let mut bytes = [0u8; 8];
    match getrandom::fill(&mut bytes) {
        Ok(()) => u64::from_le_bytes(bytes) % 16,
        Err(_) => 7,
    }
}

async fn hash(path: &Path) -> Result<(u64, String), String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut context = Context::new(&SHA256);
    let mut length = 0u64;
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        length += n as u64;
        context.update(&chunk[..n]);
    }
    Ok((length, hex(context.finish().as_ref())))
}

/// Writes `bytes` to `path` whole or not at all: a temporary file beside
/// it, synced, renamed over it, and the directory synced. sshd reads the
/// list at each login, so it never sees half of one.
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temporary = path.with_extension("next");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> impl Iterator<Item = String> {
        line.split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    const BASE: &str = "--server https://localhost:8443 --ca ca.crt --site s --root 1.root.json \
                        --state st --slots sl --health h";

    #[test]
    fn run_takes_the_rest_of_the_line() {
        let options = parse(args(&format!("{BASE} --run gw --site x --health y")))
            .unwrap()
            .unwrap();
        let Backend::Process { program, args } = options.backend else {
            panic!("not a process");
        };
        assert_eq!(program, PathBuf::from("gw"));
        assert_eq!(args, ["--site", "x", "--health", "y"]);
        assert_eq!(options.site, "s");
    }

    #[test]
    fn a_backend_is_required_and_cert_needs_key() {
        assert!(parse(args(BASE)).is_err());
        assert!(parse(args(&format!("{BASE} --cert c --systemd u"))).is_err());
        assert!(parse(args(&format!("{BASE} --poll 0 --systemd u"))).is_err());
    }

    #[test]
    fn a_key_command_is_split_at_spaces_and_needs_a_cert() {
        let mut line: Vec<String> = args(&format!("{BASE} --cert site.crt --systemd u")).collect();
        line.extend([
            "--key-command".into(),
            "/opt/sign.sh sign /var/lib/key".into(),
        ]);
        let options = parse(line.into_iter()).unwrap().unwrap();
        let (cert, key) = options.identity.unwrap();
        assert_eq!(cert, PathBuf::from("site.crt"));
        assert_eq!(
            key,
            Key::Command(vec![
                "/opt/sign.sh".into(),
                "sign".into(),
                "/var/lib/key".into()
            ])
        );

        let mut line: Vec<String> = args(&format!("{BASE} --systemd u")).collect();
        line.extend(["--key-command".into(), "/opt/sign.sh".into()]);
        assert!(parse(line.into_iter()).is_err());
    }

    #[test]
    fn windows_parse_and_wrap() {
        assert_eq!(
            window("02:00-04:30").unwrap(),
            Window {
                start: 120,
                end: 270
            }
        );
        let night = window("23:00-01:00").unwrap();
        assert!(night.open(23 * 3600 + 30 * 60));
        assert!(night.open(30 * 60));
        assert!(!night.open(12 * 3600));
        assert!(window("24:00-01:00").is_err());
        assert!(window("01:00-01:00").is_err());
    }
}
