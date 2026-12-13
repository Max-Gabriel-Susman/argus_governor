//! The node, from the gateway's side of its link: the master's rules
//! (`governor_node::link::master`) with the I/O around them. The gateway
//! relays the host's leases to the node and reads its telemetry back; site
//! control, the field bus and the battery are the node's.
//!
//! Three ways to reach a node:
//!
//! - **internal**, the default: the node's own runtime inside the gateway,
//!   stepped every control period, with a simulated battery and no field
//!   bus. Its frames go through the same master and the same slave as a
//!   real link's, only with no wire between them, so a bench with no node
//!   still runs every rule of the relay.
//! - **tcp:HOST:PORT**: RTU frames on a TCP stream, the way QEMU hands the
//!   node's COM3 to a socket.
//! - **a serial device**: the link itself, RS-485 or RS-232, at the node's
//!   line settings.
//! - **vfio:DDDD:BB:DD.F**: the PSE's IPC mailbox, the PCI function the
//!   prepare step has bound to `vfio-pci`, one RTU frame a message
//!   ([`mailbox`]).
//!
//! One task runs the master: it sends what `poll` asks, reads each reply
//! frame by the length its first bytes give, and hands each event to the
//! control loop with the time it happened.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use governor_core::lease::BootNonce;
use governor_core::time::Instant;
use governor_modbus::rtu::line::{Format, Timing};
use governor_modbus::rtu::{self, Length, MAX_ADU};
use governor_node::config::{Battery, Config as NodeConfig, Serial as NodeSerial};
use governor_node::field::Action;
use governor_node::link::BootRecord;
use governor_node::link::master::{Config, Event, Master};
use governor_node::runtime::Runtime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clock::Clock;
use crate::link::Received;
use crate::serial::Serial;

mod mailbox;
pub mod vfio;

use mailbox::{Mailbox, Poll};

/// How long a connection to a node over TCP may take, and how long after a
/// failed one the next is tried.
const CONNECT: Duration = Duration::from_secs(1);

/// Where the node is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    Internal,
    Tcp(SocketAddr),
    Serial {
        path: PathBuf,
        format: Format,
    },
    /// The PSE's IPC mailbox, by its PCI function's name, `DDDD:BB:DD.F`.
    Mailbox {
        device: String,
    },
}

impl std::fmt::Display for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Internal => write!(f, "inside the gateway, simulated"),
            Self::Tcp(address) => write!(f, "RTU on TCP at {address}"),
            Self::Serial { path, format } => {
                let parity = match format.parity {
                    rtu::line::Parity::None => 'N',
                    rtu::line::Parity::Even => 'E',
                    rtu::line::Parity::Odd => 'O',
                };
                write!(
                    f,
                    "RTU on {} at {} baud 8{parity}{}",
                    path.display(),
                    format.baud,
                    format.stop_bits
                )
            }
            Self::Mailbox { device } => write!(f, "RTU on the PSE's mailbox at {device}"),
        }
    }
}

/// The node inside the gateway, shared between its control step and the
/// link's slave.
pub type Internal = Arc<Mutex<Runtime>>;

/// The node inside the gateway: a runtime with a simulated battery and no
/// field bus, with this start's nonce.
pub fn internal(boot_nonce: BootNonce, now: Instant) -> Internal {
    let config = NodeConfig {
        link: NodeSerial::rtu(19_200),
        field: None,
        battery: Battery::Simulated,
    };
    let runtime = Runtime::new(&config, boot_nonce, BootRecord::SIMULATED, now)
        .expect("a simulated battery with no field bus is always usable");
    Arc::new(Mutex::new(runtime))
}

/// Steps the node inside the gateway every `period`, for ever.
pub async fn step(node: Internal, clock: Clock, period: Duration) {
    let mut every = tokio::time::interval(period);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let now = clock.now();
        node.lock()
            .expect("nothing panics holding the node")
            .step(now);
    }
}

/// The open end of the link.
enum Port {
    Internal {
        node: Internal,
        reply: Vec<u8>,
    },
    Tcp {
        address: SocketAddr,
        stream: Option<TcpStream>,
        /// When a connection may next be tried.
        retry: Instant,
        /// Whether the last try failed, so each outage is logged once.
        down: bool,
    },
    Serial {
        path: PathBuf,
        format: Format,
        /// None once it has failed, until it opens again.
        serial: Option<Serial>,
        retry: Instant,
        down: bool,
    },
    /// Opened once, at the start, and never again: opening it resets it.
    Mailbox(Mailbox),
}

/// The port, and the bytes read from it that don't yet make a frame.
struct Line {
    port: Port,
    buf: Vec<u8>,
    timing: Timing,
    /// When the line was last busy, for the silence before a request.
    busy: Instant,
    /// Frames thrown away: a bad CRC, or bytes no response starts with.
    dropped: u32,
}

impl Line {
    /// Sends a frame, after the silence RTU needs before one on a serial
    /// line. Anything left over from before is thrown away: a reply that
    /// came too late answers nothing now.
    async fn send(&mut self, frame: &[u8], clock: &Clock) {
        self.buf.clear();
        match &mut self.port {
            Port::Internal { node, reply } => {
                reply.clear();
                let Ok((address, pdu)) = rtu::split(frame) else {
                    return;
                };
                let mut out = [0; MAX_ADU];
                let mut node = node.lock().expect("nothing panics holding the node");
                if let Some(n) = node.link_frame(address, pdu, clock.now(), &mut out) {
                    reply.extend_from_slice(&out[..n]);
                }
            }
            Port::Tcp {
                address,
                stream,
                retry,
                down,
            } => {
                let now = clock.now();
                if stream.is_none() && now >= *retry {
                    *retry = now.saturating_add(CONNECT);
                    match tokio::time::timeout(CONNECT, TcpStream::connect(*address)).await {
                        Ok(Ok(s)) => {
                            let _ = s.set_nodelay(true);
                            info!(%address, "connected to the node");
                            *stream = Some(s);
                            *down = false;
                        }
                        Ok(Err(e)) if !*down => {
                            warn!(%address, "can't reach the node: {e}");
                            *down = true;
                        }
                        Err(_) if !*down => {
                            warn!(%address, "can't reach the node: no answer to the connection");
                            *down = true;
                        }
                        _ => {}
                    }
                }
                if let Some(s) = stream
                    && let Err(e) = s.write_all(frame).await
                {
                    warn!(%address, "the connection to the node dropped: {e}");
                    *stream = None;
                }
            }
            Port::Serial {
                path,
                format,
                serial,
                retry,
                down,
            } => {
                let now = clock.now();
                if serial.is_none() && now >= *retry {
                    *retry = now.saturating_add(CONNECT);
                    match Serial::open(path, *format) {
                        Ok(s) => {
                            info!(path = %path.display(), "the node's serial port is open again");
                            *serial = Some(s);
                            *down = false;
                        }
                        Err(e) if !*down => {
                            warn!(path = %path.display(), "can't open the node's serial port: {e}");
                            *down = true;
                        }
                        Err(_) => {}
                    }
                }
                let Some(port) = serial else {
                    return;
                };
                let quiet = self
                    .busy
                    .saturating_add(Duration::from_nanos(self.timing.inter_frame_ns));
                let wait = quiet.saturating_duration_since(clock.now());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                if let Err(e) = port.write_all(frame).await {
                    warn!(path = %path.display(), "can't write to the node's serial port: {e}");
                    *serial = None;
                    return;
                }
                // The line is busy until the last byte is out.
                self.busy = clock.now().saturating_add(Duration::from_nanos(
                    frame.len() as u64 * self.timing.char_ns,
                ));
            }
            Port::Mailbox(mailbox) => mailbox.send(frame),
        }
    }

    /// The next whole frame with a good CRC. Cancel-safe: what has been
    /// read stays in the buffer.
    async fn frame(&mut self, clock: &Clock) -> (u8, Vec<u8>) {
        loop {
            if let Some(frame) = self.take() {
                return frame;
            }
            let mut chunk = [0; MAX_ADU];
            let n = match &mut self.port {
                Port::Internal { reply, .. } => {
                    if reply.is_empty() {
                        std::future::pending::<()>().await;
                    }
                    let n = reply.len();
                    chunk[..n].copy_from_slice(reply);
                    reply.clear();
                    n
                }
                Port::Tcp {
                    stream, address, ..
                } => {
                    let Some(s) = stream else {
                        std::future::pending::<()>().await;
                        continue;
                    };
                    match s.read(&mut chunk).await {
                        Ok(0) | Err(_) => {
                            warn!(%address, "the connection to the node closed");
                            *stream = None;
                            continue;
                        }
                        Ok(n) => n,
                    }
                }
                Port::Serial { path, serial, .. } => {
                    let Some(port) = serial else {
                        std::future::pending::<()>().await;
                        continue;
                    };
                    match port.read(&mut chunk).await {
                        Ok(n) => n,
                        Err(e) => {
                            // It opens again at the next request.
                            warn!(path = %path.display(), "can't read the node's serial port: {e}");
                            *serial = None;
                            continue;
                        }
                    }
                }
                Port::Mailbox(mailbox) => match mailbox.receive(&mut chunk) {
                    Poll::Frame(n) => n,
                    Poll::Foreign => {
                        self.dropped = self.dropped.wrapping_add(1);
                        continue;
                    }
                    Poll::Nothing => {
                        tokio::time::sleep(mailbox::POLL).await;
                        continue;
                    }
                },
            };
            self.buf.extend_from_slice(&chunk[..n]);
            self.busy = clock.now();
        }
    }

    /// A whole frame from the front of the buffer, if there is one. Bytes
    /// that can't start a response, and frames with a bad CRC, are thrown
    /// away and counted.
    fn take(&mut self) -> Option<(u8, Vec<u8>)> {
        let len = match rtu::response_length(&self.buf) {
            Ok(Length::Is(len)) if self.buf.len() >= len => len,
            Ok(_) => return None,
            Err(_) => {
                self.buf.clear();
                self.dropped = self.dropped.wrapping_add(1);
                return None;
            }
        };
        let frame: Vec<u8> = self.buf.drain(..len).collect();
        match rtu::split(&frame) {
            Ok((address, pdu)) => Some((address, pdu.to_vec())),
            Err(_) => {
                self.buf.clear();
                self.dropped = self.dropped.wrapping_add(1);
                None
            }
        }
    }
}

/// Opens the link's end: a serial port or the mailbox at once, so a wrong
/// path or device stops the gateway at the start; a TCP stream at the first
/// request.
pub fn open(wire: &Wire, internal: Option<Internal>, now: Instant) -> io::Result<LinkPort> {
    let (port, format) = match wire {
        Wire::Internal => (
            Port::Internal {
                node: internal.expect("the internal node is made with the internal wire"),
                reply: Vec::new(),
            },
            Format::rtu(19_200),
        ),
        Wire::Tcp(address) => (
            Port::Tcp {
                address: *address,
                stream: None,
                retry: now,
                down: false,
            },
            Format::rtu(19_200),
        ),
        Wire::Serial { path, format } => (
            Port::Serial {
                path: path.clone(),
                format: *format,
                serial: Some(Serial::open(path, *format)?),
                retry: now,
                down: false,
            },
            *format,
        ),
        Wire::Mailbox { device } => (
            Port::Mailbox(Mailbox::new(
                Box::new(vfio::Device::open(
                    device,
                    governor_node::link::mailbox::offset::END,
                )?),
                device.clone(),
            )),
            Format::rtu(19_200),
        ),
    };
    Ok(LinkPort(Line {
        port,
        buf: Vec::new(),
        timing: Timing::new(format),
        busy: now,
        dropped: 0,
    }))
}

/// The open end of the link, for [`run`].
pub struct LinkPort(Line);

/// The master's settings for `wire`. The timeout counts the request's own
/// time on the line, which a stream or the node inside the gateway doesn't
/// take, and neither does the mailbox; the line's format sets it for a
/// serial port.
pub fn config(wire: &Wire) -> Config {
    match wire {
        Wire::Serial { format, .. } => Config::new(*format),
        Wire::Internal | Wire::Tcp(_) | Wire::Mailbox { .. } => Config::new(Format::rtu(19_200)),
    }
}

/// Runs the link: leases in from the control loop, events out to it, each
/// with the time it happened. Ends when the control loop goes.
pub async fn run(
    port: LinkPort,
    config: Config,
    clock: Clock,
    mut leases: mpsc::Receiver<Received>,
    mut restarts: mpsc::Receiver<BootNonce>,
    events: mpsc::Sender<(Event, Instant)>,
) {
    let mut line = port.0;
    let mut master = Master::new(config, clock.now());
    let mut out = [0; MAX_ADU];
    loop {
        match master.poll(clock.now(), &mut out) {
            Action::Send(len) => line.send(&out[..len], &clock).await,
            Action::Wait(until) => {
                let wait = until.saturating_duration_since(clock.now());
                tokio::select! {
                    (address, pdu) = line.frame(&clock) => master.received(address, &pdu),
                    _ = tokio::time::sleep(wait) => {}
                    lease = leases.recv() => match lease {
                        Some(Received { lease, at }) => master.offer(&lease, at),
                        None => return,
                    },
                    Some(nonce) = restarts.recv() => master.restart(nonce),
                }
            }
        }
        let now = clock.now();
        while let Some(event) = master.next_event() {
            if events.send((event, now)).await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
