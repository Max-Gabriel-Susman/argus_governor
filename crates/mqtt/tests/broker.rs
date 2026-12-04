//! The connection task against a real broker: a mosquitto the test starts
//! itself on a free loopback port, with `tests/mosquitto.conf`, and stops
//! when it's done. Plain TCP; `tests/tls.rs` covers TLS. It needs mosquitto
//! installed, and says so plainly if it isn't.

#![cfg(feature = "tokio")]

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use governor_core::time::Instant;
use governor_mqtt::client::{Closed, Config, Event};
use governor_mqtt::connection::{self, Clock, Handle};
use governor_mqtt::packet::{Packet, QoS, Will};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

/// How long anything in these tests may take before it counts as never.
const NEVER: Duration = Duration::from_secs(10);

/// A mosquitto of the test's own. Dropping it stops mosquitto and removes
/// its directory.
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

struct Mosquitto {
    child: Child,
    dir: PathBuf,
    address: SocketAddr,
}

impl Mosquitto {
    fn start() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "governor-mqtt-broker-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let template = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mosquitto.conf");
        let template = std::fs::read_to_string(template).unwrap();
        let log = dir.join("mosquitto.log");
        for _ in 0..TRIES {
            let port = TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .expect("no free loopback port")
                .port();
            let config = template.replace("@PORT@", &port.to_string());
            std::fs::write(dir.join("mosquitto.conf"), config).unwrap();
            let file = std::fs::File::create(&log).unwrap();
            let mut child = ["mosquitto", "/usr/sbin/mosquitto"]
                .iter()
                .find_map(|program| {
                    Command::new(program)
                        .arg("-c")
                        .arg(dir.join("mosquitto.conf"))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(file.try_clone().unwrap())
                        .spawn()
                        .ok()
                })
                .unwrap_or_else(|| {
                    panic!(
                        "this test needs mosquitto, which wouldn't run: sudo apt install \
                         mosquitto, then sudo systemctl disable --now mosquitto"
                    )
                });
            match start_of(&mut child, &log) {
                Start::Running => {
                    return Self {
                        child,
                        dir,
                        address: SocketAddr::from(([127, 0, 0, 1], port)),
                    };
                }
                Start::PortTaken => continue,
                Start::Stopped(status) => panic!(
                    "mosquitto stopped ({status}):\n{}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                ),
            }
        }
        panic!("another process took mosquitto's port {TRIES} times running");
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("mosquitto.log")).unwrap_or_default()
    }

    /// Connects a client and waits for the broker to accept it. Every byte
    /// the broker sends is copied to the returned tap as well.
    async fn connect(&self, config: Config) -> Session {
        let tcp = TcpStream::connect(self.address).await.unwrap();
        let (copies, tap) = mpsc::unbounded_channel();
        let stream = Tap { inner: tcp, copies };
        let (handle, events) = connection::spawn(config, stream, clock()).unwrap();
        let mut session = Session {
            handle,
            events,
            tap,
        };
        assert_eq!(session.event().await, Event::Connected, "{}", self.log());
        session
    }
}

impl Drop for Mosquitto {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn clock() -> impl Clock {
    let start = std::time::Instant::now();
    move || Instant::from_millis(u64::try_from(start.elapsed().as_millis()).unwrap())
}

/// The stream, copying what it reads to the test.
struct Tap {
    inner: TcpStream,
    copies: mpsc::UnboundedSender<Vec<u8>>,
}

impl AsyncRead for Tap {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if polled.is_ready() && buf.filled().len() > before {
            let _ = self.copies.send(buf.filled()[before..].to_vec());
        }
        polled
    }
}

impl AsyncWrite for Tap {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct Session {
    handle: Handle,
    events: mpsc::UnboundedReceiver<Event>,
    tap: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl Session {
    async fn event(&mut self) -> Event {
        tokio::time::timeout(NEVER, self.events.recv())
            .await
            .expect("no event in time")
            .expect("the task ended")
    }

    async fn subscribe(&mut self, filter: &str) {
        let id = self
            .handle
            .subscribe(&[(filter, QoS::AtLeastOnce)])
            .await
            .unwrap();
        assert_eq!(
            self.event().await,
            Event::Subscribed {
                packet_id: id,
                results: vec![Some(QoS::AtLeastOnce)],
            }
        );
    }

    /// Waits for the broker to send a packet of this kind, by the tap.
    async fn broker_sends(&mut self, wanted: fn(&Packet) -> bool) {
        let mut bytes = Vec::new();
        let found = tokio::time::timeout(NEVER, async {
            loop {
                while let Some((packet, used)) = Packet::decode(&bytes, 1 << 20).unwrap() {
                    bytes.drain(..used);
                    if wanted(&packet) {
                        return;
                    }
                }
                bytes.extend(self.tap.recv().await.expect("the stream ended"));
            }
        })
        .await;
        found.expect("the broker never sent it");
    }
}

fn message(event: Event) -> (String, QoS, Vec<u8>) {
    match event {
        Event::Message(publish) => (publish.topic, publish.qos, publish.payload),
        other => panic!("expected a message, got {other:?}"),
    }
}

#[tokio::test]
async fn a_session_with_mosquitto_publishes_and_receives_at_both_qos_pings_and_disconnects() {
    let broker = Mosquitto::start();
    let mut config = Config::new("governor-test-site");
    config.keep_alive_s = 1;
    config.pingresp_timeout = Duration::from_millis(500);
    let mut site = broker.connect(config).await;
    site.subscribe("test/#").await;

    // A client receives its own messages, at the lower of the two QoS.
    site.handle
        .publish("test/0", b"at most once", QoS::AtMostOnce, false)
        .await
        .unwrap();
    assert_eq!(
        message(site.event().await),
        (
            "test/0".to_owned(),
            QoS::AtMostOnce,
            b"at most once".to_vec()
        )
    );
    let id = site
        .handle
        .publish("test/1", b"at least once", QoS::AtLeastOnce, false)
        .await
        .unwrap()
        .unwrap();
    // The PUBACK and the message itself may come in either order.
    let mut seen = vec![site.event().await, site.event().await];
    seen.sort_by_key(|event| matches!(event, Event::Message(_)));
    assert_eq!(seen[0], Event::Published { packet_id: id });
    assert_eq!(
        message(seen.remove(1)),
        (
            "test/1".to_owned(),
            QoS::AtLeastOnce,
            b"at least once".to_vec()
        )
    );

    // With nothing more to send, a PINGREQ goes out within the second, and
    // the broker answers it.
    site.broker_sends(|p| *p == Packet::PingResp).await;
    // And the session still works.
    site.handle
        .publish("test/0", b"after the ping", QoS::AtMostOnce, false)
        .await
        .unwrap();
    assert_eq!(message(site.event().await).2, b"after the ping");

    site.handle.disconnect().await;
    assert_eq!(site.event().await, Event::Closed(Closed::Disconnected));
    assert!(site.events.recv().await.is_none());
}

#[tokio::test]
async fn the_will_goes_out_when_a_connection_drops_and_not_after_a_disconnect() {
    let broker = Mosquitto::start();
    let mut host = broker.connect(Config::new("governor-test-host")).await;
    host.subscribe("will/#").await;
    let with_will = |id: &str, message: &[u8]| {
        let mut config = Config::new(id);
        config.will = Some(Will {
            topic: "will/site".to_owned(),
            message: message.to_vec(),
            qos: QoS::AtLeastOnce,
            retain: false,
        });
        config
    };

    let polite = broker
        .connect(with_will("governor-test-polite", b"polite"))
        .await;
    polite.handle.disconnect().await;

    // Dropping the handle closes the connection with no DISCONNECT.
    let rude = broker
        .connect(with_will("governor-test-rude", b"rude"))
        .await;
    drop(rude);

    // The only will is the rude one's: the polite one's was discarded.
    assert_eq!(
        message(host.event().await),
        ("will/site".to_owned(), QoS::AtLeastOnce, b"rude".to_vec()),
        "{}",
        broker.log()
    );
    host.handle.disconnect().await;
}
