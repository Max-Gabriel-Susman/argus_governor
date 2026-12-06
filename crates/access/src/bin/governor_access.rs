//! governor_access: the access service (docs/remote-access.md). It keeps
//! the record of grants, signs operators' keys into short certificates for
//! one site and one role, signs the gateways' host keys, keeps the key
//! revocation list, and writes the files the gateway's and the relay's sshd
//! read. Signing is `ssh-keygen`'s, so the certificates are exactly what
//! OpenSSH makes.
//!
//! Everything lives in one directory: the user CA and the host CA (each
//! `ssh-keygen` key pair), `grants.jsonl`, the record, `revoked.krl`, the
//! list, and `certs/`, a copy of each certificate signed.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use governor_access::cli::Args;
use governor_access::grant::{self, KeyId, Role};
use governor_access::ledger::{self, Event, Ledger, State};
use governor_access::principals;
use governor_updater::time;

const USAGE: &str = "usage: governor_access COMMAND [OPTIONS]

On the access service:
  init DIR
      a new service directory: the user CA, the host CA (Ed25519, made by
      ssh-keygen), an empty record and an empty revocation list
  request DIR --site SITE --role shell|plc --key FILE --requester NAME
          --reason TEXT [--length 1h]
      records a request for a grant (90s, 30m, 2h; 8h at most) and prints its
      serial; FILE is the operator's public key
  approve DIR SERIAL --approver NAME [--out FILE]
      records the approval and signs the certificate, valid from a minute
      before now to the grant's end; it's kept in DIR/certs and, with --out,
      written to FILE
  revoke DIR SERIAL --by NAME --reason TEXT
  revoke-key DIR --key FILE --by NAME --reason TEXT
      records the revocation of a grant, or of a key whatever certificates
      carry it, and writes DIR/revoked.krl again; publish it with
      governor_fleet revocations
  list DIR [--all]
      the grants requested or active (with --all, every one)
  host-cert DIR --site SITE --key FILE --out FILE [--days 365]
      signs a gateway's host key, for the principal SITE

For the gateways and the relay (each prints the file):
  principals --site SITE [--plc ADDRESS:PORT]
      the gateway's AuthorizedPrincipalsFile; with no --plc, no plc role
  relay-principals --sites FILE
      the relay's, from FILE's lines of SITE PORT: each site's grants open its
      own port and no other
  tunnel-key --site SITE --port PORT --key FILE
      the relay's authorized_keys line for a gateway's tunnel key: a listener
      on the relay's loopback at PORT, and nothing else

  The record is locked while a command reads and appends to it, so two
  commands at once don't take the same serial.";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next().filter(|c| c != "--help" && c != "-h") else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };
    let args: Vec<String> = args.collect();
    let result = Args::parse(&args, &["--all"]).and_then(|a| match command.as_str() {
        "init" => init(&a),
        "request" => request(&a),
        "approve" => approve(&a),
        "revoke" => revoke(&a),
        "revoke-key" => revoke_key(&a),
        "list" => list(&a),
        "host-cert" => host_cert(&a),
        "principals" => print_principals(&a),
        "relay-principals" => relay_principals(&a),
        "tunnel-key" => tunnel_key(&a),
        other => Err(format!("unknown command {other}")),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("governor_access {command}: {message}");
            ExitCode::FAILURE
        }
    }
}

fn now() -> i64 {
    (governor_updater::service::now_ms() / 1000) as i64
}

fn at(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

/// The service directory's files.
struct Service {
    dir: PathBuf,
}

impl Service {
    fn open(dir: &str) -> Result<Service, String> {
        let service = Service { dir: dir.into() };
        for file in ["user_ca", "user_ca.pub", "host_ca", "grants.jsonl"] {
            let path = service.dir.join(file);
            if !path.exists() {
                return Err(format!(
                    "{} is missing (governor_access init?)",
                    path.display()
                ));
            }
        }
        Ok(service)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

/// The record, open and locked for this command.
struct Record {
    file: File,
    ledger: Ledger,
}

impl Record {
    fn lock(service: &Service) -> Result<Record, String> {
        let path = service.path("grants.jsonl");
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .map_err(at(&path))?;
        // SAFETY: flock on a descriptor this function owns; it's released
        // when the file is closed.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "{}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let mut text = String::new();
        file.rewind().map_err(at(&path))?;
        file.read_to_string(&mut text).map_err(at(&path))?;
        let ledger = Ledger::fold(&text).map_err(|e| e.to_string())?;
        Ok(Record { file, ledger })
    }

    /// Applies the event, then appends it and syncs, so nothing is handed
    /// out that the record doesn't hold.
    fn append(&mut self, event: Event) -> Result<(), String> {
        self.ledger.apply(event.clone())?;
        self.file
            .write_all(ledger::line(&event).as_bytes())
            .and_then(|()| self.file.sync_all())
            .map_err(|e| format!("grants.jsonl: {e}"))
    }
}

fn keygen(args: &[&str]) -> Result<(), String> {
    let output = Command::new("ssh-keygen")
        .args(args)
        .env("TZ", "UTC")
        .output()
        .map_err(|e| format!("ssh-keygen: {e} (is openssh-client installed?)"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "ssh-keygen {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn read_key(path: &str) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let (kind, data) = grant::public_key(text.trim()).ok_or_else(|| {
        format!(
            "{path} isn't a public key the access service signs ({})",
            grant::KEY_TYPES.join(", ")
        )
    })?;
    Ok(format!("{kind} {data}"))
}

/// A directory of its own for ssh-keygen's input and output, removed when
/// dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(service: &Service) -> Result<Scratch, String> {
        let path = service.path(&format!(".work-{}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(at(&path))?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let next = path.with_extension("next");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(&next)
        .map_err(at(&next))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&next, path))
        .map_err(at(path))
}

fn init(args: &Args) -> Result<(), String> {
    args.only(&[])?;
    let dir = PathBuf::from(args.one("the directory")?);
    if dir.exists() && fs::read_dir(&dir).map_err(at(&dir))?.next().is_some() {
        return Err(format!("{} isn't empty", dir.display()));
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir.join("certs"))
        .map_err(at(&dir))?;
    for (name, comment) in [
        ("user_ca", "access service user CA"),
        ("host_ca", "access service host CA"),
    ] {
        let path = dir.join(name);
        keygen(&[
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            comment,
            "-f",
            &path.to_string_lossy(),
        ])?;
    }
    File::create(dir.join("grants.jsonl")).map_err(at(&dir))?;
    keygen(&["-k", "-f", &dir.join("revoked.krl").to_string_lossy()])?;
    let show = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    println!(
        "user CA (the gateways' TrustedUserCAKeys):\n{}",
        show("user_ca.pub").trim()
    );
    println!(
        "host CA (operators' @cert-authority line):\n{}",
        show("host_ca.pub").trim()
    );
    Ok(())
}

fn request(args: &Args) -> Result<(), String> {
    args.only(&[
        "--site",
        "--role",
        "--key",
        "--requester",
        "--reason",
        "--length",
    ])?;
    let service = Service::open(args.one("the service directory")?)?;
    let site = args.get("--site")?;
    if !grant::site_ok(site) {
        return Err(format!(
            "{site:?} isn't a site's name (letters, digits, _ and -)"
        ));
    }
    let role = args.get("--role")?;
    Role::parse(role).ok_or_else(|| format!("no role {role}: shell or plc"))?;
    let length_s = match args.optional("--length") {
        Some(text) => grant::parse_length(text)?,
        None => grant::DEFAULT_S,
    };
    let key = read_key(args.get("--key")?)?;
    let mut record = Record::lock(&service)?;
    let serial = record.ledger.next_serial();
    record.append(Event::Request {
        serial,
        at: time::format(now()),
        requester: args.get("--requester")?.into(),
        site: site.into(),
        role: role.into(),
        length_s,
        key,
        reason: args.get("--reason")?.into(),
    })?;
    println!("{serial}");
    Ok(())
}

fn approve(args: &Args) -> Result<(), String> {
    args.only(&["--approver", "--out"])?;
    let [dir, serial] = args.rest.as_slice() else {
        return Err("give the service directory and the grant's serial".into());
    };
    let service = Service::open(dir)?;
    let serial: u64 = serial
        .parse()
        .map_err(|_| format!("{serial} isn't a serial"))?;
    let approver = args.get("--approver")?;
    let mut record = Record::lock(&service)?;
    let now = now();
    let grant = record
        .ledger
        .grants
        .get(&serial)
        .ok_or_else(|| format!("no grant {serial}"))?
        .clone();
    if grant.state(now) != State::Requested {
        return Err(format!(
            "grant {serial} is {}, not requested",
            grant.state(now).name()
        ));
    }
    let end = now + grant.length_s;
    let valid_after = now - grant::SKEW_S;
    let id = KeyId {
        serial,
        site: grant.site.clone(),
        role: grant.role,
        end,
    };
    let scratch = Scratch::new(&service)?;
    let key = scratch.0.join("key.pub");
    fs::write(&key, format!("{} grant-{serial}\n", grant.key)).map_err(at(&key))?;
    // Both roles need port forwarding in the certificate: the relay takes
    // the same certificate, and the jump through it is a forward. What the
    // gateway allows is its principals file's to say (a shell role's line,
    // restrict,pty, allows no forward there).
    let mut permits = vec!["-O", "clear", "-O", "permit-port-forwarding"];
    if grant.role == Role::Shell {
        permits.extend(["-O", "permit-pty"]);
    }
    keygen(
        &[
            "-q",
            "-s",
            &service.path("user_ca").to_string_lossy(),
            "-I",
            &id.format(),
            "-n",
            &grant::principal(&grant.site, grant.role),
            "-V",
            &format!(
                "{}:{}",
                grant::keygen_time(valid_after),
                grant::keygen_time(end)
            ),
            "-z",
            &serial.to_string(),
        ]
        .into_iter()
        .chain(permits)
        .chain([key.to_string_lossy().as_ref()])
        .collect::<Vec<_>>(),
    )?;
    let cert =
        fs::read(scratch.0.join("key-cert.pub")).map_err(|e| format!("the certificate: {e}"))?;
    record.append(Event::Approve {
        serial,
        at: time::format(now),
        approver: approver.into(),
        valid_after: time::format(valid_after),
        end: time::format(end),
    })?;
    write_private(&service.path(&format!("certs/{serial}-cert.pub")), &cert)?;
    if let Some(out) = args.optional("--out") {
        write_private(Path::new(out), &cert)?;
    }
    if approver == grant.requester {
        eprintln!("governor_access approve: note: {approver} approved their own request");
    }
    println!(
        "grant {serial}: {} for {}, until {}",
        grant.role,
        grant.site,
        time::format(end)
    );
    Ok(())
}

/// Writes DIR/revoked.krl from the record. Its version is the number of
/// revocations, so a newer list always has a higher one.
fn write_krl(service: &Service, ledger: &Ledger) -> Result<(), String> {
    let scratch = Scratch::new(service)?;
    let spec = scratch.0.join("spec");
    fs::write(&spec, ledger.krl_spec()).map_err(at(&spec))?;
    let next = scratch.0.join("revoked.krl");
    let version = ledger
        .grants
        .values()
        .filter(|g| g.revocation.is_some())
        .count()
        + ledger.revoked_keys.len();
    keygen(&[
        "-k",
        "-f",
        &next.to_string_lossy(),
        "-s",
        &service.path("user_ca.pub").to_string_lossy(),
        "-z",
        &version.to_string(),
        &spec.to_string_lossy(),
    ])?;
    let bytes = fs::read(&next).map_err(at(&next))?;
    write_private(&service.path("revoked.krl"), &bytes)?;
    println!(
        "{} written: publish it with governor_fleet revocations",
        service.path("revoked.krl").display()
    );
    Ok(())
}

fn revoke(args: &Args) -> Result<(), String> {
    args.only(&["--by", "--reason"])?;
    let [dir, serial] = args.rest.as_slice() else {
        return Err("give the service directory and the grant's serial".into());
    };
    let service = Service::open(dir)?;
    let serial: u64 = serial
        .parse()
        .map_err(|_| format!("{serial} isn't a serial"))?;
    let mut record = Record::lock(&service)?;
    record.append(Event::Revoke {
        serial,
        at: time::format(now()),
        by: args.get("--by")?.into(),
        reason: args.get("--reason")?.into(),
    })?;
    write_krl(&service, &record.ledger)
}

fn revoke_key(args: &Args) -> Result<(), String> {
    args.only(&["--key", "--by", "--reason"])?;
    let service = Service::open(args.one("the service directory")?)?;
    let key = read_key(args.get("--key")?)?;
    let mut record = Record::lock(&service)?;
    record.append(Event::RevokeKey {
        at: time::format(now()),
        by: args.get("--by")?.into(),
        key,
        reason: args.get("--reason")?.into(),
    })?;
    write_krl(&service, &record.ledger)
}

fn list(args: &Args) -> Result<(), String> {
    args.only(&[])?;
    let service = Service::open(args.one("the service directory")?)?;
    let record = Record::lock(&service)?;
    let now = now();
    for g in record.ledger.grants.values() {
        let state = g.state(now);
        if !args.switch("--all") && !matches!(state, State::Requested | State::Active) {
            continue;
        }
        let until = g.approval.as_ref().map_or_else(
            || format!("{} s once approved", g.length_s),
            |a| time::format(a.end),
        );
        println!(
            "{:>5}  {:9}  {}.{}  {}  until {}  ({})",
            g.serial,
            state.name(),
            g.site,
            g.role,
            g.requester,
            until,
            g.reason
        );
    }
    Ok(())
}

fn host_cert(args: &Args) -> Result<(), String> {
    args.only(&["--site", "--key", "--out", "--days"])?;
    let service = Service::open(args.one("the service directory")?)?;
    let site = args.get("--site")?;
    if !grant::site_ok(site) {
        return Err(format!("{site:?} isn't a site's name"));
    }
    let days = args.number("--days")?.unwrap_or(365);
    if !(1..=3650).contains(&days) {
        return Err("--days is 1 to 3650".into());
    }
    let text = fs::read_to_string(args.get("--key")?).map_err(|e| format!("--key: {e}"))?;
    let mut parts = text.split_whitespace();
    let key = match (parts.next(), parts.next()) {
        (Some(kind), Some(data)) if kind == "ssh-ed25519" || kind.starts_with("ecdsa-sha2-") => {
            format!("{kind} {data}")
        }
        _ => return Err("--key isn't an Ed25519 or ECDSA host key".into()),
    };
    let scratch = Scratch::new(&service)?;
    let path = scratch.0.join("host.pub");
    fs::write(&path, format!("{key} {site}\n")).map_err(at(&path))?;
    let start = now() - grant::SKEW_S;
    let end = start + days as i64 * 86400;
    keygen(&[
        "-q",
        "-h",
        "-s",
        &service.path("host_ca").to_string_lossy(),
        "-I",
        &format!("host={site}"),
        "-n",
        site,
        "-V",
        &format!("{}:{}", grant::keygen_time(start), grant::keygen_time(end)),
        &path.to_string_lossy(),
    ])?;
    let cert =
        fs::read(scratch.0.join("host-cert.pub")).map_err(|e| format!("the certificate: {e}"))?;
    write_private(Path::new(args.get("--out")?), &cert)
}

fn print_principals(args: &Args) -> Result<(), String> {
    args.only(&["--site", "--plc"])?;
    print!(
        "{}",
        principals::gateway(args.get("--site")?, args.optional("--plc"))?
    );
    Ok(())
}

fn relay_principals(args: &Args) -> Result<(), String> {
    args.only(&["--sites"])?;
    let path = args.get("--sites")?;
    let text = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut sites = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let bad = || format!("{path} line {}: SITE PORT", i + 1);
        let (site, port) = line.split_once(char::is_whitespace).ok_or_else(bad)?;
        sites.push((site.to_string(), port.trim().parse().map_err(|_| bad())?));
    }
    print!("{}", principals::relay(&sites)?);
    Ok(())
}

fn tunnel_key(args: &Args) -> Result<(), String> {
    args.only(&["--site", "--port", "--key"])?;
    let port = args.get("--port")?;
    let port: u16 = port.parse().map_err(|_| format!("{port} isn't a port"))?;
    let key = read_key(args.get("--key")?)?;
    let (kind, data) = key.split_once(' ').expect("read_key writes TYPE DATA");
    println!(
        "{}",
        principals::tunnel(args.get("--site")?, port, (kind, data))?
    );
    Ok(())
}
