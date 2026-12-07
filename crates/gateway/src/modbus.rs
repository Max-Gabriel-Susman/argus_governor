//! A battery behind its own controller, over Modbus TCP (`--battery modbus`):
//! on the bench, the battery simulator in `sim/battery`. The register map
//! comes from a device profile (see `governor_node::profile`).
//!
//! Two ends. The control loop holds a `Battery`: each step it asks for the
//! controller's output and advances the heartbeat, and it takes the state of
//! charge from the latest reading, which counts only while it's fresh. The
//! link, a task of its own, connects, reads the scale factors, enables the
//! battery and opens its gates, then every period writes the setpoints and
//! the heartbeat the control loop last asked for and reads back the output
//! and the state of charge. Any failure drops the connection, and the link
//! connects again a second later.
//!
//! The heartbeat counts control steps, not link periods, so it stops
//! changing when the control loop stops, whatever the link is doing. That's
//! what the battery's own protective limit watches: once the heartbeat has
//! stayed the same for its timeout, it ramps to 0 W and 0 var by itself.
//! When the readings stop instead, the controller sees no state of charge and
//! ramps the setpoints to 0, the same way it does for the battery in the
//! gateway.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use governor_core::time::Instant;
use governor_core::units::Soc;
use governor_modbus::tcp::{self, Header};
use governor_modbus::{ExceptionCode, Registers, Request, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::clock::Clock;
use governor_node::profile::json::Named;
use governor_node::profile::{Map, Measured, Profile, Read, ResolveError, Unreadable, Write};

/// How long one request may take before the connection counts as dead.
const TIMEOUT: Duration = Duration::from_millis(500);

/// How long the link waits before connecting again.
const RETRY: Duration = Duration::from_secs(1);

/// How old a reading may be and still count: five control periods.
pub const FRESH: Duration = Duration::from_millis(500);

/// What the control loop asks of the battery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Command {
    pub beat: u16,
    pub output_mw: i64,
    pub output_mvar: i64,
}

/// What the battery reported, and when the link read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub measured: Measured,
    pub at: Instant,
}

/// The control loop's end.
pub struct Battery {
    commands: watch::Sender<Command>,
    readings: watch::Receiver<Option<Reading>>,
    beat: u16,
}

/// The link's end.
pub struct Ends {
    pub commands: watch::Receiver<Command>,
    pub readings: watch::Sender<Option<Reading>>,
}

impl Battery {
    pub fn new() -> (Self, Ends) {
        let (commands_tx, commands_rx) = watch::channel(Command::default());
        let (readings_tx, readings_rx) = watch::channel(None);
        let battery = Self {
            commands: commands_tx,
            readings: readings_rx,
            beat: 0,
        };
        let ends = Ends {
            commands: commands_rx,
            readings: readings_tx,
        };
        (battery, ends)
    }

    /// Asks for an output, and advances the heartbeat.
    pub fn ask(&mut self, output_mw: i64, output_mvar: i64) {
        self.beat = self.beat.wrapping_add(1);
        self.commands.send_replace(Command {
            beat: self.beat,
            output_mw,
            output_mvar,
        });
    }

    /// The latest reading, if it was read no more than `FRESH` before `now`.
    pub fn fresh(&self, now: Instant) -> Option<Measured> {
        let reading = (*self.readings.borrow())?;
        (now.saturating_duration_since(reading.at) <= FRESH).then_some(reading.measured)
    }

    /// The state of charge, if a fresh reading has one.
    pub fn soc(&self, now: Instant) -> Option<Soc> {
        self.fresh(now).map(|m| m.soc)
    }

    /// The last state of charge read, however old.
    pub fn last_soc(&self) -> Option<Soc> {
        self.readings.borrow().map(|r| r.measured.soc)
    }
}

/// Why a connection was dropped.
#[derive(Debug)]
pub enum Error {
    Connect(io::Error),
    /// The connection failed after it was made.
    Io(io::Error),
    /// The battery answered with bytes that aren't Modbus, or that don't
    /// answer the request.
    Protocol(governor_modbus::Error),
    Exception(u16, ExceptionCode),
    TimedOut,
    Profile(ResolveError),
    Unreadable(Unreadable),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "can't connect: {e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Protocol(e) => write!(f, "a response that isn't one: {e}"),
            Self::Exception(address, code) => {
                write!(f, "the device refused a request at {address}: {code:?}")
            }
            Self::TimedOut => write!(f, "no answer within {} ms", TIMEOUT.as_millis()),
            Self::Profile(e) => write!(f, "{e}"),
            Self::Unreadable(u) => {
                write!(
                    f,
                    "the battery's register at {} can't be read as a value",
                    u.address
                )
            }
        }
    }
}

/// A Modbus TCP client on one connection, through governor_modbus: one
/// request at a time, each answered before the next goes, under a
/// transaction identifier of its own.
pub struct Context {
    stream: TcpStream,
    unit: u8,
    transaction: u16,
    buf: [u8; tcp::MAX_ADU],
}

impl Context {
    /// Sends `request` and returns the registers a read gave (none for a
    /// write), all within the timeout. A response must carry the request's
    /// transaction and unit and answer it; an exception is an error naming
    /// the request's first register.
    pub async fn call(&mut self, request: Request<'_>) -> Result<Vec<u16>, Error> {
        match tokio::time::timeout(TIMEOUT, self.exchange(&request)).await {
            Err(_) => Err(Error::TimedOut),
            Ok(result) => result,
        }
    }

    async fn exchange(&mut self, request: &Request<'_>) -> Result<Vec<u16>, Error> {
        self.transaction = self.transaction.wrapping_add(1);
        let header = Header {
            transaction: self.transaction,
            unit: self.unit,
        };
        let n = tcp::encode(&mut self.buf, header, request).map_err(Error::Protocol)?;
        self.stream
            .write_all(&self.buf[..n])
            .await
            .map_err(Error::Io)?;
        let head: &mut [u8; tcp::HEADER] = (&mut self.buf[..tcp::HEADER]).try_into().unwrap();
        self.stream.read_exact(head).await.map_err(Error::Io)?;
        let (got, n) = tcp::header(head).map_err(Error::Protocol)?;
        let pdu = &mut self.buf[tcp::HEADER..tcp::HEADER + n];
        self.stream.read_exact(pdu).await.map_err(Error::Io)?;
        if got != header {
            return Err(Error::Protocol(governor_modbus::Error::Mismatch));
        }
        let response = Response::decode(pdu).map_err(Error::Protocol)?;
        response.answers(request).map_err(Error::Protocol)?;
        match response {
            Response::Exception(e) => Err(Error::Exception(request.address(), e.code)),
            Response::ReadHoldingRegisters { values } => Ok(values.iter().collect()),
            Response::WriteSingleRegister { .. } | Response::WriteMultipleRegisters { .. } => {
                Ok(Vec::new())
            }
        }
    }
}

async fn write(ctx: &mut Context, w: &Write) -> Result<(), Error> {
    ctx.call(Request::WriteMultipleRegisters {
        address: w.address,
        values: Registers::Words(w.words()),
    })
    .await
    .map(|_| ())
}

async fn read(ctx: &mut Context, r: Read) -> Result<Vec<u16>, Error> {
    ctx.call(Request::ReadHoldingRegisters {
        address: r.address,
        quantity: r.count,
    })
    .await
}

impl Context {
    /// Connects to the device at `address`, within the timeout, to talk to
    /// unit `unit` there.
    pub async fn open(address: SocketAddr, unit: u8) -> Result<Self, Error> {
        let stream = match tokio::time::timeout(TIMEOUT, TcpStream::connect(address)).await {
            Err(_) => return Err(Error::TimedOut),
            Ok(Err(e)) => return Err(Error::Connect(e)),
            Ok(Ok(stream)) => stream,
        };
        // Each request is small and waited on, so it goes at once.
        stream.set_nodelay(true).map_err(Error::Connect)?;
        Ok(Self {
            stream,
            unit,
            transaction: 0,
            buf: [0; tcp::MAX_ADU],
        })
    }
}

/// Connects, reads the scale factors, and enables the battery.
pub async fn connect(address: SocketAddr, profile: &Profile) -> Result<(Context, Map), Error> {
    let mut ctx = Context::open(address, profile.unit_id).await?;
    let mut scales = Vec::new();
    for at in profile.scale_registers() {
        let words = read(
            &mut ctx,
            Read {
                address: at,
                count: 1,
            },
        )
        .await?;
        let [word] = words[..] else {
            return Err(Error::Unreadable(Unreadable { address: at }));
        };
        scales.push((at, word));
    }
    let map = profile.resolve(&scales).map_err(Error::Profile)?;
    for w in map.setup() {
        write(&mut ctx, &w).await?;
    }
    Ok((ctx, map))
}

/// One period's exchange: the setpoints and the heartbeat out, the readings
/// back.
pub async fn exchange(ctx: &mut Context, map: &Map, command: Command) -> Result<Measured, Error> {
    for w in map.period(command.beat, command.output_mw, command.output_mvar) {
        write(ctx, &w).await?;
    }
    let [w, var, soc] = map.reads();
    let w = read(ctx, w).await?;
    let var = read(ctx, var).await?;
    let soc = read(ctx, soc).await?;
    map.measured(&w, &var, &soc).map_err(Error::Unreadable)
}

/// The link: connects, and exchanges every `period` until something fails,
/// then connects again. Runs until the gateway stops.
pub async fn run(address: SocketAddr, profile: Named, clock: Clock, period: Duration, ends: Ends) {
    let Ends { commands, readings } = ends;
    // Each streak of failures is logged once.
    let mut failing = false;
    loop {
        match connect(address, &profile.profile).await {
            Ok((mut ctx, map)) => {
                info!(%address, profile = %profile.name, "battery connected, enabled and its setpoints unlocked");
                failing = false;
                let mut tick = tokio::time::interval(period);
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let command = *commands.borrow();
                    match exchange(&mut ctx, &map, command).await {
                        Ok(measured) => {
                            readings.send_replace(Some(Reading {
                                measured,
                                at: clock.now(),
                            }));
                        }
                        Err(e) => {
                            warn!(%address, "battery link dropped: {e}");
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    warn!(%address, "no battery: {e}; trying again every second");
                }
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use governor_node::profile::json as profile;

    const SUNSPEC: &str = include_str!("../../../profiles/sunspec.json");
    const AWKWARD: &str = include_str!("../../../profiles/vendor-awkward.json");

    /// What a stand-in device holds and has been asked.
    #[derive(Default)]
    pub(crate) struct State {
        pub(crate) registers: BTreeMap<u16, u16>,
        /// Every write, in order: its address and registers.
        pub(crate) writes: Vec<(u16, Vec<u16>)>,
        /// The unit ID of each request.
        pub(crate) units: Vec<u8>,
        /// Answer the next write to this address with an illegal data value.
        pub(crate) refuse: Option<u16>,
        /// How many connections it has accepted.
        pub(crate) connections: usize,
        /// Answer the next request under another transaction identifier.
        pub(crate) stray: bool,
    }

    /// A stand-in for a Modbus TCP device on a loopback port: function codes
    /// 3 and 16, over registers it holds. Reading or writing a register it
    /// doesn't hold is an illegal data address (exception 2). It takes one
    /// connection at a time, for as long as the test runs.
    pub(crate) async fn device(state: Arc<Mutex<State>>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                state.lock().unwrap().connections += 1;
                serve(stream, state.clone()).await;
            }
        });
        address
    }

    async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) {
        loop {
            let mut header = [0; 7];
            if stream.read_exact(&mut header).await.is_err() {
                return;
            }
            let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
            let mut pdu = vec![0; length - 1];
            if stream.read_exact(&mut pdu).await.is_err() {
                return;
            }
            let word = |i: usize| u16::from_be_bytes([pdu[i], pdu[i + 1]]);
            let (address, count) = (word(1), word(3));
            let reply = {
                let mut s = state.lock().unwrap();
                s.units.push(header[6]);
                let span = address..address + count;
                let held = span.clone().all(|a| s.registers.contains_key(&a));
                match pdu[0] {
                    _ if !held => vec![pdu[0] | 0x80, 2],
                    16 if s.refuse == Some(address) => {
                        s.refuse = None;
                        vec![pdu[0] | 0x80, 3]
                    }
                    3 => {
                        let mut reply = vec![3, (2 * count) as u8];
                        for a in span {
                            reply.extend(s.registers[&a].to_be_bytes());
                        }
                        reply
                    }
                    16 => {
                        let words: Vec<u16> =
                            (0..usize::from(count)).map(|i| word(6 + 2 * i)).collect();
                        for (a, w) in span.zip(&words) {
                            s.registers.insert(a, *w);
                        }
                        s.writes.push((address, words));
                        pdu[..5].to_vec()
                    }
                    _ => vec![pdu[0] | 0x80, 1],
                }
            };
            let mut frame = header[..4].to_vec();
            if std::mem::take(&mut state.lock().unwrap().stray) {
                frame[1] = frame[1].wrapping_add(1);
            }
            frame.extend(((reply.len() + 1) as u16).to_be_bytes());
            frame.push(header[6]);
            frame.extend(reply);
            if stream.write_all(&frame).await.is_err() {
                return;
            }
        }
    }

    /// A stand-in holding the SunSpec map's registers the gateway touches,
    /// with W_SF 1 (tens of watts), where the profile says 0, and Pct_SF -1.
    fn sunspec_device() -> State {
        let mut registers = BTreeMap::new();
        for a in [40186, 40189, 40280, 40282] {
            registers.insert(a, 0);
        }
        registers.insert(40186, 1);
        registers.insert(40300, (-1_i16) as u16);
        for a in [
            40080, 40082, 40296, 40367, 40368, 40247, 40248, 40249, 40250, 40260, 40261, 40263,
            40264,
        ] {
            registers.insert(a, 0);
        }
        registers.insert(40080, 300);
        registers.insert(40082, (-150_i16) as u16);
        registers.insert(40296, 497);
        State {
            registers,
            ..State::default()
        }
    }

    fn awkward_device() -> State {
        let mut registers = BTreeMap::new();
        for a in (1000..1008).chain(1010..1018) {
            registers.insert(a, 0);
        }
        // 3000 W and 1500 var, low word first in tens; 49.79 %.
        registers.insert(1002, 300);
        registers.insert(1004, 150);
        registers.insert(1001, 4979);
        State {
            registers,
            ..State::default()
        }
    }

    #[tokio::test]
    async fn connecting_reads_the_scale_factors_then_enables_and_opens_the_gates() {
        let state = Arc::new(Mutex::new(sunspec_device()));
        let address = device(state.clone()).await;
        let profile = profile::parse(SUNSPEC).unwrap();
        let (mut ctx, map) = connect(address, &profile.profile).await.unwrap();
        {
            let s = state.lock().unwrap();
            let writes: Vec<u16> = s.writes.iter().map(|(a, _)| *a).collect();
            assert_eq!(writes, [40368, 40247, 40248, 40260, 40261]);
            assert!(s.units.iter().all(|&u| u == 1), "unit 1, from the profile");
        }
        // The device's W_SF (1), not the profile's (0): 300 is 3000 W.
        let measured = exchange(&mut ctx, &map, Command::default()).await.unwrap();
        assert_eq!(measured.output_mw, 3_000_000);
        assert_eq!(measured.output_mvar, -150_000);
        assert_eq!(measured.soc, Soc::from_permille(497));
    }

    #[tokio::test]
    async fn each_exchange_writes_the_setpoints_then_the_heartbeat_and_reads_back() {
        let state = Arc::new(Mutex::new(awkward_device()));
        let address = device(state.clone()).await;
        let profile = profile::parse(AWKWARD).unwrap();
        let (mut ctx, map) = connect(address, &profile.profile).await.unwrap();
        let command = Command {
            beat: 9,
            output_mw: 2_500_000,
            output_mvar: -1_000_000,
        };
        let measured = exchange(&mut ctx, &map, command).await.unwrap();
        assert_eq!(
            measured,
            Measured {
                output_mw: 3_000_000,
                output_mvar: 1_500_000,
                soc: Soc::from_permille(497),
            }
        );
        let s = state.lock().unwrap();
        assert!(s.units.iter().all(|&u| u == 7), "unit 7, from the profile");
        let writes: Vec<(u16, Vec<u16>)> = s.writes.clone();
        assert_eq!(
            writes,
            [
                // The enable, then the unlock, before any setpoint.
                (1011, vec![1]),
                (1012, vec![0x55AA]),
                // 250 and -100 tens, low word first; then the beat.
                (1014, vec![250, 0]),
                (1016, vec![(-100_i16) as u16, 0xFFFF]),
                (1010, vec![9]),
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_write_is_an_error() {
        let mut device_state = awkward_device();
        device_state.refuse = Some(1014);
        let state = Arc::new(Mutex::new(device_state));
        let address = device(state.clone()).await;
        let profile = profile::parse(AWKWARD).unwrap();
        let (mut ctx, map) = connect(address, &profile.profile).await.unwrap();
        let e = exchange(&mut ctx, &map, Command::default())
            .await
            .unwrap_err();
        assert!(
            matches!(e, Error::Exception(1014, ExceptionCode::IllegalDataValue)),
            "{e}"
        );
        // Nothing after the refused write was sent.
        assert_eq!(state.lock().unwrap().writes.len(), 2);
    }

    #[tokio::test]
    async fn a_device_without_a_register_the_map_needs_is_an_error() {
        let mut device_state = sunspec_device();
        device_state.registers.remove(&40296);
        let state = Arc::new(Mutex::new(device_state));
        let address = device(state).await;
        let profile = profile::parse(SUNSPEC).unwrap();
        let (mut ctx, map) = connect(address, &profile.profile).await.unwrap();
        let e = exchange(&mut ctx, &map, Command::default())
            .await
            .unwrap_err();
        assert!(
            matches!(
                e,
                Error::Exception(40296, ExceptionCode::IllegalDataAddress)
            ),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_scale_factor_the_device_doesnt_implement_stops_the_connection() {
        let mut device_state = sunspec_device();
        device_state.registers.insert(40280, 0x8000);
        let state = Arc::new(Mutex::new(device_state));
        let address = device(state.clone()).await;
        let profile = profile::parse(SUNSPEC).unwrap();
        let e = connect(address, &profile.profile).await.err().unwrap();
        assert!(matches!(e, Error::Profile(_)), "{e}");
        assert!(state.lock().unwrap().writes.is_empty(), "nothing enabled");
    }

    #[tokio::test]
    async fn an_answer_under_another_transaction_is_an_error() {
        let mut device_state = sunspec_device();
        device_state.stray = true;
        let state = Arc::new(Mutex::new(device_state));
        let address = device(state.clone()).await;
        let profile = profile::parse(SUNSPEC).unwrap();
        let e = connect(address, &profile.profile).await.err().unwrap();
        assert!(
            matches!(e, Error::Protocol(governor_modbus::Error::Mismatch)),
            "{e}"
        );
        assert!(state.lock().unwrap().writes.is_empty(), "nothing enabled");
    }

    #[tokio::test]
    async fn a_closed_port_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let profile = profile::parse(SUNSPEC).unwrap();
        assert!(matches!(
            connect(address, &profile.profile).await,
            Err(Error::Connect(_))
        ));
    }

    /// Waits, a few milliseconds at a time, until the stand-in's state meets
    /// `done`, or fails the test after 5 s.
    async fn until(state: &Arc<Mutex<State>>, what: &str, done: impl Fn(&State) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done(&state.lock().unwrap()) {
            assert!(tokio::time::Instant::now() < deadline, "never saw {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The heartbeats the link has written, in order (the awkward map's
    /// heartbeat is at 1010).
    fn beats(s: &State) -> Vec<u16> {
        s.writes
            .iter()
            .filter(|(a, _)| *a == 1010)
            .map(|(_, w)| w[0])
            .collect()
    }

    #[tokio::test]
    async fn the_link_writes_the_control_loops_heartbeat_however_many_exchanges_it_makes() {
        let state = Arc::new(Mutex::new(awkward_device()));
        let address = device(state.clone()).await;
        let profile = profile::parse(AWKWARD).unwrap();
        let (mut battery, ends) = Battery::new();
        battery.ask(2_500_000, 0);
        let link = tokio::spawn(run(
            address,
            profile,
            Clock::start().unwrap(),
            Duration::from_millis(5),
            ends,
        ));
        // The control loop asks nothing more for 10 of the link's periods:
        // the heartbeat it last asked for goes out each time, unchanged, so
        // the battery's own timeout would see a stalled loop.
        until(&state, "10 exchanges", |s| beats(s).len() >= 10).await;
        assert!(beats(&state.lock().unwrap()).iter().all(|&b| b == 1));
        assert_eq!(battery.last_soc(), Some(Soc::from_permille(497)));
        // One more step of the control loop: the next heartbeat.
        battery.ask(2_500_000, 0);
        until(&state, "heartbeat 2", |s| beats(s).contains(&2)).await;
        link.abort();
        let beats = beats(&state.lock().unwrap());
        let first_2 = beats.iter().position(|&b| b == 2).unwrap();
        assert!(beats[..first_2].iter().all(|&b| b == 1), "{beats:?}");
        assert!(beats[first_2..].iter().all(|&b| b == 2), "{beats:?}");
    }

    #[tokio::test]
    async fn after_a_failed_exchange_the_link_connects_again_and_sets_the_battery_up_again() {
        // Each map's setup (the enable, then SunSpec's gates or the awkward
        // map's unlock) and its real power setpoint, which the stand-in
        // refuses once, as a battery that locked itself would.
        for (json, device_state, setup, setpoint) in [
            (
                SUNSPEC,
                sunspec_device(),
                &[40368, 40247, 40248, 40260, 40261][..],
                40249,
            ),
            (AWKWARD, awkward_device(), &[1011, 1012][..], 1014),
        ] {
            let mut device_state = device_state;
            device_state.refuse = Some(setpoint);
            let state = Arc::new(Mutex::new(device_state));
            let address = device(state.clone()).await;
            let (mut battery, ends) = Battery::new();
            battery.ask(2_500_000, 0);
            let started = tokio::time::Instant::now();
            let link = tokio::spawn(run(
                address,
                profile::parse(json).unwrap(),
                Clock::start().unwrap(),
                Duration::from_millis(5),
                ends,
            ));
            until(&state, "a second connection", |s| s.connections == 2).await;
            let reconnected = started.elapsed();
            until(&state, "a setpoint accepted", |s| {
                s.writes.iter().any(|(a, _)| *a == setpoint)
            })
            .await;
            link.abort();
            assert!(
                (RETRY..RETRY * 3).contains(&reconnected),
                "connected again after {reconnected:?}"
            );
            let writes: Vec<u16> = state
                .lock()
                .unwrap()
                .writes
                .iter()
                .map(|(a, _)| *a)
                .collect();
            let n = setup.len();
            // The setup, the refused setpoint (not taken, so not listed),
            // then the setup again before the next setpoint.
            assert_eq!(&writes[..n], setup, "{writes:?}");
            assert_eq!(&writes[n..2 * n], setup, "{writes:?}");
            assert_eq!(writes[2 * n], setpoint, "{writes:?}");
        }
    }

    fn reading(at_ms: u64, soc: u16) -> Option<Reading> {
        Some(Reading {
            measured: Measured {
                output_mw: 0,
                output_mvar: 0,
                soc: Soc::from_permille(soc),
            },
            at: Instant::from_millis(at_ms),
        })
    }

    #[test]
    fn each_ask_changes_the_heartbeat_and_carries_the_output() {
        let (mut battery, ends) = Battery::new();
        assert_eq!(*ends.commands.borrow(), Command::default());
        battery.ask(3_000_000, -1_500_000);
        assert_eq!(
            *ends.commands.borrow(),
            Command {
                beat: 1,
                output_mw: 3_000_000,
                output_mvar: -1_500_000,
            }
        );
        battery.ask(0, 0);
        assert_eq!(ends.commands.borrow().beat, 2);
        battery.beat = u16::MAX;
        battery.ask(0, 0);
        assert_eq!(ends.commands.borrow().beat, 0, "it wraps");
    }

    #[test]
    fn a_reading_counts_only_while_it_is_fresh() {
        let (battery, ends) = Battery::new();
        assert_eq!(battery.soc(Instant::from_millis(0)), None);
        assert_eq!(battery.last_soc(), None);
        ends.readings.send_replace(reading(1000, 497));
        assert_eq!(
            battery.soc(Instant::from_millis(1000)),
            Some(Soc::from_permille(497))
        );
        assert_eq!(
            battery.soc(Instant::from_millis(1500)),
            Some(Soc::from_permille(497))
        );
        assert_eq!(battery.soc(Instant::from_millis(1501)), None);
        assert_eq!(battery.last_soc(), Some(Soc::from_permille(497)));
    }
}
