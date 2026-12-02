//! The adapter's Sparkplug mode (`--sparkplug`): the adapter as an edge node
//! of its own, `argus-input` by default, over MQTT and TLS to the broker, so
//! its commands reach a Sparkplug primary host such as Ignition, which has
//! no command port. `governor_sparkplug::adapter`'s session makes every
//! decision; this module does the I/O it asks for:
//!
//! - it connects to the broker over TLS with the session's will (the
//!   NDEATH), taking the next bdSeq only once the TLS connection is up, so
//!   an attempt that never sends a CONNECT uses none; and it connects again
//!   a second or two after each connection ends;
//! - it hands the session what the broker delivers (the host's STATE and
//!   NCMDs), and does the session's actions in order: subscribe, publish,
//!   disconnect when the host goes offline;
//! - each command the filter fires is handed to the session at once, and
//!   goes out as one NDATA only if the node is born. Otherwise it's dropped
//!   and reported, never kept for later. Every wait here (connecting, the
//!   pause before connecting again, and the connection itself) answers
//!   commands as they come, so none waits on the network;
//! - when the adapter stops (the end of its input, or Ctrl-C), it publishes
//!   the NDEATH and disconnects, so the host hears of it at once rather than
//!   when the broker notices.
//!
//! The reading of stdin and the filter stay on a thread of their own, as in
//! the other modes: [`Commands::fire`] is how that thread hands a command
//! over and learns what became of it.

use std::fmt;
use std::future::Future;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_core::time::Instant;
use governor_mqtt::client::{Config as MqttConfig, Event as MqttEvent};
use governor_mqtt::connection::{self, Handle};
use governor_mqtt::packet::{QoS as MqttQoS, Will};
use governor_mqtt::tls;
use governor_sparkplug::adapter::{Action, Dropped, Event, Session};
use governor_sparkplug::session::{Message, QoS};
use governor_sparkplug::topic::Id;
use rustls::ClientConfig;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use crate::{Stop, Summary};

/// How long to wait for the broker's TCP and TLS handshakes.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait before connecting again, before the jitter.
const RETRY: Duration = Duration::from_secs(1);

/// The MQTT keepalive, and how long a PINGRESP may take: the broker
/// publishes the will of an adapter that died without a word within about
/// 8 s, as for the gateway.
const KEEP_ALIVE_S: u16 = 5;
const PINGRESP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a clean stop may take to publish the NDEATH and disconnect.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Where the adapter's node meets the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// The broker's IP address and port.
    pub broker: SocketAddr,
    /// The directory `scripts/make-certs.sh` made: `ca.crt`, and the node's
    /// `NODE.crt` and `NODE.key`.
    pub certs: PathBuf,
    pub group: Id,
    /// The node's edge node ID, and its certificate's name.
    pub node: Id,
    /// The host whose STATE must say online before the node is born.
    pub primary_host: Id,
}

impl Options {
    /// The node's TLS configuration, from the certificates in `certs`.
    pub fn tls(&self) -> Result<Arc<ClientConfig>, tls::Error> {
        let file = |name: &str| self.certs.join(name);
        let node = self.node.as_str();
        tls::client_config_from_files(
            &file("ca.crt"),
            &file(&format!("{node}.crt")),
            &file(&format!("{node}.key")),
        )
    }

    /// The MQTT client identifier: the group and the node, as the gateway
    /// makes its own.
    pub fn client_id(&self) -> String {
        format!("{}-{}", self.group.as_str(), self.node.as_str())
    }
}

/// Why a command fired wasn't sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotSent {
    /// The session dropped it.
    Dropped(Dropped),
    /// The uplink has stopped.
    Stopped,
}

impl fmt::Display for NotSent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dropped(Dropped::NotBorn) => {
                "while the node isn't born (no broker, or the host isn't online)"
            }
            Self::Dropped(Dropped::BadCommand) => "because no host could read its name",
            Self::Stopped => "because the uplink has stopped",
        })
    }
}

/// A command handed to the uplink, and where its outcome goes: the step's
/// sequence if it was published.
struct Fire {
    command: &'static str,
    outcome: oneshot::Sender<Result<u64, NotSent>>,
}

/// The reading thread's end of the uplink.
#[derive(Clone, Debug)]
pub struct Commands(mpsc::Sender<Fire>);

impl Commands {
    /// Hands `command` to the uplink and waits for what became of it: the
    /// step's sequence if it went out, or why it didn't. For a thread
    /// outside the runtime, such as the one reading stdin: it blocks, but
    /// only until the uplink has looked at the session, never on the
    /// network.
    pub fn fire(&self, command: &'static str) -> Result<u64, NotSent> {
        let (outcome, answer) = oneshot::channel();
        self.0
            .blocking_send(Fire { command, outcome })
            .map_err(|_| NotSent::Stopped)?;
        answer.blocking_recv().unwrap_or(Err(NotSent::Stopped))
    }

    /// The same, for a task on the runtime.
    pub async fn fire_async(&self, command: &'static str) -> Result<u64, NotSent> {
        let (outcome, answer) = oneshot::channel();
        self.0
            .send(Fire { command, outcome })
            .await
            .map_err(|_| NotSent::Stopped)?;
        answer.await.unwrap_or(Err(NotSent::Stopped))
    }
}

/// The uplink, ready to run, and the ends it hands back: the commands' and
/// the stop switch.
pub struct Uplink {
    broker: SocketAddr,
    tls: Arc<ClientConfig>,
    client_id: String,
    session: Session,
    commands: mpsc::Receiver<Fire>,
    stop: watch::Receiver<bool>,
    /// Whether the node was born when last looked at, so each change is
    /// logged once.
    was_born: bool,
}

/// How one connection ended.
enum Ended {
    /// It went down, or the host went offline: connect again.
    Down,
    /// The adapter is stopping.
    Stopped,
}

impl Uplink {
    /// An uplink for `session`, with the ends to fire commands through and
    /// to stop it. It does nothing until [`Uplink::run`].
    pub fn new(
        broker: SocketAddr,
        tls: Arc<ClientConfig>,
        client_id: String,
        session: Session,
    ) -> (Self, Commands, watch::Sender<bool>) {
        let (commands_tx, commands) = mpsc::channel(16);
        let (stop_tx, stop) = watch::channel(false);
        let uplink = Self {
            broker,
            tls,
            client_id,
            session,
            commands,
            stop,
            was_born: false,
        };
        (uplink, Commands(commands_tx), stop_tx)
    }

    /// Keeps the node on the broker until the stop switch is set or every
    /// [`Commands`] is gone. Each outage is logged once, not once per
    /// attempt.
    pub async fn run(mut self) {
        let mut outage_logged = false;
        loop {
            if *self.stop.borrow() {
                return;
            }
            let address = self.broker;
            let name = address.ip().to_string();
            let connecting = timeout(
                CONNECT_TIMEOUT,
                tls::connect(address, &name, self.tls.clone()),
            );
            tokio::pin!(connecting);
            let connected = loop {
                tokio::select! {
                    biased;
                    _ = self.stop.changed() => return,
                    connected = &mut connecting => break connected.unwrap_or_else(|_| {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "connecting timed out"))
                    }),
                    fire = self.commands.recv() => match fire {
                        Some(fire) => self.fire(fire, None).await,
                        None => return,
                    },
                }
            };
            match connected {
                Ok(stream) => {
                    outage_logged = false;
                    // The bdSeq is taken only now, for a connection that
                    // will send a CONNECT: Sparkplug counts CONNECTs, not
                    // attempts that never reach the broker.
                    let will = self.will();
                    let mut config = MqttConfig::new(self.client_id.clone());
                    config.keep_alive_s = KEEP_ALIVE_S;
                    config.pingresp_timeout = PINGRESP_TIMEOUT;
                    config.will = Some(will);
                    match connection::spawn(config, stream, mqtt_clock()) {
                        Ok((handle, events)) => {
                            if let Ended::Stopped = self.connection(handle, events).await {
                                return;
                            }
                        }
                        Err(e) => log(format_args!("can't connect to the broker: {e:?}")),
                    }
                }
                Err(e) if !outage_logged => {
                    log(format_args!(
                        "can't reach the broker at {}, trying every second or two: {e}",
                        self.broker
                    ));
                    outage_logged = true;
                }
                Err(_) => {}
            }
            self.session.handle(now_ms(), Event::ConnectionLost);
            self.note_birth();
            let retry = tokio::time::sleep(RETRY + jitter());
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    biased;
                    _ = self.stop.changed() => return,
                    _ = &mut retry => break,
                    fire = self.commands.recv() => match fire {
                        Some(fire) => self.fire(fire, None).await,
                        None => return,
                    },
                }
            }
        }
    }

    /// The will for the next connection: the session's NDEATH, with the
    /// bdSeq the connection's NBIRTH will carry.
    fn will(&mut self) -> Will {
        for action in self.session.handle(now_ms(), Event::Connect) {
            if let Action::Connect { will } = action {
                return Will {
                    topic: will.topic,
                    message: will.payload,
                    qos: mqtt_qos(will.qos),
                    retain: will.retain,
                };
            }
        }
        unreachable!("the session answers Connect with its will")
    }

    /// One connection, from the CONNECT until it ends.
    async fn connection(
        &mut self,
        handle: Handle,
        mut events: mpsc::UnboundedReceiver<MqttEvent>,
    ) -> Ended {
        loop {
            tokio::select! {
                biased;
                _ = self.stop.changed() => {
                    self.stopping(&handle).await;
                    return Ended::Stopped;
                }
                event = events.recv() => match event {
                    Some(MqttEvent::Connected) => {
                        log(format_args!("connected to the broker at {}", self.broker));
                        let actions = self.session.handle(now_ms(), Event::Connected);
                        self.act(actions, Some(&handle)).await;
                    }
                    Some(MqttEvent::Message(publish)) => {
                        let actions = self.session.handle(now_ms(), Event::Received {
                            topic: &publish.topic,
                            payload: &publish.payload,
                        });
                        self.act(actions, Some(&handle)).await;
                    }
                    Some(MqttEvent::Subscribed { results, .. }) => {
                        if results.contains(&None) {
                            log(format_args!(
                                "the broker refused a subscription: no host state or rebirth requests will arrive"
                            ));
                        }
                    }
                    Some(MqttEvent::Closed(why)) => {
                        log(format_args!("the connection to the broker ended: {why:?}"));
                        return Ended::Down;
                    }
                    Some(_) => {}
                    None => return Ended::Down,
                },
                fire = self.commands.recv() => match fire {
                    Some(fire) => self.fire(fire, Some(&handle)).await,
                    // Nothing can fire any more: the adapter is stopping.
                    None => {
                        self.stopping(&handle).await;
                        return Ended::Stopped;
                    }
                },
            }
        }
    }

    /// Hands a fired command to the session, does what it says, and answers
    /// the reading thread. With no connection, the session isn't born, so
    /// it only ever drops the command.
    async fn fire(&mut self, fire: Fire, handle: Option<&Handle>) {
        let actions = self.session.handle(now_ms(), Event::Fire(fire.command));
        let outcome = actions
            .iter()
            .find_map(|action| match action {
                Action::Stepped { sequence } => Some(Ok(*sequence)),
                Action::Dropped(why) => Some(Err(NotSent::Dropped(*why))),
                _ => None,
            })
            .unwrap_or(Err(NotSent::Stopped));
        // Published before the answer, so "sent" means handed to the MQTT
        // task, in order with everything else on the connection.
        self.act(actions, handle).await;
        let _ = fire.outcome.send(outcome);
    }

    /// The NDEATH, if the node is born, then a clean disconnect.
    async fn stopping(&mut self, handle: &Handle) {
        let actions = self.session.handle(now_ms(), Event::Shutdown);
        self.act(actions, Some(handle)).await;
        log(format_args!("left the broker"));
    }

    /// Does what the session asked, in order.
    async fn act(&mut self, actions: Vec<Action>, handle: Option<&Handle>) {
        for action in actions {
            match (action, handle) {
                // Only ever the answer to Connect, which `will` takes. The
                // outcome of a command is `fire`'s to report.
                (Action::Connect { .. } | Action::Stepped { .. } | Action::Dropped(_), _) => {}
                // A request that fails means the connection has gone, and
                // its Closed event is on its way.
                (Action::Subscribe { topic, qos }, Some(handle)) => {
                    let _ = handle.subscribe(&[(&topic, mqtt_qos(qos))]).await;
                }
                (
                    Action::Publish(Message {
                        topic,
                        payload,
                        qos,
                        retain,
                    }),
                    Some(handle),
                ) => {
                    let _ = handle
                        .publish(&topic, &payload, mqtt_qos(qos), retain)
                        .await;
                }
                (Action::Disconnect, Some(handle)) => handle.disconnect().await,
                (Action::Refused(why), _) => {
                    log(format_args!("refused a message from the broker: {why:?}"))
                }
                // Nothing to subscribe, publish or disconnect on.
                (Action::Subscribe { .. } | Action::Publish(_) | Action::Disconnect, None) => {}
            }
        }
        self.note_birth();
    }

    /// Logs the node being born, or no longer born, once per change.
    fn note_birth(&mut self) {
        let born = self.session.is_born();
        if born != std::mem::replace(&mut self.was_born, born) {
            if born {
                log(format_args!("born: commands go to the host as steps"));
            } else {
                log(format_args!(
                    "no longer born: commands are dropped until the host is online again"
                ));
            }
        }
    }
}

/// Runs the node: `uplink` (as [`Uplink::new`] makes it) on the current
/// runtime, and `read` on a plain thread with the commands' end, until
/// `read` returns or `interrupted` completes. Then the uplink stops,
/// publishing the NDEATH if the node is born, for at most [`STOP_TIMEOUT`].
/// Returns what `read` returned, or None if it was interrupted first.
///
/// A plain thread rather than the runtime's blocking pool: when interrupted,
/// `read` may still be waiting for a line on stdin, and the process ends
/// without it.
pub async fn serve<F, I>(
    uplink: (Uplink, Commands, watch::Sender<bool>),
    read: F,
    interrupted: I,
) -> Option<Result<Summary, Stop>>
where
    F: FnOnce(Commands) -> Result<Summary, Stop> + Send + 'static,
    I: Future<Output = ()>,
{
    let (uplink, commands, stop) = uplink;
    let uplink = tokio::spawn(uplink.run());
    let (done, reading) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = done.send(read(commands));
    });
    let result = tokio::select! {
        result = reading => result.ok(),
        () = interrupted => None,
    };
    stop.send_replace(true);
    if timeout(STOP_TIMEOUT, uplink).await.is_err() {
        log(format_args!("the uplink didn't finish in time"));
    }
    result
}

/// A line on stderr, as the rest of the adapter reports.
fn log(message: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "governor_input: {message}");
}

fn mqtt_qos(qos: QoS) -> MqttQoS {
    match qos {
        QoS::AtMostOnce => MqttQoS::AtMostOnce,
        QoS::AtLeastOnce => MqttQoS::AtLeastOnce,
    }
}

/// The MQTT task's clock, for its timers. Nothing here is a lease, so std's
/// monotonic clock does, as for the stand-in host.
fn mqtt_clock() -> impl connection::Clock {
    let start = std::time::Instant::now();
    move || Instant::ZERO.saturating_add(start.elapsed())
}

/// Milliseconds since the Unix epoch, for Sparkplug's timestamps.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Up to a second, so adapters that lost the broker together don't all
/// come back in the same instant.
fn jitter() -> Duration {
    let ms = getrandom::u32().unwrap_or(0) % 1000;
    Duration::from_millis(u64::from(ms))
}

/// Against the bench's broker: certificates from `scripts/make-certs.sh` for
/// the node and the host in a temporary directory, and mosquitto run by
/// `scripts/broker.sh` on a free loopback port, with the test playing the
/// primary host through `governor_mqtt`. They need mosquitto and openssl, and
/// say so if either is missing. Real time passes, as it must with a real
/// broker, but nothing sleeps: each step waits for what the broker delivers,
/// up to `NEVER`.
#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};

    use governor_sparkplug::adapter::Config;
    use governor_sparkplug::codec::Payload;
    use governor_sparkplug::input::{self, Birth, Step};
    use governor_sparkplug::metrics;
    use governor_sparkplug::state::State;

    use super::*;

    const NEVER: Duration = Duration::from_secs(10);
    const RUN: u64 = 0x0012_3456_789A_BCDE;
    const STATE: &str = "spBv1.0/STATE/host";
    const NCMD: &str = "spBv1.0/bench/NCMD/argus-input";
    const NODE: &str = "argus-input";

    fn script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts")
            .join(name)
    }

    /// Certificates for the node and the host, and the broker, removed and
    /// stopped when dropped.
    struct Bench {
        dir: PathBuf,
        broker: Option<Child>,
        address: SocketAddr,
    }

    impl Bench {
        /// The certificates and the broker, started.
        fn start() -> Self {
            let mut bench = Self::certificates();
            bench.start_broker();
            bench
        }

        /// The certificates and a free port for the broker, not yet started.
        fn certificates() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "governor-input-sparkplug-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let made = Command::new(script("make-certs.sh"))
                .arg(&dir)
                .args([NODE, "host"])
                .output()
                .expect("scripts/make-certs.sh wouldn't run");
            assert!(
                made.status.success(),
                "make-certs.sh failed (it needs openssl: sudo apt install openssl): {}",
                String::from_utf8_lossy(&made.stderr)
            );
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .unwrap()
                .port();
            Self {
                dir,
                broker: None,
                address: SocketAddr::from(([127, 0, 0, 1], port)),
            }
        }

        /// Starts the broker on the bench's port, and waits for it to listen.
        fn start_broker(&mut self) {
            let broker = Command::new(script("broker.sh"))
                .arg(&self.dir)
                .arg(self.address.port().to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(self.dir.join("broker.log")).unwrap())
                .spawn()
                .expect("scripts/broker.sh wouldn't run");
            self.broker = Some(broker);
            let started = std::time::Instant::now();
            while std::net::TcpStream::connect(self.address).is_err() {
                if let Some(Ok(Some(status))) = self.broker.as_mut().map(Child::try_wait) {
                    panic!(
                        "the broker stopped ({status}); it needs mosquitto: sudo apt install \
                         mosquitto, then sudo systemctl disable --now mosquitto\n{}",
                        self.log()
                    );
                }
                assert!(started.elapsed() < NEVER, "no broker:\n{}", self.log());
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Stops the broker, at once and without a word to its clients.
        fn stop_broker(&mut self) {
            if let Some(mut broker) = self.broker.take() {
                let _ = broker.kill();
                let _ = broker.wait();
            }
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("broker.log")).unwrap_or_default()
        }

        fn options(&self) -> Options {
            Options {
                broker: self.address,
                certs: self.dir.clone(),
                group: Id::new("bench").unwrap(),
                node: Id::new(NODE).unwrap(),
                primary_host: Id::new("host").unwrap(),
            }
        }

        fn tls(&self, client: &str) -> Arc<ClientConfig> {
            tls::client_config_from_files(
                &self.dir.join("ca.crt"),
                &self.dir.join(format!("{client}.crt")),
                &self.dir.join(format!("{client}.key")),
            )
            .unwrap()
        }

        /// The test's primary host, connected and subscribed to the group's
        /// messages, its STATE not yet published.
        async fn host(&self) -> Host {
            let stream = tls::connect(self.address, "127.0.0.1", self.tls("host"))
                .await
                .unwrap();
            let (handle, events) =
                connection::spawn(MqttConfig::new("test-host"), stream, mqtt_clock()).unwrap();
            let mut host = Host { handle, events };
            assert!(matches!(host.event().await, MqttEvent::Connected));
            host.handle
                .subscribe(&[("spBv1.0/bench/#", MqttQoS::AtLeastOnce)])
                .await
                .unwrap();
            assert!(matches!(host.event().await, MqttEvent::Subscribed { .. }));
            host
        }

        /// The node's uplink, running, with its options from the bench, as
        /// `main` makes it.
        fn node(&self) -> Node {
            let options = self.options();
            let session = Session::new(Config {
                group: options.group.clone(),
                edge_node: options.node.clone(),
                primary_host: Some(options.primary_host.clone()),
                run_nonce: RUN,
            });
            let tls = options.tls().expect("the node's certificates");
            let (uplink, commands, stop) =
                Uplink::new(options.broker, tls, options.client_id(), session);
            Node {
                commands,
                stop,
                task: tokio::spawn(uplink.run()),
            }
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            if let Some(broker) = &mut self.broker {
                let _ = broker.kill();
                let _ = broker.wait();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Turns away the first `attempts` connections to `address`, before the
    /// broker listens there: each TCP connection is taken and closed at
    /// once, so its TLS handshake fails and no MQTT CONNECT is ever sent.
    async fn turn_away(address: SocketAddr, attempts: usize) {
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        for _ in 0..attempts {
            let (stream, _) = timeout(NEVER, listener.accept())
                .await
                .expect("no attempt to connect in time")
                .unwrap();
            drop(stream);
        }
    }

    struct Node {
        commands: Commands,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Node {
        async fn fire(&self, command: &'static str) -> Result<u64, NotSent> {
            timeout(NEVER, self.commands.fire_async(command))
                .await
                .expect("no answer to a command")
        }

        async fn stop(self) {
            self.stop.send_replace(true);
            timeout(NEVER, self.task)
                .await
                .expect("the uplink didn't end")
                .unwrap();
        }
    }

    struct Host {
        handle: Handle,
        events: mpsc::UnboundedReceiver<MqttEvent>,
    }

    impl Host {
        async fn event(&mut self) -> MqttEvent {
            timeout(NEVER, self.events.recv())
                .await
                .expect("nothing from the broker in time")
                .expect("the host's connection ended")
        }

        /// The next message from the node, as its kind and payload. The
        /// host's own NCMDs come back to it too, and are skipped.
        async fn next(&mut self) -> (String, Payload) {
            loop {
                if let MqttEvent::Message(publish) = self.event().await {
                    let mut parts = publish.topic.split('/');
                    let kind = parts.nth(2).unwrap().to_owned();
                    assert_eq!(parts.next(), Some(NODE), "{}", publish.topic);
                    if kind != "NCMD" {
                        return (kind, Payload::decode(&publish.payload).unwrap());
                    }
                }
            }
        }

        async fn expect(&mut self, kind: &str) -> Payload {
            let (got, payload) = self.next().await;
            assert_eq!(got, kind, "{payload:?}");
            payload
        }

        /// The next NBIRTH, as its bdSeq and what it says.
        async fn birth(&mut self) -> (u8, Birth) {
            let payload = self.expect("NBIRTH").await;
            let birth = input::read_birth(&payload).expect("a birth the host can read");
            (metrics::read_bd_seq(&payload).expect("a bdSeq"), birth)
        }

        async fn step(&mut self) -> Step {
            let payload = self.expect("NDATA").await;
            input::read_step(&payload).expect("a step the host can read")
        }

        async fn state(&mut self, online: bool) {
            let state = State {
                online,
                timestamp: now_ms(),
            };
            self.handle
                .publish(STATE, &state.encode(), MqttQoS::AtLeastOnce, true)
                .await
                .unwrap();
        }
    }

    fn step(sequence: u64, command: &str) -> Step {
        Step {
            run_nonce: RUN,
            sequence,
            command: command.into(),
        }
    }

    #[tokio::test]
    async fn once_the_host_is_online_each_command_goes_out_as_the_next_step() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        host.state(true).await;
        let node = bench.node();

        let birth = Birth {
            run_nonce: RUN,
            last_sequence: None,
        };
        assert_eq!(host.birth().await, (0, birth));
        assert_eq!(node.fire("real-up").await, Ok(1));
        assert_eq!(node.fire("reactive-down").await, Ok(2));
        assert_eq!(host.step().await, step(1, "real-up"));
        assert_eq!(host.step().await, step(2, "reactive-down"));

        // A rebirth request: the same connection's bdSeq, and the last step.
        host.handle
            .publish(
                NCMD,
                &metrics::rebirth_command(now_ms()).encode(),
                MqttQoS::AtLeastOnce,
                false,
            )
            .await
            .unwrap();
        let birth = Birth {
            run_nonce: RUN,
            last_sequence: Some(2),
        };
        assert_eq!(host.birth().await, (0, birth));
        assert_eq!(node.fire("real-down").await, Ok(3));
        assert_eq!(host.step().await, step(3, "real-down"));

        // A clean stop: the NDEATH with the birth's bdSeq, then nothing
        // more is sent.
        let commands = node.commands.clone();
        node.stop().await;
        let death = host.expect("NDEATH").await;
        assert_eq!(metrics::read_bd_seq(&death), Some(0));
        assert_eq!(commands.fire_async("real-up").await, Err(NotSent::Stopped));
    }

    #[tokio::test]
    async fn a_command_fired_before_the_host_is_online_is_dropped_never_queued() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let node = bench.node();
        // Before it has connected, and then connected but waiting.
        assert_eq!(
            node.fire("real-up").await,
            Err(NotSent::Dropped(Dropped::NotBorn))
        );
        tokio::task::spawn_blocking({
            let bench_log = bench.dir.join("broker.log");
            move || {
                let started = std::time::Instant::now();
                while !std::fs::read_to_string(&bench_log)
                    .unwrap_or_default()
                    .contains("as bench-argus-input")
                {
                    assert!(started.elapsed() < NEVER, "the node never connected");
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        })
        .await
        .unwrap();
        for command in ["real-down", "reactive-up", "reactive-down"] {
            assert_eq!(
                node.fire(command).await,
                Err(NotSent::Dropped(Dropped::NotBorn))
            );
        }

        // Born: nothing before the NBIRTH, which says no step was sent, and
        // the first step after it is the run's first.
        host.state(true).await;
        let birth = Birth {
            run_nonce: RUN,
            last_sequence: None,
        };
        assert_eq!(host.birth().await, (0, birth));
        assert_eq!(node.fire("real-up").await, Ok(1));
        assert_eq!(host.step().await, step(1, "real-up"));
        node.stop().await;
    }

    #[tokio::test]
    async fn when_the_host_goes_offline_the_node_dies_drops_commands_and_is_born_again() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        host.state(true).await;
        let node = bench.node();
        host.birth().await;
        assert_eq!(node.fire("real-up").await, Ok(1));
        assert_eq!(host.step().await, step(1, "real-up"));

        host.state(false).await;
        let death = host.expect("NDEATH").await;
        assert_eq!(metrics::read_bd_seq(&death), Some(0));
        assert_eq!(
            node.fire("real-up").await,
            Err(NotSent::Dropped(Dropped::NotBorn))
        );

        // Back online: born again on a new connection, the NBIRTH saying
        // the last step sent, and the next step after it.
        host.state(true).await;
        let birth = Birth {
            run_nonce: RUN,
            last_sequence: Some(1),
        };
        assert_eq!(host.birth().await, (1, birth));
        assert_eq!(node.fire("reactive-up").await, Ok(2));
        assert_eq!(host.step().await, step(2, "reactive-up"));
        node.stop().await;
    }

    #[tokio::test]
    async fn a_command_fired_once_the_connection_has_dropped_is_dropped_not_reported_sent() {
        let mut bench = Bench::start();
        let mut host = bench.host().await;
        host.state(true).await;
        let node = bench.node();
        host.birth().await;
        assert_eq!(node.fire("real-up").await, Ok(1));
        assert_eq!(host.step().await, step(1, "real-up"));

        // The broker goes while the node is born. Until the node hears its
        // connection end, a command may still go out on it; from then on,
        // through the pause before it tries again, nothing can carry one,
        // so each is dropped rather than reported sent.
        bench.stop_broker();
        timeout(NEVER, async {
            loop {
                match node.fire("real-down").await {
                    Err(NotSent::Dropped(Dropped::NotBorn)) => return,
                    Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                    other => panic!("{other:?}"),
                }
            }
        })
        .await
        .expect("commands were still reported sent with no connection to carry them");
        assert_eq!(
            node.fire("reactive-up").await,
            Err(NotSent::Dropped(Dropped::NotBorn))
        );
        node.stop().await;
    }

    #[tokio::test]
    async fn attempts_that_never_send_a_connect_take_no_bdseq() {
        // Sparkplug's bdSeq counts MQTT CONNECTs (tck-id-topics-nbirth-
        // bdseq-increment): attempts that end before one take none.
        let mut bench = Bench::certificates();
        let node = bench.node();
        turn_away(bench.address, 2).await;
        bench.start_broker();
        let mut host = bench.host().await;
        host.state(true).await;
        let birth = Birth {
            run_nonce: RUN,
            last_sequence: None,
        };
        assert_eq!(host.birth().await, (0, birth));
        node.stop().await;
    }

    #[tokio::test]
    async fn a_command_is_answered_at_once_while_the_broker_keeps_the_node_waiting() {
        // A port that takes the TCP connection and then says nothing, so the
        // TLS handshake hangs until the connect timeout.
        let bench = Bench::start();
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let options = Options {
            broker: silent.local_addr().unwrap(),
            ..bench.options()
        };
        let session = Session::new(Config {
            group: options.group.clone(),
            edge_node: options.node.clone(),
            primary_host: Some(options.primary_host.clone()),
            run_nonce: RUN,
        });
        let (uplink, commands, stop) = Uplink::new(
            options.broker,
            options.tls().unwrap(),
            options.client_id(),
            session,
        );
        let task = tokio::spawn(uplink.run());
        for _ in 0..3 {
            let answer = timeout(Duration::from_millis(500), commands.fire_async("real-up"))
                .await
                .expect("a command waited on the network");
            assert_eq!(answer, Err(NotSent::Dropped(Dropped::NotBorn)));
        }
        // From a thread outside the runtime, as `main` fires them, joined
        // without blocking the runtime the uplink runs on.
        let fired = std::thread::spawn({
            let commands = commands.clone();
            move || commands.fire("real-down")
        });
        let fired = timeout(
            NEVER,
            tokio::task::spawn_blocking(move || fired.join().unwrap()),
        )
        .await
        .expect("a command fired from a thread waited too long")
        .unwrap();
        assert_eq!(fired, Err(NotSent::Dropped(Dropped::NotBorn)));
        stop.send_replace(true);
        timeout(NEVER, task)
            .await
            .expect("the uplink didn't stop while connecting")
            .unwrap();
        drop(silent);
    }

    /// The uplink's three ends, from the bench, as `main` makes them.
    fn uplink(bench: &Bench) -> (Uplink, Commands, watch::Sender<bool>) {
        let options = bench.options();
        let session = Session::new(Config {
            group: options.group.clone(),
            edge_node: options.node.clone(),
            primary_host: Some(options.primary_host.clone()),
            run_nonce: RUN,
        });
        Uplink::new(
            options.broker,
            options.tls().unwrap(),
            options.client_id(),
            session,
        )
    }

    #[tokio::test]
    async fn at_the_end_of_its_input_the_node_publishes_its_ndeath_and_gives_the_summary() {
        use governor_intent::{Intent, Params};

        let bench = Bench::start();
        let mut host = bench.host().await;
        host.state(true).await;
        // 50 bins for Up: with a 30-bin wait, it fires at bins 19 and 49.
        let mut frame = [0.1 / 3.0; 4];
        frame[Intent::Up.class()] = 0.9;
        let [a, b, c, d] = frame;
        let input = format!(
            "priors 0.25 0.25 0.25 0.25\n{}",
            format!("frame {a} {b} {c} {d}\n").repeat(50)
        );
        let params = Params {
            wait_bins: 30,
            ..Params::default()
        };
        // The input is read only once the node is born, so its commands
        // aren't dropped.
        let (go, born) = std::sync::mpsc::channel::<()>();
        let read = move |commands: Commands| {
            born.recv().unwrap();
            let (mut out, mut log) = (Vec::new(), Vec::new());
            crate::run_with(input.as_bytes(), params, &mut out, &mut log, |fired| {
                Some(
                    commands
                        .fire(fired.intent.command())
                        .map(|sequence| format!("sent as step {sequence}"))
                        .map_err(|why| why.to_string()),
                )
            })
        };
        let served = tokio::spawn(serve(uplink(&bench), read, std::future::pending()));

        assert_eq!(host.birth().await.0, 0);
        go.send(()).unwrap();
        assert_eq!(host.step().await, step(1, "real-up"));
        assert_eq!(host.step().await, step(2, "real-up"));
        let death = host.expect("NDEATH").await;
        assert_eq!(metrics::read_bd_seq(&death), Some(0));
        let summary = timeout(NEVER, served)
            .await
            .expect("serve didn't return")
            .unwrap()
            .expect("not interrupted")
            .expect("a summary");
        assert_eq!((summary.bins, summary.commands, summary.unsent), (50, 2, 0));
    }

    #[tokio::test]
    async fn an_interrupted_node_publishes_its_ndeath_and_gives_no_summary() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        host.state(true).await;
        // Input that never comes, as from a decoder that has gone quiet.
        let (_never, quiet) = std::sync::mpsc::channel::<()>();
        let read = move |_: Commands| {
            let _ = quiet.recv();
            Ok(Summary::default())
        };
        let (interrupt, interrupted) = oneshot::channel::<()>();
        let served = tokio::spawn(serve(uplink(&bench), read, async {
            let _ = interrupted.await;
        }));

        assert_eq!(host.birth().await.0, 0);
        interrupt.send(()).unwrap();
        // Well within STOP_TIMEOUT: the uplink is told to stop, rather than
        // left to notice when serve gives up on it and drops the switch.
        let result = timeout(STOP_TIMEOUT / 2, served)
            .await
            .expect("serve didn't stop the uplink at once")
            .unwrap();
        assert!(result.is_none(), "{result:?}");
        let death = host.expect("NDEATH").await;
        assert_eq!(metrics::read_bd_seq(&death), Some(0));
    }

    #[test]
    fn the_node_reads_its_own_certificates_and_names_itself_after_the_group() {
        let bench = Bench::start();
        let options = bench.options();
        assert!(options.tls().is_ok());
        assert_eq!(options.client_id(), "bench-argus-input");
        let missing = Options {
            node: Id::new("argus-other").unwrap(),
            ..options
        };
        let error = missing.tls().unwrap_err().to_string();
        assert!(error.contains("argus-other.crt"), "{error}");
    }

    #[test]
    fn why_a_command_wasnt_sent_reads_after_not_sent() {
        assert_eq!(
            NotSent::Dropped(Dropped::NotBorn).to_string(),
            "while the node isn't born (no broker, or the host isn't online)"
        );
        assert_eq!(
            NotSent::Stopped.to_string(),
            "because the uplink has stopped"
        );
    }
}
