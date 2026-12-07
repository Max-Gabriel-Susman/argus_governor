//! The Sparkplug B uplink, the gateway's default: the gateway as an edge
//! node, over MQTT and TLS to a broker, with the primary host on the far
//! side of it. `governor_sparkplug`'s session makes every decision; this
//! module does the I/O it asks for:
//!
//! - it connects to the broker over TLS with the session's will (the
//!   NDEATH), taking the next bdSeq only once the TLS connection is up, so
//!   an attempt that never sends a CONNECT uses none; and it connects again
//!   a second or two after each connection ends;
//! - it hands the session what the broker delivers (the host's STATE and
//!   NCMDs), and does the session's actions in order: subscribe, publish,
//!   send everything unacknowledged again after each NBIRTH, hand a whole
//!   lease to the control loop stamped with when it arrived, delete
//!   acknowledged records, and disconnect when the host goes offline;
//! - while the session is born, it sends the store's records as NDATA, at
//!   most 500 a second, as the JSON-lines link does; while it isn't, they
//!   stay in the store;
//! - when the gateway stops, it publishes the NDEATH and disconnects, so the
//!   host hears of it at once rather than when the broker notices.
//!
//! The session waits for the primary host's STATE to say online before the
//! NBIRTH, and takes commands only once born, so a lease reaches the control
//! loop only while the host says it's online. There's no acknowledgment
//! timeout as on the JSON-lines link: a host that dies leaves its offline
//! will as its STATE, and a host that stops renewing lets the lease lapse,
//! which is the fail-safe behavior either way.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_core::lease::{BootNonce, IssuerId, Lease};
use governor_core::link::{
    Action as LinkAction, Config as LinkConfig, Event as LinkEvent, State as LinkState,
};
use governor_core::units::{Vars, Watts};
use governor_mqtt::client::{Config as MqttConfig, Event as MqttEvent};
use governor_mqtt::connection::{self, Handle};
use governor_mqtt::packet::{QoS as MqttQoS, Will};
use governor_mqtt::tls;
use governor_sparkplug::metrics;
use governor_sparkplug::session::{Action, Event, Message, QoS, Session};
use governor_uplink::Sample;
use rustls::ClientConfig;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout_at;
use tracing::{info, warn};

use crate::clock::Clock;
use crate::health::Meter;
use crate::link::{self, Received, settle, sleep_until, tokio_deadline};
use crate::telemetry::Telemetry;

/// The link's timings: the JSON-lines link's, but without its
/// acknowledgment timeout, since the host's STATE tells of a dead host here.
const CONFIG: LinkConfig = LinkConfig {
    ack_timeout: None,
    ..link::CONFIG
};

/// The MQTT keepalive, and how long a PINGRESP may take. The broker takes a
/// connection that has been quiet for one and a half keepalives as dead and
/// publishes its will, so the host hears of a gateway that died without a
/// word within about 8 s. The gateway pings, too, once it has heard nothing
/// for a keepalive, so a link that drops packets without closing ends the
/// session about 7 s after the broker was last heard.
const KEEP_ALIVE_S: u16 = 5;
const PINGRESP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a clean stop may take to publish the NDEATH and disconnect.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Uplink {
    pub broker: SocketAddr,
    pub tls: Arc<ClientConfig>,
    /// The MQTT client identifier, unique at the broker.
    pub client_id: String,
    pub session: Session,
    /// The control loop's clock, to stamp each lease as it arrives.
    pub clock: Clock,
    /// The last lease sequence the controller accepted, for each NBIRTH.
    pub last_sequence: watch::Receiver<Option<u32>>,
    pub leases: mpsc::Sender<Received>,
    pub samples: mpsc::Receiver<Sample>,
    /// Set when the gateway is stopping.
    pub stop: watch::Receiver<bool>,
    /// For the health reports: the lease from the control loop, and the
    /// replay rate.
    pub health: Meter,
}

/// How one connection ended.
enum Ended {
    /// It went down, or the host went offline: connect again.
    Down,
    /// The gateway is stopping, or the control loop has.
    Stopped,
}

impl Uplink {
    /// Keeps the uplink up until the gateway stops. Each outage is logged
    /// once, not once per attempt.
    pub async fn run(mut self, mut telemetry: Telemetry) {
        let mut rules = link::rules(CONFIG);
        loop {
            if *self.stop.borrow() {
                return;
            }
            match rules.poll(self.clock.now()) {
                Some(LinkAction::Connect) => {
                    let deadline = rules.deadline().expect("connecting has a deadline");
                    let address = self.broker;
                    let name = address.ip().to_string();
                    let connect = tls::connect(address, &name, self.tls.clone());
                    match timeout_at(tokio_deadline(&self.clock, deadline), connect).await {
                        Ok(Ok(stream)) => {
                            let now = self.clock.now();
                            rules.handle(now, LinkEvent::Connected);
                            // The session here sends the NBIRTH, once the
                            // host is online.
                            let _ = rules.poll(now);
                            // The bdSeq is taken only now, for a connection
                            // that will send a CONNECT: Sparkplug counts
                            // CONNECTs, not attempts that never reach the
                            // broker.
                            let will = self.will();
                            let mut config = MqttConfig::new(self.client_id.clone());
                            config.keep_alive_s = KEEP_ALIVE_S;
                            config.pingresp_timeout = PINGRESP_TIMEOUT;
                            config.will = Some(will);
                            let ended =
                                match connection::spawn(config, stream, mqtt_clock(self.clock)) {
                                    Ok((handle, events)) => {
                                        self.connection(&mut rules, handle, events, &mut telemetry)
                                            .await
                                    }
                                    Err(e) => {
                                        warn!("can't connect to the broker: {e:?}");
                                        Ended::Down
                                    }
                                };
                            self.health.dropped();
                            if let Ended::Stopped = ended {
                                return;
                            }
                            // The connection is over, and its end was
                            // logged: the rules back off.
                            let now = self.clock.now();
                            rules.handle(now, LinkEvent::Closed);
                            let _ = rules.poll(now);
                        }
                        Ok(Err(e)) => {
                            let now = self.clock.now();
                            rules.handle(now, LinkEvent::Unreachable);
                            if let Some(LinkAction::Close { log: true, .. }) = rules.poll(now) {
                                warn!(broker = %self.broker, "can't reach the broker, trying every second or two: {e}");
                            }
                        }
                        Err(_) => {
                            let now = self.clock.now().max(deadline);
                            if let Some(LinkAction::Close { log: true, .. }) = rules.poll(now) {
                                warn!(broker = %self.broker, "can't reach the broker, trying every second or two: connecting timed out");
                            }
                        }
                    }
                    self.session.handle(now_ms(), Event::ConnectionLost);
                }
                // Only a connection asks for the rest, and `connection`
                // takes them.
                Some(_) => {}
                None => {
                    // Backing off: wait before trying again, still keeping
                    // every sample.
                    let deadline = rules.deadline();
                    tokio::select! {
                        biased;
                        _ = self.stop.changed() => return,
                        _ = sleep_until(&self.clock, deadline) => {}
                        sample = self.samples.recv() => match sample {
                            Some(sample) => {
                                telemetry.record(sample);
                                settle().await;
                            }
                            None => return,
                        },
                    }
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
        rules: &mut governor_core::link::Session,
        handle: Handle,
        mut events: mpsc::UnboundedReceiver<MqttEvent>,
        telemetry: &mut Telemetry,
    ) -> Ended {
        loop {
            // The link's rules stream once the session is born, and the
            // first health report goes with the first sends. A session that
            // dies disconnects (Sparkplug has a node leave when its primary
            // host goes offline), so a birth is once a connection and the
            // rules never need telling of a death.
            if rules.state() == LinkState::Birth && self.session.is_born() {
                rules.handle(self.clock.now(), LinkEvent::Born);
                self.health.connected();
            }
            while let Some(action) = rules.poll(self.clock.now()) {
                match action {
                    LinkAction::Send { max } => {
                        for _ in 0..max {
                            let Some(out) = telemetry.next_to_send() else {
                                break;
                            };
                            let record = metrics::Telemetry {
                                stream: telemetry.stream(),
                                sequence: out.record.sequence,
                                historical: out.historical,
                                lost: telemetry.lost(),
                                sample: out.record.payload,
                            };
                            let actions = self.handle(Event::Send(&record));
                            // A record that can't go now goes again after the
                            // next NBIRTH, since it's still unacknowledged.
                            self.act(actions, None, &handle, telemetry).await;
                            // Nothing waits on an acknowledgment here, so the
                            // rules aren't told of the send.
                            if out.replay {
                                self.health.replayed();
                            }
                        }
                    }
                    LinkAction::Report => {
                        let report = self.health.report(telemetry);
                        let actions = self.handle(Event::Report(&report));
                        self.act(actions, None, &handle, telemetry).await;
                    }
                    // Without an ack timeout, the rules never end a
                    // connection themselves; the broker's side does.
                    LinkAction::Close { .. } => return Ended::Down,
                    LinkAction::Connect | LinkAction::SendBirth => {}
                }
            }
            let deadline = rules.deadline();
            tokio::select! {
                // Stopping first, then the broker, then sends, then new
                // samples: when the store is slow, it's telemetry that
                // waits, not leases.
                biased;
                _ = self.stop.changed() => {
                    self.stopping(&handle, telemetry).await;
                    return Ended::Stopped;
                }
                event = events.recv() => match event {
                    Some(MqttEvent::Connected) => {
                        info!(broker = %self.broker, unacknowledged = telemetry.pending(), "connected to the broker");
                        let actions = self.handle(Event::Connected);
                        if !self.act(actions, None, &handle, telemetry).await {
                            return Ended::Stopped;
                        }
                    }
                    Some(MqttEvent::Message(publish)) => {
                        // Stamped here, as it comes off the wire, and not
                        // when the control loop takes it from the channel.
                        let at = self.clock.now();
                        let actions = self.handle(Event::Received {
                            topic: &publish.topic,
                            payload: &publish.payload,
                        });
                        if !self.act(actions, Some(at), &handle, telemetry).await {
                            return Ended::Stopped;
                        }
                    }
                    Some(MqttEvent::Subscribed { results, .. }) => {
                        if results.contains(&None) {
                            warn!("the broker refused a subscription: no commands or host state will arrive");
                        }
                    }
                    Some(MqttEvent::Closed(why)) => {
                        warn!(reason = ?why, "the connection to the broker ended");
                        return Ended::Down;
                    }
                    Some(_) => {}
                    None => return Ended::Down,
                },
                _ = sleep_until(&self.clock, deadline) => {}
                sample = self.samples.recv() => match sample {
                    Some(sample) => {
                        telemetry.record(sample);
                        settle().await;
                    }
                    // The control loop has stopped.
                    None => {
                        self.stopping(&handle, telemetry).await;
                        return Ended::Stopped;
                    }
                },
            }
        }
    }

    /// Hands the session an event, telling it first which lease the
    /// controller last took, for any NBIRTH it publishes.
    fn handle(&mut self, event: Event<'_>) -> Vec<Action> {
        self.session
            .set_last_lease_sequence(*self.last_sequence.borrow());
        self.session.handle(now_ms(), event)
    }

    /// The NDEATH, if the session is born, then a clean disconnect.
    async fn stopping(&mut self, handle: &Handle, telemetry: &mut Telemetry) {
        let actions = self.handle(Event::Shutdown);
        self.act(actions, None, handle, telemetry).await;
        info!("left the broker");
    }

    /// Does what the session asked, in order. `at` is when the message that
    /// led to them arrived. Returns false if the control loop has stopped.
    async fn act(
        &mut self,
        actions: Vec<Action>,
        at: Option<governor_core::time::Instant>,
        handle: &Handle,
        telemetry: &mut Telemetry,
    ) -> bool {
        for action in actions {
            match action {
                // Only ever the answer to Connect, which `will` takes.
                Action::Connect { .. } => {}
                // A request that fails means the connection has gone, and
                // its Closed event is on its way.
                Action::Subscribe { topic, qos } => {
                    let _ = handle.subscribe(&[(&topic, mqtt_qos(qos))]).await;
                }
                Action::Publish(Message {
                    topic,
                    payload,
                    qos,
                    retain,
                }) => {
                    let _ = handle
                        .publish(&topic, &payload, mqtt_qos(qos), retain)
                        .await;
                }
                Action::ResendUnacknowledged => {
                    info!(
                        unacknowledged = telemetry.pending(),
                        "born: sending everything unacknowledged again"
                    );
                    telemetry.reconnected();
                }
                Action::Lease(lease) => {
                    let lease = Lease {
                        issuer: IssuerId(lease.issuer),
                        boot_nonce: BootNonce(lease.boot_nonce),
                        sequence: lease.sequence,
                        setpoint: Watts(lease.setpoint_w),
                        reactive: Vars(lease.setpoint_var),
                        duration: Duration::from_millis(lease.duration_ms.into()),
                    };
                    let at = at.unwrap_or_else(|| self.clock.now());
                    if self.leases.send(Received { lease, at }).await.is_err() {
                        return false;
                    }
                }
                Action::Ack { through } => {
                    telemetry.ack(through);
                    self.health.acked();
                    settle().await;
                }
                Action::Disconnect => handle.disconnect().await,
                Action::Refused(why) => warn!(?why, "refused a message from the broker"),
            }
        }
        true
    }
}

fn mqtt_qos(qos: QoS) -> MqttQoS {
    match qos {
        QoS::AtMostOnce => MqttQoS::AtMostOnce,
        QoS::AtLeastOnce => MqttQoS::AtLeastOnce,
    }
}

/// The MQTT task's clock: the control loop's, so its timers and the leases
/// count the same time.
fn mqtt_clock(clock: Clock) -> impl connection::Clock {
    move || clock.now()
}

/// Milliseconds since the Unix epoch, for Sparkplug's timestamps.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Against the bench's broker: certificates from `scripts/make-certs.sh` in a
/// temporary directory, and mosquitto run by `scripts/broker.sh` on a free
/// loopback port, with the test playing the primary host through
/// `governor_mqtt`. They need mosquitto and openssl, and say so if either is
/// missing. Real time passes, as it must with a real broker, but nothing
/// sleeps: each step waits for what the broker delivers, up to `NEVER`.
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};

    use governor_mqtt::client::Config as MqttConfig;
    use governor_mqtt::packet::Publish;
    use governor_sparkplug::codec::Payload;
    use governor_sparkplug::session::Config;
    use governor_sparkplug::state::State;
    use governor_sparkplug::topic::Id;

    use super::*;
    use governor_uplink::{Health, LeaseState};
    use tokio::time::timeout;

    use crate::health::ControlHealth;
    use crate::store::Store;
    use crate::telemetry::{Backlog, Behind};

    const NEVER: Duration = Duration::from_secs(10);
    const NONCE: u64 = 77;
    const STREAM: u64 = 5;
    const STATE: &str = "spBv1.0/STATE/host";
    const NCMD: &str = "spBv1.0/bench/NCMD/bench-1";

    fn script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts")
            .join(name)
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

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port()
    }

    /// Certificates for the site and the host, and the broker, removed and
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
            for _ in 0..TRIES {
                match bench.launch_broker() {
                    Start::Running => return bench,
                    // Nothing has the port yet, so take another.
                    Start::PortTaken => bench.address.set_port(free_port()),
                    Start::Stopped(status) => bench.stopped(status),
                }
            }
            panic!("another process took the broker's port {TRIES} times running");
        }

        /// The certificates and a free port for the broker, not yet started.
        fn certificates() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "governor-gateway-sparkplug-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let made = Command::new(script("make-certs.sh"))
                .arg(&dir)
                .output()
                .expect("scripts/make-certs.sh wouldn't run");
            assert!(
                made.status.success(),
                "make-certs.sh failed (it needs openssl: sudo apt install openssl): {}",
                String::from_utf8_lossy(&made.stderr)
            );
            Self {
                dir,
                broker: None,
                address: SocketAddr::from(([127, 0, 0, 1], free_port())),
            }
        }

        /// Starts the broker on the bench's port, which a site may have been
        /// given already, so if another process holds the port, it waits for
        /// the port to come free and starts the broker on it again.
        fn start_broker(&mut self) {
            let started = std::time::Instant::now();
            loop {
                match self.launch_broker() {
                    Start::Running => return,
                    Start::PortTaken => {
                        assert!(
                            started.elapsed() < NEVER,
                            "another process held the broker's port for {NEVER:?}"
                        );
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Start::Stopped(status) => self.stopped(status),
                }
            }
        }

        /// Starts mosquitto on the bench's port once, and waits until it's
        /// running or has stopped.
        fn launch_broker(&mut self) -> Start {
            let log = self.dir.join("broker.log");
            let broker = Command::new(script("broker.sh"))
                .arg(&self.dir)
                .arg(self.address.port().to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log).unwrap())
                .spawn()
                .expect("scripts/broker.sh wouldn't run");
            start_of(self.broker.insert(broker), &log)
        }

        fn stopped(&self, status: ExitStatus) -> ! {
            panic!(
                "the broker stopped ({status}); it needs mosquitto: sudo apt install \
                 mosquitto, then sudo systemctl disable --now mosquitto\n{}",
                self.log()
            );
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("broker.log")).unwrap_or_default()
        }

        fn tls(&self, client: &str) -> Arc<ClientConfig> {
            tls::client_config_from_files(
                &self.dir.join("ca.crt"),
                &self.dir.join(format!("{client}.crt")),
                &self.dir.join(format!("{client}.key")),
            )
            .unwrap()
        }

        /// The test's primary host, connected, subscribed to the site's
        /// messages, and its STATE online.
        async fn host(&self) -> Host {
            let mut host = self.listener("test-host").await;
            host.state(true).await;
            host
        }

        /// A client with the host's certificate, connected and subscribed to
        /// the site's messages, that says nothing itself.
        async fn listener(&self, client_id: &str) -> Host {
            let stream = tls::connect(self.address, "127.0.0.1", self.tls("host"))
                .await
                .unwrap();
            let (handle, events) = connection::spawn(
                MqttConfig::new(client_id),
                stream,
                mqtt_clock(Clock::start().unwrap()),
            )
            .unwrap();
            let mut host = Host {
                handle,
                events,
                health: Vec::new(),
            };
            assert!(matches!(host.event().await, MqttEvent::Connected));
            host.handle
                .subscribe(&[("spBv1.0/bench/#", MqttQoS::AtLeastOnce)])
                .await
                .unwrap();
            assert!(matches!(host.event().await, MqttEvent::Subscribed { .. }));
            host
        }

        /// The site's uplink, with these samples already in its store, and
        /// the ends the test keeps: the control loop's lease channel, the
        /// backlog, the samples' sender and the stop switch.
        fn site(&self, samples: usize) -> Site {
            self.site_with(samples, Store::in_memory(100, STREAM))
        }

        /// The same, on the store given.
        fn site_with(&self, samples: usize, store: Store) -> Site {
            let clock = Clock::start().unwrap();
            let (sequence_tx, last_sequence) = watch::channel(None);
            let (leases, leases_rx) = mpsc::channel(16);
            let (samples_tx, samples_rx) = mpsc::channel(16);
            let (stop_tx, stop) = watch::channel(false);
            let uplink = Uplink {
                broker: self.address,
                tls: self.tls("bench-1"),
                client_id: "bench-bench-1".into(),
                session: Session::new(
                    Config {
                        group: Id::new("bench").unwrap(),
                        edge_node: Id::new("bench-1").unwrap(),
                        primary_host: Some(Id::new("host").unwrap()),
                        boot_nonce: NONCE,
                        stream: store.stream(),
                    },
                    0,
                ),
                clock,
                last_sequence,
                leases,
                samples: samples_rx,
                stop,
                health: Meter::new(watch::channel(ControlHealth::default()).1, clock),
            };
            let (backlog_tx, backlog) = watch::channel(Backlog::default());
            let mut telemetry = Telemetry::new(store, backlog_tx, Behind::default());
            for i in 0..samples {
                telemetry.record(sample(i as i32));
            }
            let task = tokio::spawn(uplink.run(telemetry));
            Site {
                clock,
                last_sequence: sequence_tx,
                leases: leases_rx,
                backlog,
                samples: samples_tx,
                stop: stop_tx,
                task,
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

    struct Site {
        /// The control loop's clock, which stamps each lease.
        clock: Clock,
        /// The control loop's word on the last lease it took.
        last_sequence: watch::Sender<Option<u32>>,
        leases: mpsc::Receiver<Received>,
        backlog: watch::Receiver<Backlog>,
        samples: mpsc::Sender<Sample>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    struct Host {
        handle: Handle,
        events: mpsc::UnboundedReceiver<MqttEvent>,
        /// The site's health reports, as `next_publish` skipped them.
        health: Vec<Health>,
    }

    impl Host {
        async fn event(&mut self) -> MqttEvent {
            tokio::time::timeout(NEVER, self.events.recv())
                .await
                .expect("nothing from the broker in time")
                .expect("the host's connection ended")
        }

        /// The next message from the site, as its kind and payload. The
        /// host's own NCMDs come back to it too, and are skipped.
        async fn next(&mut self) -> (String, Payload) {
            let (kind, publish) = self.next_publish().await;
            (kind, Payload::decode(&publish.payload).unwrap())
        }

        /// The same, as its kind and the PUBLISH as it arrived. The site's
        /// health reports are kept in `health` and skipped too, so a test
        /// about records sees records.
        async fn next_publish(&mut self) -> (String, Publish) {
            loop {
                let (kind, publish) = self.raw().await;
                if kind == "NDATA" {
                    let payload = Payload::decode(&publish.payload).unwrap();
                    if let Some(health) = metrics::read_health(&payload) {
                        self.health.push(health);
                        continue;
                    }
                }
                return (kind, publish);
            }
        }

        /// Everything from the site, health reports included, as its kind
        /// and the PUBLISH as it arrived.
        async fn raw(&mut self) -> (String, Publish) {
            loop {
                if let MqttEvent::Message(publish) = self.event().await {
                    let kind = publish.topic.split('/').nth(2).unwrap().to_owned();
                    if kind != "NCMD" {
                        return (kind, publish);
                    }
                }
            }
        }

        async fn expect(&mut self, kind: &str) -> Payload {
            let (got, payload) = self.next().await;
            assert_eq!(got, kind, "{payload:?}");
            payload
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

        async fn command(&mut self, payload: Payload) {
            self.handle
                .publish(NCMD, &payload.encode(), MqttQoS::AtLeastOnce, false)
                .await
                .unwrap();
        }
    }

    fn sample(output_w: i32) -> Sample {
        Sample {
            time_ms: 1_764_500_000_000 + output_w as u64,
            output_w,
            output_var: 0,
            soc_permille: 500,
            lease_w: None,
            lease_var: None,
        }
    }

    fn record(payload: &Payload) -> (u64, bool) {
        let record = metrics::read_data(payload).expect("an NDATA the host can read");
        assert_eq!(record.stream, STREAM);
        (record.sequence, record.historical)
    }

    #[tokio::test]
    async fn once_the_host_is_online_the_site_is_born_takes_a_lease_and_acks_empty_its_store() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let mut site = bench.site(2);

        let birth = host.expect("NBIRTH").await;
        let read = metrics::read_birth(&birth).expect("a birth the host can read");
        assert_eq!(read.boot_nonce, NONCE);
        assert_eq!(read.last_lease_sequence, None);
        assert_eq!(metrics::read_bd_seq(&birth), Some(0));
        // Both were stored before the site was born, so they're history.
        assert_eq!(record(&host.expect("NDATA").await), (1, true));
        assert_eq!(record(&host.expect("NDATA").await), (2, true));

        let lease = metrics::Lease {
            issuer: 1,
            boot_nonce: NONCE,
            sequence: 1,
            setpoint_w: 3000,
            setpoint_var: -1500,
            duration_ms: 6000,
        };
        host.command(metrics::lease_command(now_ms(), &lease)).await;
        let received = tokio::time::timeout(NEVER, site.leases.recv())
            .await
            .expect("no lease reached the control loop")
            .unwrap();
        assert_eq!(received.lease.issuer, IssuerId(1));
        assert_eq!(received.lease.boot_nonce, BootNonce(NONCE));
        assert_eq!(received.lease.sequence, 1);
        assert_eq!(received.lease.setpoint, Watts(3000));
        assert_eq!(received.lease.reactive, Vars(-1500));
        assert_eq!(received.lease.duration, Duration::from_secs(6));

        assert_eq!(site.backlog.borrow().waiting, 2);
        host.command(metrics::ack_command(now_ms(), STREAM, 2))
            .await;
        tokio::time::timeout(NEVER, site.backlog.wait_for(|b| b.waiting == 0))
            .await
            .expect("the ack never emptied the store")
            .unwrap();

        // A clean stop: the NDEATH, with the birth's bdSeq, and the uplink ends.
        site.stop.send_replace(true);
        let death = host.expect("NDEATH").await;
        assert_eq!(metrics::read_bd_seq(&death), Some(0));
        tokio::time::timeout(NEVER, site.task)
            .await
            .expect("the uplink didn't end")
            .unwrap();
    }

    #[tokio::test]
    async fn an_ack_for_another_stream_deletes_nothing_and_the_birth_names_the_stores() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let site = bench.site(2);
        let birth = host.expect("NBIRTH").await;
        let read = metrics::read_birth(&birth).expect("a birth the host can read");
        assert_eq!(read.stream, STREAM);
        host.expect("NDATA").await;
        host.expect("NDATA").await;

        // An ack meant for the stream of a store the site no longer has,
        // through more than this store holds, then a marker: an ack of this
        // stream through 1, in an NCMD of its own. Once the marker's delete
        // shows, the first NCMD has been read, and it deleted nothing.
        host.command(metrics::ack_command(now_ms(), STREAM + 1, 2))
            .await;
        host.command(metrics::ack_command(now_ms(), STREAM, 1))
            .await;
        let mut backlog = site.backlog.clone();
        let waiting = tokio::time::timeout(NEVER, backlog.wait_for(|b| b.waiting < 2))
            .await
            .expect("the ack of this stream never reached the store")
            .unwrap()
            .waiting;
        assert_eq!(waiting, 1, "the other stream's ack deleted a record");
    }

    #[tokio::test]
    async fn a_site_gone_without_a_word_leaves_its_ndeath_at_qos_1_and_not_retained() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let site = bench.site(0);
        let birth = host.expect("NBIRTH").await;
        assert_eq!(metrics::read_bd_seq(&birth), Some(0));

        // Gone without a word: the uplink's task ends, and with it the MQTT
        // connection, with no NDEATH of its own and no DISCONNECT. What the
        // host hears is the will, published by the broker, at the QoS it
        // was registered with (the host subscribed at QoS 1), as Sparkplug
        // asks (tck-id-payloads-ndeath-will-message-qos).
        site.task.abort();
        let (kind, will) = host.next_publish().await;
        assert_eq!(kind, "NDEATH");
        assert_eq!(will.qos, MqttQoS::AtLeastOnce);
        let death = Payload::decode(&will.payload).unwrap();
        assert_eq!(metrics::read_bd_seq(&death), Some(0));

        // Not retained (tck-id-payloads-ndeath-will-message-retain): a host
        // that subscribes afterwards hears nothing of it. The broker sends
        // what's retained before anything published after the SUBACK, so
        // the first thing this one hears must be the marker.
        let mut late = bench.listener("late-host").await;
        late.command(metrics::ack_command(now_ms(), STREAM, 1))
            .await;
        loop {
            if let MqttEvent::Message(publish) = late.event().await {
                assert_eq!(publish.topic, NCMD, "{publish:?}");
                break;
            }
        }
    }

    #[tokio::test]
    async fn the_site_tells_the_broker_its_5_s_keepalive() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let _site = bench.site(0);
        host.expect("NBIRTH").await;
        // mosquitto logs each CONNECT's keepalive as `k` and its seconds.
        let log = bench.log();
        let connect = log
            .lines()
            .find(|line| line.contains(" as bench-bench-1 ("))
            .unwrap_or_else(|| panic!("no CONNECT from the site:\n{log}"));
        assert!(connect.contains(", k5,"), "{connect}");
    }

    #[tokio::test]
    async fn a_lease_is_stamped_when_its_ncmd_arrives_not_when_it_reaches_the_lease() {
        // Every write to this store, deletes included, takes 200 ms.
        const SLOW: Duration = Duration::from_millis(200);
        let bench = Bench::start();
        let mut host = bench.host().await;
        let mut store = Store::in_memory(100, STREAM);
        store.slow_writes(SLOW);
        let mut site = bench.site_with(1, store);
        host.expect("NBIRTH").await;
        host.expect("NDATA").await;

        // One NCMD: an ack, whose delete takes SLOW, then a whole lease.
        let lease = metrics::Lease {
            issuer: 1,
            boot_nonce: NONCE,
            sequence: 1,
            setpoint_w: 3000,
            setpoint_var: 0,
            duration_ms: 6000,
        };
        let mut command = metrics::ack_command(now_ms(), STREAM, 1);
        command
            .metrics
            .extend(metrics::lease_command(now_ms(), &lease).metrics);
        host.command(command).await;
        let received = tokio::time::timeout(NEVER, site.leases.recv())
            .await
            .expect("no lease reached the control loop")
            .unwrap();
        assert_eq!(site.backlog.borrow().waiting, 0, "the ack came first");
        // Stamped before the delete, so at least SLOW before now.
        let age = site.clock.now().saturating_duration_since(received.at);
        assert!(age >= SLOW, "stamped only {age:?} ago");
    }

    #[tokio::test]
    async fn attempts_that_never_send_a_connect_take_no_bdseq() {
        // Sparkplug's bdSeq counts MQTT CONNECTs (tck-id-topics-nbirth-
        // bdseq-increment): attempts that end before one take none.
        let mut bench = Bench::certificates();
        let _site = bench.site(0);
        turn_away(bench.address, 2).await;
        bench.start_broker();
        let mut host = bench.host().await;
        let birth = host.expect("NBIRTH").await;
        assert_eq!(metrics::read_bd_seq(&birth), Some(0));
    }

    #[tokio::test]
    async fn when_the_host_goes_offline_the_site_dies_and_is_born_again_with_its_records_as_history()
     {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let mut site = bench.site(1);
        host.expect("NBIRTH").await;
        assert_eq!(record(&host.expect("NDATA").await), (1, true));

        // Meanwhile the controller took lease 4, which the next birth says.
        site.last_sequence.send_replace(Some(4));
        host.state(false).await;
        let death = host.expect("NDEATH").await;
        assert_eq!(metrics::read_bd_seq(&death), Some(0));

        // Back online: born again on a new connection, and the record nobody
        // acknowledged goes again as history.
        host.state(true).await;
        let birth = host.expect("NBIRTH").await;
        assert_eq!(metrics::read_bd_seq(&birth), Some(1));
        let read = metrics::read_birth(&birth).unwrap();
        assert_eq!(
            (read.boot_nonce, read.last_lease_sequence),
            (NONCE, Some(4))
        );
        assert_eq!(record(&host.expect("NDATA").await), (1, true));
        assert!(site.leases.try_recv().is_err());
        assert_eq!(site.backlog.borrow().waiting, 1, "{}", bench.log());
    }

    #[tokio::test]
    async fn a_sample_taken_while_the_host_is_offline_goes_up_as_history_with_its_own_time() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let site = bench.site(0);
        host.expect("NBIRTH").await;

        // Taken while the site is born: a current reading.
        site.samples.send(sample(1)).await.unwrap();
        assert_eq!(record(&host.expect("NDATA").await), (1, false));

        host.state(false).await;
        host.expect("NDEATH").await;
        // Taken while the host is away. It has never gone out, but by the
        // time it does it isn't current.
        site.samples.send(sample(2)).await.unwrap();
        wait_for_waiting(&site, 2).await;

        host.state(true).await;
        host.expect("NBIRTH").await;
        assert_eq!(record(&host.expect("NDATA").await), (1, true));
        let backlog = host.expect("NDATA").await;
        assert_eq!(record(&backlog), (2, true));
        let read = metrics::read_data(&backlog).unwrap();
        assert_eq!(read.sample.time_ms, sample(2).time_ms);
        assert!(backlog.metrics.iter().all(|m| m.is_historical));

        // Taken once the site is born again: current again.
        site.samples.send(sample(3)).await.unwrap();
        assert_eq!(record(&host.expect("NDATA").await), (3, false));
    }

    #[tokio::test]
    async fn health_goes_up_after_each_birth_in_the_births_seq() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let _site = bench.site(0);
        for bd_seq in 0..2 {
            let birth = host.expect("NBIRTH").await;
            assert_eq!(metrics::read_bd_seq(&birth), Some(bd_seq));
            // The first thing after the birth, with nothing stored: the
            // health report, one up in the birth's seq.
            let (kind, publish) = host.raw().await;
            assert_eq!(kind, "NDATA");
            let report = Payload::decode(&publish.payload).unwrap();
            assert_eq!(report.seq, Some(birth.seq.unwrap() + 1));
            let health = metrics::read_health(&report).expect("a report the host can read");
            assert_eq!(health.lease, LeaseState::NeverHeld);
            assert_eq!(health.since_renewal_ms, None);
            assert_eq!(health.backlog, 0);
            assert_eq!(health.oldest_unacked_ms, None);
            assert_eq!(health.replay_per_s, 0);
            assert_eq!(health.thinning, 1);
            // Gone and back: born again, and reported again at once.
            host.state(false).await;
            host.expect("NDEATH").await;
            host.state(true).await;
        }
    }

    #[tokio::test]
    async fn health_counts_each_connections_replays_over_its_own_time() {
        let bench = Bench::start();
        let mut host = bench.host().await;
        let _site = bench.site(3);
        host.expect("NBIRTH").await;
        for sequence in 1..=3 {
            assert_eq!(record(&host.expect("NDATA").await).0, sequence);
        }
        // Nobody acknowledges them, and a while later the host goes away.
        tokio::time::sleep(Duration::from_secs(3)).await;
        host.state(false).await;
        host.expect("NDEATH").await;
        host.state(true).await;
        host.expect("NBIRTH").await;
        for sequence in 1..=3 {
            assert_eq!(record(&host.expect("NDATA").await), (sequence, true));
        }
        // The report after them counts the three over this connection's
        // time, not over the time since the last connection's report.
        let health = loop {
            let (kind, publish) = host.raw().await;
            if kind == "NDATA"
                && let Some(health) =
                    metrics::read_health(&Payload::decode(&publish.payload).unwrap())
            {
                break health;
            }
        };
        assert_eq!(health.replay_per_s, 3);
    }

    /// Waits until the site's store holds `waiting` records.
    async fn wait_for_waiting(site: &Site, waiting: usize) {
        let mut backlog = site.backlog.clone();
        tokio::time::timeout(
            Duration::from_secs(10),
            backlog.wait_for(|b| b.waiting == waiting),
        )
        .await
        .expect("the site to store the sample")
        .unwrap();
    }
}
