//! The bench's broker, as the Sparkplug uplink will use it: certificates from
//! `scripts/make-certs.sh` in a temporary directory, and mosquitto run by
//! `scripts/broker.sh` with `scada/mosquitto/mosquitto.conf` on a free
//! loopback port. TLS only, and a client certificate from our authority
//! required. It needs mosquitto and openssl, and says so plainly if either
//! is missing.

#![cfg(feature = "tls")]

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use governor_core::time::Instant;
use governor_mqtt::client::{Config, Event};
use governor_mqtt::connection::{self, Clock};
use governor_mqtt::packet::QoS;
use governor_mqtt::tls;
use rustls::ClientConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;

/// How long anything in these tests may take before it counts as never.
const NEVER: Duration = Duration::from_secs(10);

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn script(name: &str) -> PathBuf {
    repo().join("scripts").join(name)
}

/// A fresh, empty temporary directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(what: &str) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "governor-mqtt-{what}-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_certs(dir: &Path, clients: &[&str]) -> Output {
    if let Err(e) = Command::new("openssl").arg("version").output() {
        panic!("this test needs openssl, which wouldn't run ({e}): sudo apt install openssl");
    }
    Command::new(script("make-certs.sh"))
        .arg(dir)
        .args(clients)
        .output()
        .expect("scripts/make-certs.sh wouldn't run")
}

/// A set of certificates made by `scripts/make-certs.sh`.
fn certificates(what: &str, clients: &[&str]) -> Scratch {
    let scratch = Scratch::new(what);
    let out = make_certs(&scratch.0, clients);
    assert!(
        out.status.success(),
        "make-certs.sh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    scratch
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("no free loopback port")
        .port()
}

/// How many times a broker is started on a fresh port before its test
/// gives up, when another process keeps taking the port first.
const TRIES: u32 = 5;

/// How mosquitto's start went, read from its log.
enum Start {
    /// It said it's running, which it says only once its listener is open,
    /// so a client that connects now reaches it.
    Running,
    /// It exited with "Address already in use": another test took the port
    /// between the pick and mosquitto's bind. A TCP connect alone can't
    /// tell this from a start, since it may reach that test's listener.
    PortTaken,
    /// It exited for any other reason, with this status.
    Stopped(ExitStatus),
}

/// Waits for mosquitto, run by `child` and logging to `log`, to start or
/// stop, for `NEVER` at most, and stops it if it hasn't by then.
fn start_of(child: &mut Child, log: &Path) -> Start {
    let started = std::time::Instant::now();
    loop {
        // The log is read after the exit is seen, so it holds the last lines.
        let exited = child.try_wait().unwrap();
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.lines().any(|line| line.ends_with(" running")) {
            return Start::Running;
        }
        if let Some(status) = exited {
            return if text.contains("Address already in use") {
                Start::PortTaken
            } else {
                Start::Stopped(status)
            };
        }
        if started.elapsed() >= NEVER {
            let _ = child.kill();
            let _ = child.wait();
            panic!("mosquitto didn't start within {NEVER:?}:\n{text}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The bench's broker, run by `scripts/broker.sh`, which execs mosquitto, so
/// stopping the child stops the broker.
struct Broker {
    child: Child,
    address: SocketAddr,
    log: PathBuf,
}

impl Broker {
    fn start(certs: &Scratch) -> Self {
        let log = certs.path("broker.log");
        for _ in 0..TRIES {
            let port = free_port();
            let mut child = Command::new(script("broker.sh"))
                .arg(&certs.0)
                .arg(port.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log).unwrap())
                .spawn()
                .expect("scripts/broker.sh wouldn't run");
            match start_of(&mut child, &log) {
                Start::Running => {
                    return Self {
                        child,
                        address: SocketAddr::from(([127, 0, 0, 1], port)),
                        log,
                    };
                }
                Start::PortTaken => continue,
                Start::Stopped(status) => panic!(
                    "the broker stopped ({status}); it needs mosquitto: sudo apt install \
                     mosquitto, then sudo systemctl disable --now mosquitto\n{}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                ),
            }
        }
        panic!("another process took the broker's port {TRIES} times running");
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Panics unless the broker is still running and takes a client with
    /// `bench-1`'s certificate from `certs`. `after` says what came before,
    /// for the message.
    async fn takes_a_good_client(&mut self, certs: &Scratch, after: &str) {
        if let Some(status) = self.child.try_wait().unwrap() {
            panic!(
                "the broker stopped ({status}), so it didn't refuse ({after}):\n{}",
                self.log()
            );
        }
        let config = client_config(certs, certs, "bench-1");
        let stream = tls::connect(self.address, "127.0.0.1", config)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "after refusing ({after}), the broker didn't take a good client: \
                     handshake: {e}\n{}",
                    self.log()
                )
            });
        let (handle, mut events) =
            connection::spawn(Config::new("governor-test-good"), stream, clock()).unwrap();
        assert_eq!(
            first_event(&mut events).await,
            Event::Connected,
            "after refusing ({after}), the broker didn't take a good client:\n{}",
            self.log()
        );
        handle.disconnect().await;
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn clock() -> impl Clock {
    let start = std::time::Instant::now();
    move || Instant::from_millis(u64::try_from(start.elapsed().as_millis()).unwrap())
}

/// The TLS configuration for `client`, trusting `authority`'s CA.
fn client_config(authority: &Scratch, client: &Scratch, name: &str) -> Arc<ClientConfig> {
    tls::client_config_from_files(
        &authority.path("ca.crt"),
        &client.path(&format!("{name}.crt")),
        &client.path(&format!("{name}.key")),
    )
    .unwrap()
}

/// Waits for the session's first event.
async fn first_event(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(NEVER, events.recv())
        .await
        .expect("no event in time")
        .expect("the task ended without an event")
}

/// What a client that the broker won't take sees: a refused handshake, or,
/// since in TLS 1.3 the client's side of the handshake finishes before the
/// broker has checked its certificate, a session that closes without ever
/// being accepted. A broker that has died fails a client the same way, so
/// this then checks that the broker is still running and still takes
/// `bench-1`, from `certs`. Returns how the client was refused, for the
/// message.
async fn refused<S>(
    stream: std::io::Result<S>,
    id: &str,
    broker: &mut Broker,
    certs: &Scratch,
) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let how = match stream {
        Err(e) => format!("handshake: {e}"),
        Ok(stream) => {
            let (_handle, mut events) =
                connection::spawn(Config::new(id), stream, clock()).unwrap();
            match first_event(&mut events).await {
                Event::Closed(why) => format!("closed: {why:?}"),
                other => panic!("{id} was taken by the broker: {other:?}"),
            }
        }
    };
    broker.takes_a_good_client(certs, &how).await;
    how
}

#[tokio::test]
async fn a_client_with_a_certificate_from_our_authority_connects_and_its_messages_go_through() {
    let certs = certificates("bench-certs", &[]);
    let broker = Broker::start(&certs);
    // The host hears the site's data, as the access list allows.
    let (host, mut heard) = client(&broker, &certs, "host", "governor-test-host").await;
    subscribe(&host, &mut heard, &["spBv1.0/bench/NDATA/+"]).await;
    let (site, _events) = client(&broker, &certs, "bench-1", "governor-test-site").await;
    site.publish(
        "spBv1.0/bench/NDATA/bench-1",
        b"over TLS",
        QoS::AtMostOnce,
        false,
    )
    .await
    .unwrap();
    match first_event(&mut heard).await {
        Event::Message(publish) => {
            assert_eq!(
                (publish.topic.as_str(), &publish.payload[..]),
                ("spBv1.0/bench/NDATA/bench-1", &b"over TLS"[..])
            )
        }
        other => panic!("expected the site's message, got {other:?}"),
    }
    // The broker logs the certificate's common name as the user name.
    site.disconnect().await;
    host.disconnect().await;
    let log = broker.log();
    assert!(log.contains("u'bench-1'"), "{log}");
}

/// A client of `broker` with `name`'s certificate from `certs`, connected
/// under client ID `id`.
async fn client(
    broker: &Broker,
    certs: &Scratch,
    name: &str,
    id: &str,
) -> (connection::Handle, mpsc::UnboundedReceiver<Event>) {
    let config = client_config(certs, certs, name);
    let stream = tls::connect(broker.address, "127.0.0.1", config)
        .await
        .unwrap_or_else(|e| panic!("{name}: handshake: {e}\n{}", broker.log()));
    let (handle, mut events) = connection::spawn(Config::new(id), stream, clock()).unwrap();
    assert_eq!(
        first_event(&mut events).await,
        Event::Connected,
        "{name}:\n{}",
        broker.log()
    );
    (handle, events)
}

/// Subscribes to `filters` at QoS 1 and waits for the broker's answer, which
/// grants every one: mosquitto lets anyone subscribe to anything, and checks
/// the access list as it delivers.
async fn subscribe(
    handle: &connection::Handle,
    events: &mut mpsc::UnboundedReceiver<Event>,
    filters: &[&str],
) {
    let filters: Vec<(&str, QoS)> = filters.iter().map(|f| (*f, QoS::AtLeastOnce)).collect();
    let id = handle.subscribe(&filters).await.unwrap();
    assert_eq!(
        first_event(events).await,
        Event::Subscribed {
            packet_id: id,
            results: vec![Some(QoS::AtLeastOnce); filters.len()],
        }
    );
}

/// Publishes at QoS 1, retained or not, and waits for the broker's PUBACK,
/// which mosquitto sends for a message the access list refuses too. Once it
/// has come, the broker has queued the message for every subscriber that
/// may read it.
async fn publish_acknowledged(
    handle: &connection::Handle,
    events: &mut mpsc::UnboundedReceiver<Event>,
    topic: &str,
    payload: &[u8],
    retain: bool,
) {
    let id = handle
        .publish(topic, payload, QoS::AtLeastOnce, retain)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first_event(events).await,
        Event::Published { packet_id: id }
    );
}

/// A message the access list must keep from `reader`: `sender` publishes
/// `payload` on `topic`, then `marker_sender` publishes on `marker_topic`,
/// which `reader` may read. `reader`, subscribed to both, must hear the
/// marker first, and so never the message.
struct Refused {
    why: &'static str,
    sender: &'static str,
    topic: &'static str,
    retain: bool,
    reader: &'static str,
    marker_sender: &'static str,
    marker_topic: &'static str,
}

#[tokio::test]
async fn the_access_list_keeps_each_certificate_to_its_own_part() {
    const CLIENTS: [&str; 5] = ["bench-1", "host", "ignition", "argus-input", "watcher"];
    let certs = certificates("bench-acl", &CLIENTS);
    let broker = Broker::start(&certs);
    let refused = [
        Refused {
            why: "the adapter commands the site",
            sender: "argus-input",
            topic: "spBv1.0/bench/NCMD/bench-1",
            retain: false,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/bench/NCMD/bench-1",
        },
        Refused {
            why: "the adapter says the host is offline, in the host's name",
            sender: "argus-input",
            topic: "spBv1.0/STATE/host",
            retain: true,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/STATE/host",
        },
        Refused {
            why: "one primary host speaks as the other",
            sender: "ignition",
            topic: "spBv1.0/STATE/host",
            retain: true,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/STATE/host",
        },
        Refused {
            why: "a client speaks as a host under its own name",
            sender: "argus-input",
            topic: "spBv1.0/STATE/argus-input",
            retain: true,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/STATE/host",
        },
        Refused {
            why: "the site sends data in another node's name",
            sender: "bench-1",
            topic: "spBv1.0/bench/NDATA/argus-input",
            retain: false,
            reader: "host",
            marker_sender: "argus-input",
            marker_topic: "spBv1.0/bench/NDATA/argus-input",
        },
        Refused {
            why: "the site sends another node its death",
            sender: "bench-1",
            topic: "spBv1.0/bench/NDEATH/argus-input",
            retain: false,
            reader: "host",
            marker_sender: "argus-input",
            marker_topic: "spBv1.0/bench/NDATA/argus-input",
        },
        Refused {
            why: "the site commands another node",
            sender: "bench-1",
            topic: "spBv1.0/bench/NCMD/argus-input",
            retain: false,
            reader: "argus-input",
            marker_sender: "host",
            marker_topic: "spBv1.0/bench/NCMD/argus-input",
        },
        Refused {
            why: "the watcher commands the site",
            sender: "watcher",
            topic: "spBv1.0/bench/NCMD/bench-1",
            retain: false,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/bench/NCMD/bench-1",
        },
        Refused {
            why: "the site reads another node's commands",
            sender: "host",
            topic: "spBv1.0/bench/NCMD/argus-input",
            retain: false,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/bench/NCMD/bench-1",
        },
        Refused {
            why: "the site reads another node's data",
            sender: "argus-input",
            topic: "spBv1.0/bench/NDATA/argus-input",
            retain: false,
            reader: "bench-1",
            marker_sender: "host",
            marker_topic: "spBv1.0/bench/NCMD/bench-1",
        },
        Refused {
            why: "the watcher reads the site's commands",
            sender: "host",
            topic: "spBv1.0/bench/NCMD/bench-1",
            retain: false,
            reader: "watcher",
            marker_sender: "bench-1",
            marker_topic: "spBv1.0/bench/NDATA/bench-1",
        },
    ];
    for (n, case) in refused.iter().enumerate() {
        let why = case.why;
        let (reader, mut heard) =
            client(&broker, &certs, case.reader, &format!("reader-{n}")).await;
        subscribe(&reader, &mut heard, &[case.topic, case.marker_topic]).await;
        let (sender, mut events) =
            client(&broker, &certs, case.sender, &format!("sender-{n}")).await;
        publish_acknowledged(&sender, &mut events, case.topic, b"refused", case.retain).await;
        let (marker, mut events) =
            client(&broker, &certs, case.marker_sender, &format!("marker-{n}")).await;
        publish_acknowledged(&marker, &mut events, case.marker_topic, b"marker", false).await;
        match first_event(&mut heard).await {
            Event::Message(publish) => assert_eq!(
                (publish.topic.as_str(), &publish.payload[..]),
                (case.marker_topic, &b"marker"[..]),
                "{why}: delivered to {}\n{}",
                case.reader,
                broker.log()
            ),
            other => panic!("{why}: expected the marker, got {other:?}"),
        }
        for handle in [&reader, &sender, &marker] {
            handle.disconnect().await;
        }
        // Nothing refused was kept for a later subscriber either.
        if case.retain {
            let (late, mut heard) =
                client(&broker, &certs, case.reader, &format!("late-{n}")).await;
            subscribe(&late, &mut heard, &[case.topic]).await;
            let (marker, mut events) = client(
                &broker,
                &certs,
                case.marker_sender,
                &format!("late-marker-{n}"),
            )
            .await;
            subscribe(&late, &mut heard, &[case.marker_topic]).await;
            publish_acknowledged(&marker, &mut events, case.marker_topic, b"marker", false).await;
            match first_event(&mut heard).await {
                Event::Message(publish) => assert_eq!(
                    (publish.topic.as_str(), &publish.payload[..]),
                    (case.marker_topic, &b"marker"[..]),
                    "{why}: kept for a late {}",
                    case.reader
                ),
                other => panic!("{why}: expected the marker, got {other:?}"),
            }
            late.disconnect().await;
            marker.disconnect().await;
        }
    }
}

#[tokio::test]
async fn a_client_certificate_from_another_authority_is_refused() {
    let certs = certificates("bench-certs", &[]);
    let other = certificates("other-certs", &["bench-1"]);
    let mut broker = Broker::start(&certs);
    // It trusts the broker, but its own certificate is from elsewhere.
    let config = client_config(&certs, &other, "bench-1");
    let how = refused(
        tls::connect(broker.address, "127.0.0.1", config).await,
        "governor-test-stranger",
        &mut broker,
        &certs,
    )
    .await;
    println!("refused by {how}");
}

#[tokio::test]
async fn a_client_without_a_certificate_is_refused() {
    let certs = certificates("bench-certs", &[]);
    let mut broker = Broker::start(&certs);
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_file_iter(certs.path("ca.crt")).unwrap() {
        roots.add(certificate.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(broker.address).await.unwrap();
    let name = ServerName::try_from("127.0.0.1").unwrap();
    let stream = TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await;
    let how = refused(stream, "governor-test-anonymous", &mut broker, &certs).await;
    println!("refused by {how}");
}

#[tokio::test]
async fn plain_mqtt_without_tls_is_refused() {
    let certs = certificates("bench-certs", &[]);
    let mut broker = Broker::start(&certs);
    let tcp = TcpStream::connect(broker.address).await;
    let how = refused(tcp, "governor-test-plain", &mut broker, &certs).await;
    println!("refused by {how}");
}

#[test]
fn the_broker_listens_on_loopback_only_with_tls_13_and_a_certificate_required() {
    let template = std::fs::read_to_string(repo().join("scada/mosquitto/mosquitto.conf")).unwrap();
    let settings: Vec<&str> = template
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    for wanted in [
        "listener @PORT@ 127.0.0.1",
        "allow_anonymous false",
        "require_certificate true",
        "use_identity_as_username true",
        "tls_version tlsv1.3",
        "per_listener_settings false",
        "user @USER@",
        "acl_file @CERTS@/acl",
    ] {
        assert!(settings.contains(&wanted), "{wanted} is missing");
    }
    let listeners = settings
        .iter()
        .filter(|line| line.starts_with("listener "))
        .count();
    assert_eq!(listeners, 1, "one listener, on loopback");
}

/// compose.yaml's broker has the plain broker's login and access settings,
/// with the same access list, and sees none of the clients' keys. Neither
/// file has been brought up yet.
#[test]
fn composes_broker_takes_the_same_logins_and_access_list() {
    let conf = std::fs::read_to_string(repo().join("scada/mosquitto/compose.conf")).unwrap();
    let settings: Vec<&str> = conf
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    for wanted in [
        "allow_anonymous false",
        "require_certificate true",
        "use_identity_as_username true",
        "per_listener_settings false",
        "acl_file /governor/acl",
    ] {
        assert!(settings.contains(&wanted), "{wanted} is missing");
    }
    let compose = std::fs::read_to_string(repo().join("scada/compose.yaml")).unwrap();
    assert!(
        compose
            .lines()
            .any(|line| line.trim() == "- ./mosquitto/acl:/governor/acl:ro"),
        "compose mounts the access list"
    );
    // Of the certificates' directory, only the three files the broker reads.
    let mounted: Vec<&str> = compose
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("- ${CERTS_DIR"))
        .collect();
    let wanted: Vec<String> = ["ca.crt", "broker.crt", "broker.key"]
        .iter()
        .map(|file| {
            format!("- ${{CERTS_DIR:?set it in scada/.env}}/{file}:/governor/certs/{file}:ro")
        })
        .collect();
    assert_eq!(mounted, wanted);
}

/// Started as root, as in CI's container, mosquitto would otherwise switch to
/// its own mosquitto user, who can't read the broker's key. Started as anyone
/// else it runs as them anyway, so this holds either way.
#[test]
fn the_broker_runs_as_the_owner_of_its_certificates() {
    use std::os::unix::fs::MetadataExt;
    let certs = certificates("bench-owner", &[]);
    let broker = Broker::start(&certs);
    let owner_uid = std::fs::metadata(&certs.0).unwrap().uid();
    let owner = Command::new("id")
        .args(["-un", &owner_uid.to_string()])
        .output()
        .expect("id wouldn't run");
    let owner = String::from_utf8(owner.stdout).unwrap();
    let config = std::fs::read_to_string(certs.path("mosquitto.conf")).unwrap();
    assert!(
        config
            .lines()
            .any(|line| line.trim() == format!("user {}", owner.trim())),
        "the config names the certificates' owner, {}:\n{config}",
        owner.trim()
    );
    for placeholder in ["@PORT@", "@CERTS@", "@USER@"] {
        assert!(!config.contains(placeholder), "{placeholder} is filled in");
    }
    // The access list beside it is the repository's, the owner's alone.
    assert_eq!(
        std::fs::read_to_string(certs.path("acl")).unwrap(),
        std::fs::read_to_string(repo().join("scada/mosquitto/acl")).unwrap()
    );
    let acl = std::fs::metadata(certs.path("acl")).unwrap();
    assert_eq!((acl.uid(), acl.mode() & 0o777), (owner_uid, 0o600));
    // broker.sh execs mosquitto, so the child is mosquitto itself, and by now
    // it listens, so it has switched users if it was going to.
    assert_eq!(
        uids(broker.child.id()),
        [owner_uid, owner_uid],
        "mosquitto runs as the owner, real and effective:\n{}",
        broker.log()
    );
}

/// Root starting a broker on someone else's certificates: mosquitto runs as
/// their owner, not as root and not as its own mosquitto user. Only root can
/// give the certificates away, so run as anyone else this only says so.
#[test]
fn started_by_root_on_another_users_certificates_the_broker_runs_as_that_user() {
    use std::os::unix::fs::MetadataExt;
    if uids(std::process::id())[1] != 0 {
        println!("not run: only root can give the certificates to another user");
        return;
    }
    let certs = certificates("bench-nobody", &[]);
    let chown = Command::new("chown")
        .args(["-R", "nobody"])
        .arg(&certs.0)
        .status()
        .expect("chown wouldn't run");
    assert!(chown.success());
    let nobody = std::fs::metadata(&certs.0).unwrap().uid();
    assert_ne!(nobody, 0);
    let broker = Broker::start(&certs);
    let config = std::fs::read_to_string(certs.path("mosquitto.conf")).unwrap();
    assert!(config.lines().any(|line| line.trim() == "user nobody"));
    let acl = std::fs::metadata(certs.path("acl")).unwrap();
    assert_eq!((acl.uid(), acl.mode() & 0o777), (nobody, 0o600));
    assert_eq!(
        uids(broker.child.id()),
        [nobody, nobody],
        "mosquitto runs as nobody:\n{}",
        broker.log()
    );
}

/// A process's real and effective user IDs, from /proc.
fn uids(pid: u32) -> [u32; 2] {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let mut ids = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .expect("no Uid line")
        .split_whitespace()
        .map(|id| id.parse().unwrap());
    [ids.next().unwrap(), ids.next().unwrap()]
}

#[test]
fn make_certs_gives_each_client_a_certificate_from_the_authority_and_keeps_keys_private() {
    use std::os::unix::fs::PermissionsExt;

    let certs = certificates("bench-certs", &["site-7", "ignition"]);
    for name in ["broker", "site-7", "ignition"] {
        let out = Command::new("openssl")
            .args(["verify", "-CAfile"])
            .arg(certs.path("ca.crt"))
            .arg(certs.path(&format!("{name}.crt")))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let subject = Command::new("openssl")
            .args(["x509", "-noout", "-subject", "-in"])
            .arg(certs.path(&format!("{name}.crt")))
            .output()
            .unwrap();
        let subject = String::from_utf8(subject.stdout).unwrap();
        assert!(
            subject.trim_end().ends_with(&format!("CN = {name}")),
            "{subject}"
        );
        let mode = |file: &str| {
            std::fs::metadata(certs.path(file))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&format!("{name}.key")), 0o600, "{name}.key");
        assert_eq!(mode(&format!("{name}.crt")), 0o644, "{name}.crt");
    }
    // The authority's key signed them and is gone: it's never in the
    // directory the broker reads.
    assert!(!certs.path("ca.key").exists());
    // The defaults weren't made, since clients were named.
    assert!(!certs.path("bench-1.crt").exists());
    assert!(!certs.path("host.crt").exists());
}

/// The authority's key is made in a directory of its own under TMPDIR, and
/// that directory goes once the certificates are signed.
#[test]
fn make_certs_leaves_the_authoritys_key_nowhere() {
    let tmp = Scratch::new("authority-tmp");
    std::fs::create_dir_all(&tmp.0).unwrap();
    let certs = Scratch::new("authority-certs");
    let out = Command::new(script("make-certs.sh"))
        .arg(&certs.0)
        .env("TMPDIR", &tmp.0)
        .output()
        .expect("scripts/make-certs.sh wouldn't run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(certs.path("ca.crt").exists());
    assert!(!certs.path("ca.key").exists());
    let left: Vec<_> = std::fs::read_dir(&tmp.0).unwrap().collect();
    assert!(left.is_empty(), "left in TMPDIR: {left:?}");
}

/// What openssl prints of a certificate's basic constraints, key usage and
/// extended key usage, a trimmed line each.
fn extensions(certs: &Scratch, name: &str) -> Vec<String> {
    let out = Command::new("openssl")
        .args([
            "x509",
            "-noout",
            "-ext",
            "basicConstraints,keyUsage,extendedKeyUsage",
            "-in",
        ])
        .arg(certs.path(&format!("{name}.crt")))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect()
}

/// Only the authority may sign certificates. A client certificate that could
/// would let its holder issue one for any name, `host` say, which the broker
/// would take as that user.
#[test]
fn make_certs_lets_only_the_authority_sign_and_gives_each_certificate_its_role() {
    let certs = certificates("bench-extensions", &["site-7", "argus-input"]);
    assert_eq!(
        extensions(&certs, "ca"),
        [
            "X509v3 Basic Constraints: critical",
            "CA:TRUE",
            "X509v3 Key Usage: critical",
            "Certificate Sign, CRL Sign",
        ]
    );
    assert_eq!(
        extensions(&certs, "broker"),
        [
            "X509v3 Basic Constraints: critical",
            "CA:FALSE",
            "X509v3 Key Usage: critical",
            "Digital Signature",
            "X509v3 Extended Key Usage:",
            "TLS Web Server Authentication",
        ]
    );
    for client in ["site-7", "argus-input"] {
        assert_eq!(
            extensions(&certs, client),
            [
                "X509v3 Basic Constraints: critical",
                "CA:FALSE",
                "X509v3 Key Usage: critical",
                "Digital Signature",
                "X509v3 Extended Key Usage:",
                "TLS Web Client Authentication",
            ],
            "{client}"
        );
    }
}

#[test]
fn make_certs_makes_the_site_and_the_host_by_default() {
    let certs = certificates("bench-certs", &[]);
    for file in [
        "ca.crt",
        "broker.crt",
        "broker.key",
        "bench-1.crt",
        "bench-1.key",
        "host.crt",
        "host.key",
    ] {
        assert!(certs.path(file).exists(), "{file}");
    }
    // Nothing left over from making them.
    let mut names: Vec<String> = std::fs::read_dir(&certs.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "bench-1.crt",
            "bench-1.key",
            "broker.crt",
            "broker.key",
            "ca.crt",
            "host.crt",
            "host.key"
        ]
    );
}

#[test]
fn make_certs_refuses_the_repository_a_used_directory_and_bad_names() {
    let inside = repo().join("target").join("governor-certs-refused");
    let _ = std::fs::remove_dir_all(&inside);
    let out = make_certs(&inside, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("inside the repository"));
    assert!(!inside.exists(), "a refused directory is never made");

    let certs = certificates("bench-certs", &[]);
    let before = std::fs::read(certs.path("ca.crt")).unwrap();
    let out = make_certs(&certs.0, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already holds an authority"));
    assert_eq!(
        std::fs::read(certs.path("ca.crt")).unwrap(),
        before,
        "the authority kept"
    );

    for name in ["broker", "ca", "a/b", "spaces in it", "x+y", ""] {
        let scratch = Scratch::new("bad-name");
        let out = make_certs(&scratch.0, &[name]);
        assert_eq!(out.status.code(), Some(2), "{name:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("can't be a client's name"),
            "{name:?}"
        );
        assert!(!scratch.0.exists(), "{name:?}: nothing made");
    }
}

#[test]
fn broker_sh_refuses_a_bad_port_and_a_directory_without_certificates() {
    let empty = Scratch::new("no-certs");
    std::fs::create_dir_all(&empty.0).unwrap();
    let run = |args: &[&str]| {
        Command::new(script("broker.sh"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let dir = empty.0.to_str().unwrap();
    let out = run(&[dir, "1883"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no ca.crt"));
    for port in ["0", "65536", "99999999", "88a", "-1"] {
        let out = run(&[dir, port]);
        assert_eq!(out.status.code(), Some(2), "{port}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("isn't a port"),
            "{port}"
        );
    }
    let out = run(&[empty.path("missing").to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("isn't a directory"));
    assert!(!empty.path("mosquitto.conf").exists(), "nothing written");
}

/// A set made before make-certs.sh deleted the authority's key still has it
/// beside the broker's: broker.sh won't run a broker that could read it.
#[test]
fn broker_sh_refuses_a_directory_that_holds_the_authoritys_key() {
    let certs = certificates("bench-old-set", &[]);
    std::fs::write(certs.path("ca.key"), "a key\n").unwrap();
    let mut child = Command::new(script("broker.sh"))
        .arg(&certs.0)
        .arg(free_port().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A broker that started anyway would never exit by itself.
    let started = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > NEVER {
            let _ = child.kill();
            let _ = child.wait();
            panic!("broker.sh ran a broker on a directory holding ca.key");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("holds the authority's key"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!certs.path("mosquitto.conf").exists(), "nothing written");
}

/// The certificates' path goes into the config through sed, where `&` stands
/// for the matched text, `|` ends the expression and `\` escapes, and the
/// config is read a line at a time. broker.sh refuses such a path before it
/// writes the config, rather than starting mosquitto on files that aren't
/// there.
#[test]
fn broker_sh_refuses_a_certificates_path_the_config_cant_carry() {
    let scratch = Scratch::new("bad-path");
    let log = Scratch::new("bad-path-log");
    std::fs::create_dir_all(&log.0).unwrap();
    for name in ["x&y", "x|y", "x\\y", "x\ny"] {
        let dir = scratch.0.join(name);
        let out = make_certs(&dir, &[]);
        assert!(
            out.status.success(),
            "{name:?}: make-certs.sh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = log.path("broker.log");
        let mut child = Command::new(script("broker.sh"))
            .arg(&dir)
            .arg(free_port().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .expect("scripts/broker.sh wouldn't run");
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > NEVER {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{name:?}: broker.sh started a broker on this path");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let said = std::fs::read_to_string(&stderr).unwrap();
        assert_eq!(status.code(), Some(2), "{name:?}: {said}");
        assert!(
            said.contains("which the config can't carry"),
            "{name:?}: {said}"
        );
        assert!(
            !dir.join("mosquitto.conf").exists(),
            "{name:?}: no config written"
        );
    }
}

/// mosquitto reads a file's path to the end of its line, so a space in the
/// certificates' path is fine, and broker.sh doesn't refuse it.
#[tokio::test]
async fn a_certificates_path_with_a_space_in_it_works() {
    let certs = certificates("with space", &[]);
    assert!(certs.0.to_str().unwrap().contains(' '));
    let broker = Broker::start(&certs);
    let config = client_config(&certs, &certs, "bench-1");
    let stream = tls::connect(broker.address, "127.0.0.1", config)
        .await
        .unwrap_or_else(|e| panic!("handshake: {e}\n{}", broker.log()));
    let (handle, mut events) =
        connection::spawn(Config::new("governor-test-space"), stream, clock()).unwrap();
    assert_eq!(
        first_event(&mut events).await,
        Event::Connected,
        "{}",
        broker.log()
    );
    handle.disconnect().await;
}
