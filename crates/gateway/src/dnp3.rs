//! The DNP3 uplink (`--uplink dnp3`): the site as a DNP3 outstation to a
//! SCADA master, in place of the Sparkplug and JSON-lines uplinks. The
//! protocol is `governor_dnp3`'s, which does no I/O. This module hands it
//! octets from a TCP connection or a serial port, writes back what it
//! answers, feeds it the store's records as events, and deletes each record
//! from the store once the master has confirmed every event it made.
//!
//! DNP3 carries telemetry here, and nothing else. No lease comes over it, so
//! with this uplink the node holds the battery at 0 W, as it does whenever
//! no lease is in force (docs/dnp3.md).
//!
//! The outstation outlives connections: its events wait in it until they're
//! confirmed, whichever connection confirms them. Each connection gets a
//! new [`Channel`], since the link layer's state belongs to one connection.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use governor_core::time::Instant;
use governor_dnp3::channel::Channel;
use governor_dnp3::outstation::{Config, Outstation, Unsolicited, Update};
use governor_dnp3::points::{Class, Value, flags};
use governor_modbus::rtu::line::{Format, Parity};
use governor_uplink::Sample;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{error, info, warn};

use crate::clock::Clock;
use crate::health::Meter;
use crate::link::{Received, settle, sleep_until};
use crate::serial::Serial;
use crate::telemetry::Telemetry;

/// The analog inputs, by index. Watts, vars and permille, as the samples
/// carry them.
pub mod analog {
    pub const OUTPUT_W: u16 = 0;
    pub const OUTPUT_VAR: u16 = 1;
    pub const SOC_PERMILLE: u16 = 2;
    /// The lease's setpoints, offline (no ONLINE flag) while no lease is
    /// in force.
    pub const LEASE_W: u16 = 3;
    pub const LEASE_VAR: u16 = 4;
    /// Records in the store waiting for the master's confirmation. A
    /// current value only, with no events.
    pub const BACKLOG: u16 = 5;
}

/// The binary inputs, by index.
pub mod binary {
    /// A lease is in force. A class 1 event when it changes.
    pub const LEASE_IN_FORCE: u16 = 0;
}

/// The counters, by index.
pub mod counter {
    /// Samples the site has lost, as the store counts them. A class 3 event
    /// when it changes, with IIN2.3 set when it grows.
    pub const LOST: u16 = 0;
}

const BINARY: usize = 1;
const ANALOG: usize = 6;
const COUNTER: usize = 1;
/// Room for events: 204 records of five, the class 1 and class 3 events
/// aside. A backlog beyond that waits in the store, which keeps a week.
const EVENTS: usize = 1024;

type Station = Outstation<BINARY, ANALOG, COUNTER, EVENTS>;

/// The events one record and its lease change can make.
const RECORD_EVENTS: usize = 6;

/// The outstation's settings. Class 1 and class 3 events go out as each
/// arrives; class 2, the records, once five are waiting or the oldest has
/// waited a second. A response that asked for a confirmation waits five
/// seconds for it.
pub const CONFIG: Config = Config {
    confirm_timeout_ms: 5_000,
    unsolicited: Some(Unsolicited {
        count: [1, 25, 1],
        hold_ms: [0, 1_000, 0],
    }),
};

/// The outstation's link address and the master's, unless set.
pub const ADDRESS: u16 = 1024;
pub const MASTER: u16 = 1;

/// DNP3's serial character: eight data bits, no parity, one stop bit.
pub const SERIAL: Format = Format {
    baud: 19_200,
    parity: Parity::None,
    stop_bits: 1,
};

/// How long a connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one write may take. A master that has stopped reading fills the
/// socket's buffers, and then writes block.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait before connecting again, binding again or opening the
/// serial port again.
const RETRY: Duration = Duration::from_secs(2);

/// Where the outstation meets its master.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// The site connects out to the master, as it opens every other
    /// connection it has.
    Dial(SocketAddr),
    /// The site waits for the master on a loopback address, for a tunnel
    /// that ends at the site, and for tests. A new connection replaces the
    /// one before it.
    Listen(SocketAddr),
    /// A serial port on the gateway's host (never the box's COM2, the
    /// node's field bus).
    Serial { path: PathBuf, format: Format },
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dial(address) => write!(f, "dialing the master at {address}"),
            Self::Listen(address) => write!(f, "listening on {address}"),
            Self::Serial { path, format } => {
                let parity = match format.parity {
                    Parity::None => 'N',
                    Parity::Even => 'E',
                    Parity::Odd => 'O',
                };
                write!(
                    f,
                    "on {} at {} baud, 8{parity}{}",
                    path.display(),
                    format.baud,
                    format.stop_bits
                )
            }
        }
    }
}

/// How a connection ended.
enum Ended {
    /// The master closed it.
    Closed,
    Failed(io::Error),
    /// A new connection came to the listener, and takes this one's place.
    Replaced(TcpStream),
    /// The control loop has stopped: so does the uplink.
    Stopped,
}

/// A connection's octets: a TCP stream, or a serial port.
trait Port {
    /// Waits for octets and reads what has arrived. Cancel-safe.
    async fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    async fn write_out(&mut self, bytes: &[u8]) -> io::Result<()>;
}

impl<T: AsyncRead + AsyncWrite + Unpin> Port for T {
    async fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf).await
    }

    async fn write_out(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_all(bytes).await
    }
}

impl Port for Serial {
    async fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf).await
    }

    async fn write_out(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_all(bytes).await
    }
}

pub struct Uplink {
    endpoint: Endpoint,
    address: u16,
    master: u16,
    /// The control loop's clock, which the outstation's timers count on.
    clock: Clock,
    samples: mpsc::Receiver<Sample>,
    /// Never sent on: DNP3 brings no leases. Held so the control loop's end
    /// of the channel stays open while the uplink runs.
    _leases: mpsc::Sender<Received>,
    health: Meter,
    station: Box<Station>,
    /// The first record handed to the outstation, and the last the store
    /// was told to delete through.
    first: Option<u64>,
    acked: Option<u64>,
    /// The time of the last record handed over, which the backlog and the
    /// loss count go out with: a later time would hold back the current
    /// values of a replay that's still catching up.
    last_time_ms: Option<u64>,
    /// What the outstation last took for the lease, the backlog and the
    /// loss count.
    in_force: Option<bool>,
    backlog: Option<usize>,
    lost: u64,
}

impl Uplink {
    pub fn new(
        endpoint: Endpoint,
        address: u16,
        master: u16,
        clock: Clock,
        samples: mpsc::Receiver<Sample>,
        leases: mpsc::Sender<Received>,
        health: Meter,
    ) -> Self {
        let now = millis(&clock);
        Self {
            endpoint,
            address,
            master,
            clock,
            samples,
            _leases: leases,
            health,
            station: Box::new(Station::new(CONFIG, now)),
            first: None,
            acked: None,
            last_time_ms: None,
            in_force: None,
            backlog: None,
            lost: 0,
        }
    }

    /// Keeps the outstation reachable for as long as the gateway runs,
    /// recording every sample meanwhile. Each outage is logged once.
    pub async fn run(mut self, mut telemetry: Telemetry) {
        info!(address = self.address, master = self.master, endpoint = %self.endpoint, "the DNP3 outstation is starting");
        match self.endpoint.clone() {
            Endpoint::Dial(address) => self.dial(address, &mut telemetry).await,
            Endpoint::Listen(address) => {
                let mut down = false;
                let listener = loop {
                    match TcpListener::bind(address).await {
                        Ok(listener) => break listener,
                        Err(e) => {
                            if !down {
                                warn!(%address, "can't listen for the DNP3 master, trying every 2 s: {e}");
                                down = true;
                            }
                            if !self.wait(RETRY, &mut telemetry).await {
                                return;
                            }
                        }
                    }
                };
                self.serve(listener, &mut telemetry).await;
            }
            Endpoint::Serial { path, format } => {
                self.serial(&path, format, &mut telemetry).await;
            }
        }
    }

    async fn dial(&mut self, address: SocketAddr, telemetry: &mut Telemetry) {
        let mut down = false;
        loop {
            match timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
                Ok(Ok(stream)) => {
                    down = false;
                    keep_alive(&stream);
                    info!(master = %address, "connected to the DNP3 master");
                    match self.session(stream, None, telemetry).await {
                        Ended::Stopped => return,
                        ended => log_end(ended),
                    }
                }
                Ok(Err(e)) => {
                    if !down {
                        warn!(master = %address, "can't reach the DNP3 master, trying every 2 s: {e}");
                        down = true;
                    }
                }
                Err(_) => {
                    if !down {
                        warn!(master = %address, "can't reach the DNP3 master: connecting timed out");
                        down = true;
                    }
                }
            }
            if !self.wait(RETRY, telemetry).await {
                return;
            }
        }
    }

    /// Serves the masters that connect to `listener`, one at a time.
    async fn serve(&mut self, listener: TcpListener, telemetry: &mut Telemetry) {
        if let Ok(address) = listener.local_addr() {
            info!(%address, "waiting for the DNP3 master");
        }
        let mut next = None;
        loop {
            let stream = match next.take() {
                Some(stream) => stream,
                None => match self.accept(&listener, telemetry).await {
                    Some(stream) => stream,
                    None => return,
                },
            };
            keep_alive(&stream);
            info!(peer = ?stream.peer_addr().ok(), "a DNP3 master connected");
            match self.session(stream, Some(&listener), telemetry).await {
                Ended::Stopped => return,
                Ended::Replaced(stream) => {
                    info!("a new connection from the master takes the old one's place");
                    next = Some(stream);
                }
                ended => log_end(ended),
            }
        }
    }

    /// The next connection, recording samples while waiting for it: None if
    /// the control loop has stopped.
    async fn accept(
        &mut self,
        listener: &TcpListener,
        telemetry: &mut Telemetry,
    ) -> Option<TcpStream> {
        loop {
            tokio::select! {
                biased;
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => return Some(stream),
                    Err(e) => {
                        warn!("couldn't take a connection from the DNP3 master: {e}");
                        if !self.wait(RETRY, telemetry).await {
                            return None;
                        }
                    }
                },
                sample = self.samples.recv() => match sample {
                    Some(sample) => self.record(sample, telemetry).await,
                    None => return None,
                },
            }
        }
    }

    async fn serial(&mut self, path: &Path, format: Format, telemetry: &mut Telemetry) {
        let mut down = false;
        loop {
            match Serial::open(path, format) {
                Ok(port) => {
                    down = false;
                    info!(port = %path.display(), "the DNP3 serial port is open");
                    match self.session(port, None, telemetry).await {
                        Ended::Stopped => return,
                        ended => log_end(ended),
                    }
                }
                Err(e) => {
                    if !down {
                        warn!(port = %path.display(), "can't open the DNP3 serial port, trying every 2 s: {e}");
                        down = true;
                    }
                }
            }
            if !self.wait(RETRY, telemetry).await {
                return;
            }
        }
    }

    /// Waits `duration`, recording samples meanwhile: false if the control
    /// loop has stopped.
    async fn wait(&mut self, duration: Duration, telemetry: &mut Telemetry) -> bool {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => return true,
                sample = self.samples.recv() => match sample {
                    Some(sample) => self.record(sample, telemetry).await,
                    None => return false,
                },
            }
        }
    }

    /// Stores a sample, and hands the outstation what fits.
    async fn record(&mut self, sample: Sample, telemetry: &mut Telemetry) {
        telemetry.record(sample);
        settle().await;
        self.feed(telemetry);
    }

    /// One connection, until it ends.
    async fn session<P: Port>(
        &mut self,
        mut port: P,
        listener: Option<&TcpListener>,
        telemetry: &mut Telemetry,
    ) -> Ended {
        self.health.connected();
        let mut channel = Channel::new(self.address, self.master);
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        // Turned off if the listener fails while a connection is up, so a
        // listener that keeps failing doesn't spin; the next wait for a
        // connection tries it again.
        let mut listening = listener.is_some();
        let ended = loop {
            self.feed(telemetry);
            let now = millis(&self.clock);
            channel.poll(&mut self.station, now, &mut |frame| {
                out.extend_from_slice(frame)
            });
            if !out.is_empty() {
                match timeout(WRITE_TIMEOUT, port.write_out(&out)).await {
                    Ok(Ok(())) => out.clear(),
                    Ok(Err(e)) => break Ended::Failed(e),
                    Err(_) => {
                        break Ended::Failed(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "a write took over 2 s",
                        ));
                    }
                }
            }
            self.release(telemetry).await;
            let deadline = self.station.next_deadline().map(Instant::from_millis);
            tokio::select! {
                // The master first, then new connections and timers, then
                // new samples: when the store is slow, it's telemetry that
                // waits, not the master's requests.
                biased;
                read = port.read_some(&mut buf) => match read {
                    Ok(0) => break Ended::Closed,
                    Ok(n) => {
                        let now = millis(&self.clock);
                        channel.receive(&mut self.station, &buf[..n], now, &mut |frame| {
                            out.extend_from_slice(frame)
                        });
                    }
                    Err(e) => break Ended::Failed(e),
                },
                accepted = accept_while(listener, listening) => match accepted {
                    Ok((stream, _)) => break Ended::Replaced(stream),
                    Err(e) => {
                        warn!("couldn't take a connection from the DNP3 master: {e}");
                        listening = false;
                    }
                },
                _ = sleep_until(&self.clock, deadline) => {}
                sample = self.samples.recv() => match sample {
                    Some(sample) => {
                        telemetry.record(sample);
                        settle().await;
                    }
                    None => break Ended::Stopped,
                },
            }
        };
        self.health.dropped();
        let counts = channel.counts();
        if counts.bad_frames > 0 || counts.bad_segments > 0 {
            warn!(
                frames = counts.frames,
                bad_frames = counts.bad_frames,
                bad_segments = counts.bad_segments,
                "the connection to the DNP3 master threw octets away"
            );
        }
        ended
    }

    /// Hands the outstation the store's next records while they fit, then
    /// the backlog and the loss count.
    fn feed(&mut self, telemetry: &mut Telemetry) {
        let now = millis(&self.clock);
        while self.station.room() >= RECORD_EVENTS {
            let Some(out) = telemetry.next_to_send() else {
                break;
            };
            let sequence = out.record.sequence;
            let sample = out.record.payload;
            let in_force = sample.lease_w.is_some();
            if self.in_force != Some(in_force) {
                // The lease's state is class 1, and in no record: a record's
                // events are all of one class, so a class 2 read releases it
                // whole.
                let change = [Update {
                    index: binary::LEASE_IN_FORCE,
                    value: Value::Binary(in_force),
                    flags: flags::ONLINE,
                    class: Some(Class::One),
                }];
                match self.station.push_record(now, None, sample.time_ms, &change) {
                    Ok(()) => self.in_force = Some(in_force),
                    Err(e) => error!(?e, "the outstation refused the lease's state"),
                }
            }
            let lease = |value: Option<i32>| match value {
                Some(value) => (value as f32, flags::ONLINE),
                None => (0.0, 0),
            };
            let (lease_w, lease_w_flags) = lease(sample.lease_w);
            let (lease_var, lease_var_flags) = lease(sample.lease_var);
            let record = [
                event(analog::OUTPUT_W, sample.output_w as f32, flags::ONLINE),
                event(analog::OUTPUT_VAR, sample.output_var as f32, flags::ONLINE),
                event(
                    analog::SOC_PERMILLE,
                    f32::from(sample.soc_permille),
                    flags::ONLINE,
                ),
                event(analog::LEASE_W, lease_w, lease_w_flags),
                event(analog::LEASE_VAR, lease_var, lease_var_flags),
            ];
            match self
                .station
                .push_record(now, Some(sequence), sample.time_ms, &record)
            {
                Ok(()) => {
                    self.first.get_or_insert(sequence);
                    self.last_time_ms = Some(sample.time_ms);
                    if out.replay {
                        self.health.replayed();
                    }
                }
                // Room was checked and the store hands records over in
                // order, so this is a fault here, not the master's.
                Err(e) => error!(?e, sequence, "the outstation refused a record"),
            }
        }
        let Some(time_ms) = self.last_time_ms else {
            return;
        };
        let backlog = telemetry.pending();
        if self.backlog != Some(backlog) {
            let current = [Update {
                index: analog::BACKLOG,
                value: Value::Analog(backlog as f32),
                flags: flags::ONLINE,
                class: None,
            }];
            if self
                .station
                .push_record(now, None, time_ms, &current)
                .is_ok()
            {
                self.backlog = Some(backlog);
            }
        }
        let lost = telemetry.lost();
        if lost != self.lost && self.station.room() > 0 {
            let change = [Update {
                index: counter::LOST,
                value: Value::Counter(u32::try_from(lost).unwrap_or(u32::MAX)),
                flags: flags::ONLINE,
                class: Some(Class::Three),
            }];
            if self
                .station
                .push_record(now, None, time_ms, &change)
                .is_ok()
            {
                // The store refused samples since the last count: IIN2.3
                // tells the master something was lost, the counter how much.
                if lost > self.lost {
                    self.station.mark_overflow();
                }
                self.lost = lost;
            }
        }
    }

    /// Deletes from the store every record the master has confirmed whole.
    async fn release(&mut self, telemetry: &mut Telemetry) {
        let Some(first) = self.first else {
            return;
        };
        let Some(through) = self.station.released_below().checked_sub(1) else {
            return;
        };
        if through < first || self.acked.is_some_and(|acked| acked >= through) {
            return;
        }
        telemetry.ack(through);
        self.acked = Some(through);
        self.health.acked();
        settle().await;
    }
}

/// A record's change to an analog input, as a class 2 event.
fn event(index: u16, value: f32, flags: u8) -> Update {
    Update {
        index,
        value: Value::Analog(value),
        flags,
        class: Some(Class::Two),
    }
}

/// The next connection to the listener while there is one to listen on,
/// and never otherwise.
async fn accept_while(
    listener: Option<&TcpListener>,
    listening: bool,
) -> io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) if listening => listener.accept().await,
        _ => std::future::pending().await,
    }
}

fn log_end(ended: Ended) {
    match ended {
        Ended::Closed => warn!("the DNP3 master closed the connection"),
        Ended::Failed(e) => warn!("lost the connection to the DNP3 master: {e}"),
        Ended::Replaced(_) | Ended::Stopped => {}
    }
}

/// The outstation's time: milliseconds on the control loop's clock.
fn millis(clock: &Clock) -> u64 {
    u64::try_from(clock.now().since_start().as_millis()).unwrap_or(u64::MAX)
}

/// Turns on TCP's keepalive, and gives unacknowledged writes a minute, so a
/// master that vanished without closing the connection is noticed in about
/// a minute, not after the kernel's quarter of an hour of retries. DNP3's
/// own keep-alive is a link status request, and this outstation's link
/// layer only answers requests, so it leaves that to TCP.
fn keep_alive(stream: &TcpStream) {
    let fd = stream.as_raw_fd();
    let set = |level: libc::c_int, name: libc::c_int, value: libc::c_int| {
        // SAFETY: the descriptor is the stream's open socket for the whole
        // call, and `value` is a c_int that outlives it, with its size
        // given.
        let result = unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                (&raw const value).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    let set_all = set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)
        .and_then(|()| set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 30))
        .and_then(|()| set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10))
        .and_then(|()| set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3))
        .and_then(|()| set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 60_000));
    if let Err(e) = set_all {
        warn!("can't set TCP keepalive on the DNP3 connection: {e}");
    }
}

#[cfg(test)]
mod tests;
