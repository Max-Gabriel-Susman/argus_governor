//! The node as master of the field: the PLC and the battery's controller,
//! each at a unit ID of its own (docs/register-map.md), over the RS-485 bus
//! on COM2 (Modbus RTU) or the field network on the second Ethernet port
//! (Modbus TCP, a connection to each). No I/O here. The layer around it
//! sends the frame `poll` writes, hands back each reply, and calls `poll`
//! again by the instant it returns.
//!
//! Over TCP the rules are the same, with three differences. A request goes
//! to the slave [`Master::sending_to`] names, on that slave's connection.
//! Each request carries a transaction identifier of its own, and a reply
//! counts only with the identifier of the request still waiting: a TCP
//! stream delivers a reply that came too late after all, where RS-485
//! loses it, and that reply mustn't be taken for the next request's. And
//! the wire time is only the turnaround allowance, as the network's own
//! time is too short to count beside it. A slave whose connection is down
//! gets its request dropped by the layer around, and so times out as a
//! silent one does.
//!
//! A cycle polls each slave in turn, one request at a time, the PLC first:
//! its heartbeat, then its state block. Then the battery: its setpoints and
//! heartbeat, then its output, reactive output and state of charge. A cycle
//! starts at most once a period; one that runs long is followed at once by
//! the next, with no catching up.
//!
//! The heartbeats count control steps (`Command::beat`), not cycles, so
//! they stop changing when the control loop stops, whatever the bus is
//! doing.
//!
//! A slave gets `retries` retries in a cycle, all told, not per request. A
//! slave that misses more than that in one cycle counts as down: the rest
//! of its requests are skipped, and it's tried again, once, in the first
//! cycle that starts `PROBE_AFTER` later. That bounds what a silent slave
//! can cost a cycle, which is what the budget below counts on.
//!
//! The battery is connected again each time it comes back: its scale
//! factors read, then its enable, gates and write enable written, the same
//! steps as `governor_node::profile` gives the gateway. Those steps run at
//! most `BATTERY_JOBS` to a cycle, so connecting never makes a cycle longer
//! than polling does.

use core::fmt;
use core::time::Duration;

use governor_core::time::Instant;
use governor_core::units::Soc;
use governor_modbus::rtu::line::{Format, Timing};
use governor_modbus::{ExceptionCode, Registers, Request, Response};
use governor_modbus::{rtu, tcp};

use crate::List;
use crate::Odd;
use crate::link;
use crate::plc::{self, Status};
use crate::profile::{Map, Measured, Profile, Read, ResolveError, Unreadable, Write};

/// How old a reading may be and still count.
pub const FRESH: Duration = Duration::from_secs(1);

/// How long a slave that went down waits before it's tried again: short
/// enough that a slave back from a blip is tried again within the cycle or
/// two after, long enough that a dead one costs a timeout only twice a
/// second. A blip can still outlast `FRESH`: the cycle that takes the slave
/// down, this wait, the cycle that connects it again and the cycle that
/// reads it can add up to more than a second when cycles run long (a PLC
/// timing out in each, say), and until the next reading the controller
/// has no state of charge and ramps toward 0. The outage drill sees it now
/// and then under TCG, when the battery simulator answers late.
pub const PROBE_AFTER: Duration = Duration::from_millis(500);

/// The PLC's requests in a cycle: the heartbeat and the state block.
pub const PLC_JOBS: u16 = 2;

/// The battery's requests in a cycle: three writes and three reads, or
/// that many of the steps that connect it.
pub const BATTERY_JOBS: u16 = 6;

/// The highest unit ID a slave may have.
pub const MAX_UNIT: u8 = 247;

/// The largest change of the heartbeat the PLC reads as a beat, taken
/// modulo 65536: trip.st's `heartbeat_max_step`. Any other change is a jump,
/// which the PLC trips on (docs/register-map.md derives the 16).
pub const PLC_MAX_STEP: u32 = 16;

/// How long the PLC waits for a change of its heartbeat before it reads it
/// stale: trip.st's `heartbeat_quiet`, whatever `heartbeat_timeout` says.
pub const PLC_QUIET: Duration = Duration::from_secs(1);

// The control loop's own period has to leave the PLC room for a beat, with
// a cycle of no time at all.
const _: () =
    assert!(PLC_QUIET.as_millis() / crate::site::PERIOD.as_millis() < PLC_MAX_STEP as u128);

/// The most control steps the heartbeat can advance between two values
/// the PLC reads one after the other, with a worst cycle of `worst`: the
/// PLC goes `PLC_QUIET` at most between two changes before it reads the
/// heartbeat stale, and either write can carry a beat up to a worst cycle
/// older than the time it lands, so the steps in that time, and one for the
/// step under way.
pub fn plc_steps_between(worst: Duration) -> u32 {
    let window = PLC_QUIET.as_millis() + worst.as_millis();
    u32::try_from(window / crate::site::PERIOD.as_millis())
        .unwrap_or(u32::MAX)
        .saturating_add(1)
}

/// The longest frame the master writes: Modbus TCP's, which is longer than
/// RTU's.
pub const MAX_FRAME: usize = tcp::MAX_ADU;

/// What carries the requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// The RS-485 bus, Modbus RTU in this format.
    Rtu(Format),
    /// The field network, Modbus TCP.
    Tcp,
}

/// How the node runs the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub wire: Wire,
    /// How often a cycle starts, at most.
    pub period: Duration,
    /// How long a slave has to answer, from the request's last byte to the
    /// end of the reply.
    pub timeout: Duration,
    /// The retries a slave gets in one cycle, all told.
    pub retries: u8,
    /// What the budget allows a slave between a request and its reply: an
    /// allowance, not a measurement.
    pub turnaround: Duration,
    /// The shortest heartbeat timeout of the slaves: the PLC's 1 s.
    pub heartbeat_timeout: Duration,
}

impl Config {
    /// The defaults on the RS-485 bus: a 100 ms period, a 50 ms timeout,
    /// one retry, a 10 ms turnaround and the PLC's 1 s heartbeat timeout.
    pub const fn new(format: Format) -> Self {
        Self::on(Wire::Rtu(format))
    }

    /// The same defaults on the field network.
    pub const fn tcp() -> Self {
        Self::on(Wire::Tcp)
    }

    const fn on(wire: Wire) -> Self {
        Self {
            wire,
            period: Duration::from_millis(100),
            timeout: Duration::from_millis(50),
            retries: 1,
            turnaround: Duration::from_millis(10),
            heartbeat_timeout: Duration::from_secs(1),
        }
    }
}

/// What a cycle can take on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// A cycle with every slave answering within the turnaround allowance.
    pub wire: Duration,
    /// The most that slaves which stop answering can add to a cycle: the
    /// timeout times the tries (`retries` + 1) times the slaves.
    pub lost: Duration,
}

impl Budget {
    /// The longest a cycle can take.
    pub fn worst(&self) -> Duration {
        self.wire + self.lost
    }

    /// Whether the worst cycle stays well under a lease of `duration`: a
    /// quarter of it at most, so a change of setpoint, the ramp to 0 W
    /// included, reaches the battery long before the lease would run out
    /// again.
    pub fn fits_lease(&self, duration: Duration) -> bool {
        self.worst().saturating_mul(4) <= duration
    }
}

/// Why the node won't run the bus as configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A unit ID outside 1 to 247.
    Unit(u8),
    /// The PLC and the battery at the same unit ID.
    SameUnit(u8),
    /// A timeout too short for the longest reply to arrive in, even at
    /// once.
    TimeoutTooShort { needs: Duration },
    /// Two worst cycles would be longer than the shortest heartbeat
    /// timeout, so a slave could see its heartbeat go stale on a bus that
    /// is only slow.
    OverBudget {
        budget: Budget,
        heartbeat_timeout: Duration,
    },
    /// A worst cycle so long that the heartbeat could advance more than
    /// [`PLC_MAX_STEP`] steps between two writes the PLC reads one after
    /// the other, which it would take for a jump and trip on.
    PlcJump { steps: u32 },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unit(u) => write!(f, "unit ID {u} isn't 1 to {MAX_UNIT}"),
            Self::SameUnit(u) => write!(f, "the PLC and the battery are both unit {u}"),
            Self::TimeoutTooShort { needs } => write!(
                f,
                "the timeout is shorter than the longest reply takes: {} us",
                needs.as_micros()
            ),
            Self::OverBudget {
                budget,
                heartbeat_timeout,
            } => write!(
                f,
                "a cycle can take {} ms, and two of them don't fit the {} ms heartbeat timeout",
                budget.worst().as_millis(),
                heartbeat_timeout.as_millis()
            ),
            Self::PlcJump { steps } => write!(
                f,
                "a cycle can take so long that the PLC could see the heartbeat move {steps} steps at once, \
                 more than the {PLC_MAX_STEP} it reads as a beat"
            ),
        }
    }
}

/// What the control loop last asked of the field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// Advanced once a control step; both heartbeats carry it.
    pub beat: u16,
    pub output_mw: i64,
    pub output_mvar: i64,
}

/// What the serial layer does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Send the first `len` bytes of the buffer, once the line has been
    /// silent for 3.5 characters, then call `poll` again.
    Send(usize),
    /// Call `poll` again by then, or sooner with a frame.
    Wait(Instant),
}

/// Why a slave went down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No answer, or none in time, after every try the cycle had left.
    Silent,
    /// A frame with a good CRC that isn't a response, or doesn't answer
    /// the request.
    Protocol(governor_modbus::Error),
    /// An exception, for a request at this register.
    Exception(u16, ExceptionCode),
    /// A battery register that doesn't read as a value.
    Unreadable(Unreadable),
    /// A scale factor the profile can't use.
    Profile(ResolveError),
    /// A PLC state block the register map doesn't allow.
    Odd(Odd),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Silent => write!(f, "no answer in time"),
            Self::Protocol(e) => write!(f, "a reply that isn't one: {e:?}"),
            Self::Exception(address, code) => {
                write!(f, "refused a request at {address}: {code:?}")
            }
            Self::Unreadable(u) => write!(f, "register {} doesn't read as a value", u.address),
            Self::Profile(e) => write!(f, "{e}"),
            Self::Odd(o) => write!(f, "{o}"),
        }
    }
}

/// Where a slave stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Answering. A battery is also connected once it reads.
    Up,
    /// Down, and why.
    Down(Fault),
}

/// The two slaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Plc,
    Battery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Read(Read),
    Write(Write),
}

impl Job {
    fn request(&self) -> Request<'_> {
        match self {
            Self::Read(r) => Request::ReadHoldingRegisters {
                address: r.address,
                quantity: r.count,
            },
            Self::Write(w) => Request::WriteMultipleRegisters {
                address: w.address,
                values: Registers::Words(w.words()),
            },
        }
    }
}

/// A slave's standing between cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Health {
    state: State,
    /// When a down slave may be tried again.
    probe_at: Instant,
}

impl Health {
    fn up() -> Self {
        Self {
            state: State::Up,
            probe_at: Instant::ZERO,
        }
    }
}

struct PlcSlave {
    unit: u8,
    health: Health,
    status: Option<(Status, Instant)>,
}

struct BatterySlave {
    unit: u8,
    profile: Profile,
    health: Health,
    /// The scale factors read so far while connecting.
    scales: List<(u16, u16), 5>,
    /// The map, once the scale factors are in.
    map: Option<Map>,
    /// How many of the map's setup writes have gone.
    setup: usize,
    /// Whether the setup is done and the battery is polled.
    ready: bool,
    /// The registers read this cycle: output, reactive output, SOC.
    words: [[u16; 2]; 3],
    reading: Option<(Measured, Instant)>,
}

impl BatterySlave {
    fn disconnect(&mut self) {
        self.scales = List::new();
        self.map = None;
        self.setup = 0;
        self.ready = false;
    }
}

struct Cycle {
    started: Instant,
    who: Who,
    /// Requests answered for this slave in this cycle.
    step: u16,
    /// Requests this slave missed in this cycle.
    misses: u8,
    /// Whether the battery started this cycle connecting.
    connecting: bool,
    /// Whether any slave took part.
    polled: bool,
}

#[derive(Clone, Copy)]
struct Pending {
    who: Who,
    unit: u8,
    /// Its transaction identifier, over TCP.
    transaction: u16,
    job: Job,
    deadline: Instant,
}

/// The field bus's master.
pub struct Master {
    config: Config,
    /// The line's timing, on the RS-485 bus.
    timing: Option<Timing>,
    budget: Budget,
    plc: Option<PlcSlave>,
    battery: Option<BatterySlave>,
    cycle: Option<Cycle>,
    next_cycle: Instant,
    pending: Option<Pending>,
    /// A request to send again after a miss.
    again: Option<Job>,
    timeouts: u32,
    strays: u32,
    cycle_time: Option<Duration>,
    /// The next request's transaction identifier, over TCP.
    transaction: u16,
}

/// The bytes of a write's request and its reply.
fn write_frames(words: u16) -> (u64, u64) {
    (9 + 2 * u64::from(words), 8)
}

/// The bytes of a read's request and its reply.
fn read_frames(count: u16) -> (u64, u64) {
    (8, 5 + 2 * u64::from(count))
}

fn nanos(ns: u64) -> Duration {
    Duration::from_nanos(ns)
}

impl Master {
    /// A master for the PLC at unit `plc` and the battery at unit
    /// `battery`, either of them absent, starting its first cycle at `now`.
    pub fn new(
        config: Config,
        plc: Option<u8>,
        battery: Option<(u8, Profile)>,
        now: Instant,
    ) -> Result<Self, Refused> {
        for unit in plc.iter().chain(battery.as_ref().map(|(u, _)| u)) {
            if *unit == 0 || *unit > MAX_UNIT {
                return Err(Refused::Unit(*unit));
            }
        }
        if let (Some(p), Some((b, _))) = (plc, &battery)
            && p == *b
        {
            return Err(Refused::SameUnit(p));
        }
        let timing = match config.wire {
            Wire::Rtu(format) => Some(Timing::new(format)),
            Wire::Tcp => None,
        };
        let (budget, longest_reply) = Self::reckon(&config, timing.as_ref(), plc, battery.as_ref());
        // On the bus, a reply can't end sooner than its bytes take, plus
        // the silence that tells the receiver it has ended.
        if let Some(timing) = &timing {
            let needs = nanos(longest_reply * timing.char_ns + timing.inter_frame_ns);
            if config.timeout <= needs {
                return Err(Refused::TimeoutTooShort { needs });
            }
        }
        if budget.worst().saturating_mul(2) > config.heartbeat_timeout {
            return Err(Refused::OverBudget {
                budget,
                heartbeat_timeout: config.heartbeat_timeout,
            });
        }
        if plc.is_some() {
            let steps = plc_steps_between(budget.worst());
            if steps > PLC_MAX_STEP {
                return Err(Refused::PlcJump { steps });
            }
        }
        Ok(Self {
            config,
            timing,
            budget,
            plc: plc.map(|unit| PlcSlave {
                unit,
                health: Health::up(),
                status: None,
            }),
            battery: battery.map(|(unit, profile)| BatterySlave {
                unit,
                profile,
                health: Health::up(),
                scales: List::new(),
                map: None,
                setup: 0,
                ready: false,
                words: [[0; 2]; 3],
                reading: None,
            }),
            cycle: None,
            next_cycle: now,
            pending: None,
            again: None,
            timeouts: 0,
            strays: 0,
            cycle_time: None,
            transaction: 0,
        })
    }

    /// The budget, and the longest reply in bytes. Every request of a slave
    /// is counted as its longest, so the wire time errs long. Over TCP an
    /// exchange is the turnaround allowance alone.
    fn reckon(
        config: &Config,
        timing: Option<&Timing>,
        plc: Option<u8>,
        battery: Option<&(u8, Profile)>,
    ) -> (Budget, u64) {
        let exchange = |(request, reply): (u64, u64)| {
            let line = timing.map_or(Duration::ZERO, |t| {
                nanos((request + reply) * t.char_ns + 2 * t.inter_frame_ns)
            });
            line + config.turnaround
        };
        let mut wire = Duration::ZERO;
        let mut slaves = 0_u32;
        let mut longest_reply = 0;
        if plc.is_some() {
            let heartbeat = write_frames(1);
            let block = read_frames(plc::STATE_BLOCK_LEN);
            wire += exchange(heartbeat) + exchange(block);
            longest_reply = longest_reply.max(heartbeat.1).max(block.1);
            slaves += 1;
        }
        if let Some((_, profile)) = battery {
            let (writes, reads) = profile.widest();
            let write = write_frames(writes);
            let read = read_frames(reads);
            wire += exchange(write).max(exchange(read)) * u32::from(BATTERY_JOBS);
            longest_reply = longest_reply.max(write.1).max(read.1);
            slaves += 1;
        }
        let tries = u32::from(config.retries) + 1;
        let lost = config.timeout.saturating_mul(tries * slaves);
        (Budget { wire, lost }, longest_reply)
    }

    pub fn budget(&self) -> Budget {
        self.budget
    }

    /// What to do now, with `command` the control loop's latest.
    pub fn poll(&mut self, now: Instant, command: &Command, out: &mut [u8; MAX_FRAME]) -> Action {
        if let Some(p) = self.pending {
            if now < p.deadline {
                return Action::Wait(p.deadline);
            }
            self.pending = None;
            self.missed(p, now);
        }
        loop {
            if self.cycle.is_none() {
                if now < self.next_cycle {
                    return Action::Wait(self.next_cycle);
                }
                self.next_cycle = now.saturating_add(self.config.period);
                self.cycle = Some(Cycle {
                    started: now,
                    who: Who::Plc,
                    step: 0,
                    misses: 0,
                    connecting: false,
                    polled: false,
                });
                self.enter(Who::Plc, now);
            }
            let who = self.cycle.as_ref().map(|c| c.who).unwrap_or(Who::Plc);
            match self.next_job(command, now) {
                Some((unit, job)) => {
                    let transaction = self.transaction;
                    let encoded = match self.timing {
                        Some(_) => rtu::encode(out, unit, &job.request()),
                        None => tcp::encode(out, tcp::Header { transaction, unit }, &job.request()),
                    };
                    let Ok(len) = encoded else {
                        self.fail(who, Fault::Protocol(governor_modbus::Error::NoRoom), now);
                        continue;
                    };
                    self.transaction = transaction.wrapping_add(1);
                    // On the bus the timeout counts from the request's last
                    // byte; over TCP, from when it's handed over.
                    let sending = self
                        .timing
                        .map_or(Duration::ZERO, |t| nanos(len as u64 * t.char_ns));
                    self.pending = Some(Pending {
                        who,
                        unit,
                        transaction,
                        job,
                        deadline: now.saturating_add(sending + self.config.timeout),
                    });
                    return Action::Send(len);
                }
                None => {
                    // A slave that failed while its request was chosen has
                    // already moved the cycle on.
                    if self.cycle.as_ref().is_some_and(|c| c.who == who) {
                        self.next_slave(now);
                    }
                }
            }
        }
    }

    /// The slave the request that `poll` last wrote is for, while it waits
    /// for its reply: over TCP, whose connection it goes on.
    pub fn sending_to(&self) -> Option<Who> {
        self.pending.map(|p| p.who)
    }

    /// A frame from slave `from`'s connection, over TCP: its MBAP header
    /// and PDU. It counts only as the reply to the request waiting, from
    /// that slave and with that request's transaction identifier; anything
    /// else, a reply that came too late included, is a stray.
    pub fn received_tcp(&mut self, from: Who, header: tcp::Header, pdu: &[u8], now: Instant) {
        match self.pending {
            Some(p) if p.who == from && p.transaction == header.transaction => {
                self.received(header.unit, pdu, now);
            }
            _ => self.strays = self.strays.wrapping_add(1),
        }
    }

    /// A frame the line's receiver yielded: `address` and its PDU.
    pub fn received(&mut self, address: u8, pdu: &[u8], now: Instant) {
        let Some(p) = self.pending else {
            self.strays = self.strays.wrapping_add(1);
            return;
        };
        if address != p.unit {
            self.strays = self.strays.wrapping_add(1);
            return;
        }
        self.pending = None;
        let request = p.job.request();
        let response = match Response::decode(pdu) {
            Ok(r) => r,
            Err(e) => return self.fail(p.who, Fault::Protocol(e), now),
        };
        if let Err(e) = response.answers(&request) {
            return self.fail(p.who, Fault::Protocol(e), now);
        }
        let mut buf = [0_u16; 4];
        let n = match response {
            Response::Exception(e) => {
                return self.fail(p.who, Fault::Exception(request.address(), e.code), now);
            }
            Response::ReadHoldingRegisters { values } => {
                // No read asks for more than the state block's four.
                let Some(slots) = buf.get_mut(..values.len()) else {
                    return self.fail(p.who, Fault::Protocol(governor_modbus::Error::NoRoom), now);
                };
                match values.copy_to(slots) {
                    Ok(w) => w.len(),
                    Err(e) => return self.fail(p.who, Fault::Protocol(e), now),
                }
            }
            Response::WriteSingleRegister { .. } | Response::WriteMultipleRegisters { .. } => 0,
        };
        self.answered(p, &buf[..n], now);
    }

    /// The latest reading of the battery, if it's fresh.
    pub fn battery(&self, now: Instant) -> Option<Measured> {
        let (m, at) = self.battery.as_ref()?.reading?;
        (now.saturating_duration_since(at) <= FRESH).then_some(m)
    }

    /// The state of charge, if a fresh reading has one.
    pub fn soc(&self, now: Instant) -> Option<Soc> {
        self.battery(now).map(|m| m.soc)
    }

    /// The PLC as telemetry reports it.
    pub fn plc(&self, now: Instant) -> link::Plc {
        let Some(plc) = &self.plc else {
            return link::Plc::Absent;
        };
        match plc.status {
            Some((s, at)) if now.saturating_duration_since(at) <= FRESH => link::Plc::Fresh(s),
            _ => link::Plc::Silent,
        }
    }

    /// Where a slave stands, or None if there's no such slave.
    pub fn state(&self, who: Who) -> Option<State> {
        match who {
            Who::Plc => self.plc.as_ref().map(|s| s.health.state),
            Who::Battery => self.battery.as_ref().map(|s| s.health.state),
        }
    }

    /// Requests that got no answer in time, since the start.
    pub fn timeouts(&self) -> u32 {
        self.timeouts
    }

    /// Frames from a slave that wasn't asked, or with nothing asked.
    pub fn strays(&self) -> u32 {
        self.strays
    }

    /// How long the last cycle that polled anything took.
    pub fn cycle_time(&self) -> Option<Duration> {
        self.cycle_time
    }

    /// Starts a slave's part of the cycle, or skips it if it's absent, or
    /// down and not yet due a try.
    fn enter(&mut self, who: Who, now: Instant) {
        let retries = self.config.retries;
        let health = match who {
            Who::Plc => self.plc.as_ref().map(|s| s.health),
            Who::Battery => self.battery.as_ref().map(|s| s.health),
        };
        let connecting = self.battery.as_ref().is_some_and(|b| !b.ready);
        let Some(cycle) = self.cycle.as_mut() else {
            return;
        };
        cycle.who = who;
        cycle.step = 0;
        cycle.misses = 0;
        cycle.connecting = connecting;
        let takes_part = match health.map(|h| (h.state, h.probe_at)) {
            None => false,
            Some((State::Up, _)) => true,
            // A slave coming back gets one try.
            Some((State::Down(_), probe_at)) if now >= probe_at => {
                cycle.misses = retries;
                true
            }
            Some((State::Down(_), _)) => false,
        };
        if takes_part {
            cycle.polled = true;
        } else {
            self.next_slave(now);
        }
    }

    fn next_slave(&mut self, now: Instant) {
        self.again = None;
        let Some(cycle) = self.cycle.as_ref() else {
            return;
        };
        match cycle.who {
            Who::Plc => self.enter(Who::Battery, now),
            Who::Battery => {
                if cycle.polled {
                    self.cycle_time = Some(now.saturating_duration_since(cycle.started));
                }
                self.cycle = None;
            }
        }
    }

    /// The current slave's next request this cycle, if it has one.
    fn next_job(&mut self, command: &Command, now: Instant) -> Option<(u8, Job)> {
        let cycle = self.cycle.as_ref()?;
        let (who, step, connecting) = (cycle.who, cycle.step, cycle.connecting);
        if let Some(job) = self.again {
            let unit = match who {
                Who::Plc => self.plc.as_ref()?.unit,
                Who::Battery => self.battery.as_ref()?.unit,
            };
            return Some((unit, job));
        }
        match who {
            Who::Plc => {
                let plc = self.plc.as_ref()?;
                let job = match step {
                    0 => Job::Write(Write::new(plc::HEARTBEAT, &[command.beat])),
                    1 => Job::Read(Read {
                        address: plc::STATE_BLOCK,
                        count: plc::STATE_BLOCK_LEN,
                    }),
                    _ => return None,
                };
                Some((plc.unit, job))
            }
            Who::Battery => {
                if step >= BATTERY_JOBS {
                    return None;
                }
                let battery = self.battery.as_mut()?;
                let unit = battery.unit;
                if connecting {
                    if battery.ready {
                        // Connected this cycle; the polling starts next.
                        return None;
                    }
                    if battery.map.is_none() {
                        let registers = battery.profile.scale_registers();
                        if let Some(&address) = registers.get(battery.scales.len()) {
                            return Some((unit, Job::Read(Read { address, count: 1 })));
                        }
                        match battery.profile.resolve(&battery.scales) {
                            Ok(map) => battery.map = Some(map),
                            Err(e) => {
                                self.fail(Who::Battery, Fault::Profile(e), now);
                                return None;
                            }
                        }
                    }
                    let setup = battery.map?.setup();
                    if let Some(&w) = setup.get(battery.setup) {
                        return Some((unit, Job::Write(w)));
                    }
                    battery.ready = true;
                    return None;
                }
                let map = battery.map?;
                let job = match step {
                    0..=2 => Job::Write(
                        map.period(command.beat, command.output_mw, command.output_mvar)
                            [usize::from(step)],
                    ),
                    3..=5 => Job::Read(map.reads()[usize::from(step - 3)]),
                    _ => return None,
                };
                Some((unit, job))
            }
        }
    }

    fn missed(&mut self, p: Pending, now: Instant) {
        self.timeouts = self.timeouts.wrapping_add(1);
        let retries = self.config.retries;
        let Some(cycle) = self.cycle.as_mut() else {
            return;
        };
        cycle.misses = cycle.misses.saturating_add(1);
        if cycle.misses > retries {
            self.fail(p.who, Fault::Silent, now);
        } else {
            self.again = Some(p.job);
        }
    }

    fn answered(&mut self, p: Pending, words: &[u16], now: Instant) {
        self.again = None;
        let Some(cycle) = self.cycle.as_mut() else {
            return;
        };
        let step = cycle.step;
        let connecting = cycle.connecting;
        cycle.step += 1;
        match p.who {
            Who::Plc => {
                let Some(plc) = self.plc.as_mut() else {
                    return;
                };
                plc.health = Health::up();
                if step == 1 {
                    match plc::decode(words, plc::STATE_BLOCK) {
                        Ok(s) => plc.status = Some((s, now)),
                        Err(o) => self.fail(Who::Plc, Fault::Odd(o), now),
                    }
                }
            }
            Who::Battery => {
                let Some(battery) = self.battery.as_mut() else {
                    return;
                };
                battery.health = Health::up();
                if connecting {
                    match p.job {
                        Job::Read(r) => battery.scales.push((r.address, words[0])),
                        Job::Write(_) => battery.setup += 1,
                    }
                    return;
                }
                if (3..=5).contains(&step) {
                    let slot = &mut battery.words[usize::from(step - 3)];
                    slot[..words.len()].copy_from_slice(words);
                }
                if step == 5
                    && let Some(map) = battery.map
                {
                    let reads = map.reads();
                    let [w, var, soc] =
                        core::array::from_fn(|i| &battery.words[i][..usize::from(reads[i].count)]);
                    match map.measured(w, var, soc) {
                        Ok(m) => battery.reading = Some((m, now)),
                        Err(u) => self.fail(Who::Battery, Fault::Unreadable(u), now),
                    }
                }
            }
        }
    }

    /// Takes a slave down for the rest of the cycle, to be tried again
    /// after `PROBE_AFTER`.
    fn fail(&mut self, who: Who, fault: Fault, now: Instant) {
        let health = Health {
            state: State::Down(fault),
            probe_at: now.saturating_add(PROBE_AFTER),
        };
        match who {
            Who::Plc => {
                if let Some(plc) = self.plc.as_mut() {
                    plc.health = health;
                }
            }
            Who::Battery => {
                if let Some(battery) = self.battery.as_mut() {
                    battery.health = health;
                    battery.disconnect();
                }
            }
        }
        if self.cycle.as_ref().is_some_and(|c| c.who == who) {
            self.next_slave(now);
        }
    }
}

#[cfg(all(test, feature = "json"))]
mod tests;
