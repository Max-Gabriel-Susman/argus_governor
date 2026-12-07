//! The node: governor_node's runtime with the kernel's I/O around it.
//!
//! - COM3 is the link to the gateway, with the node as the Modbus RTU
//!   slave; COM2, when the configuration has a field bus, is the field bus,
//!   with the node as its master. A field on the field network instead runs
//!   over the second Ethernet port, Modbus TCP (src/node/net.rs). Each is a 16550 driven by its interrupt:
//!   the handler reads what the FIFO holds into the line's RTU receiver,
//!   stamped with the clock in nanoseconds, feeds the transmitter, and wakes
//!   the line's task.
//! - The `link` task hands each whole, good frame to the runtime and sends
//!   the reply once the line has been silent long enough; the `field` task
//!   does what the field bus's master asks, a request at a time.
//! - The control step runs every [`governor_node::site::PERIOD`] from the local APIC
//!   timer's interrupt (see [`control_step`]), and feeds the hardware
//!   watchdog while the tasks run (src/watchdog.rs, [`watch`]).
//! - The `status` task prints a line on COM1 every second, and is the
//!   tasks' sign of life to the watchdog's feeder.
//!
//! Everything the tasks and the handlers share is in [`NODE`], which tasks
//! only touch with interrupts masked, so a handler never finds it half
//! changed. Each time a task holds it is short: a frame handed over, a
//! request built, a step.

use core::cell::UnsafeCell;
use core::fmt::Write;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use embassy_time::Timer;
use governor_core::lease::{BootNonce, LeaseStatus};
use governor_core::time::Instant;
use governor_modbus::rtu::MAX_ADU;
use governor_modbus::rtu::line::{Arrival, Event, Receiver, Timing};
use governor_node::config::{self, Config, Direction};
use governor_node::field::Action;
use governor_node::link::{Attestation, Battery, BootRecord, Plc};
use governor_node::runtime::Runtime;
use governor_node::watchdog::{self as feeding, Decision, Feeder};
use governor_platform::acpi::ResetRegister;
use governor_platform::comports;
use governor_platform::devices::Devices;
use governor_platform::idt::{self, Frame};
use governor_platform::reset;
use governor_platform::serial::SerialWriter;
use governor_platform::serial::uart16550::{
    self, BAUD_115200, COM1_BASE, Line as LineSettings, Port, PortIo, Sending, Uart16550,
};

use crate::interrupts;
use crate::time;
use crate::watchdog::{self, Watchdog};

pub mod net;

/// The node's state, shared by the tasks and the interrupt handlers.
static NODE: Masked<Option<Node>> = Masked::new(None);

struct Node {
    runtime: Runtime,
    link: Line,
    field: Option<Line>,
    /// The field network, with the field there.
    net: Option<net::Net>,
    watchdog: Option<Watched>,
    /// The FADT's reset register, for a restart the gateway asks for.
    reset: Option<ResetRegister>,
}

/// The armed watchdog and when to feed it.
struct Watched {
    chip: Watchdog,
    feeder: Feeder,
    /// Feeds that failed: a WDAT register that couldn't be reached.
    failed: u32,
}

/// One serial line: the UART, its RTU receiver, and what the handler has
/// for the line's task.
struct Line {
    port: Port<PortIo>,
    receiver: Receiver,
    /// Something happened since the task last looked.
    news: bool,
    waker: Option<Waker>,
}

#[derive(Clone, Copy)]
enum Which {
    Link,
    Field,
}

impl Node {
    fn line(&mut self, which: Which) -> &mut Line {
        match which {
            Which::Link => &mut self.link,
            // The field task runs only with a field bus.
            Which::Field => self.field.as_mut().expect("a field bus"),
        }
    }
}

/// A value the tasks and the interrupt handlers share. A task reaches it
/// only through [`Masked::with`], with interrupts masked; a handler runs
/// with them masked already, and handlers don't nest. So on one CPU no two
/// borrows overlap, unless `with` is called inside `with`, which it checks.
struct Masked<T> {
    value: UnsafeCell<T>,
    busy: AtomicBool,
}

// SAFETY: one CPU, and every borrow is made with interrupts masked and
// checked against overlapping another (see `with`).
unsafe impl<T> Sync for Masked<T> {}

impl<T> Masked<T> {
    const fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
            busy: AtomicBool::new(false),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let unmasked = interrupts::mask();
        if self.busy.swap(true, Ordering::Acquire) {
            panic!("the node's state was borrowed twice at once");
        }
        // SAFETY: interrupts are masked, so nothing else on this CPU runs
        // until this returns, and `busy` says nothing outside holds it.
        let result = f(unsafe { &mut *self.value.get() });
        self.busy.store(false, Ordering::Release);
        interrupts::restore(unmasked);
        result
    }
}

/// The node's clock as the runtime takes it.
fn instant(ns: u64) -> Instant {
    Instant::ZERO.saturating_add(Duration::from_nanos(ns))
}

fn nanos(at: Instant) -> u64 {
    u64::try_from(at.since_start().as_nanos()).unwrap_or(u64::MAX)
}

/// Waits until `ns` on the clock, rounded up to embassy-time's microsecond.
async fn until(ns: u64) {
    Timer::at(embassy_time::Instant::from_micros(ns.div_ceil(1000))).await;
}

/// Why the node can't start.
pub enum Problem {
    Config(config::Invalid),
    Runtime(governor_node::runtime::Unusable),
    /// The configuration needs a COM port the box doesn't have.
    NoPort(&'static str),
    Line(&'static str, uart16550::LineError),
    /// No I/O APIC routes the port's IRQ.
    NoRoute(&'static str, u8),
    /// No RDRAND, or it gave nothing, so no boot nonce.
    NoRandom,
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Config(problem) => problem.fmt(f),
            Self::Runtime(problem) => problem.fmt(f),
            Self::NoPort(name) => write!(f, "the configuration needs {name}, and there's none"),
            Self::Line(name, problem) => write!(f, "{name}: {problem}"),
            Self::NoRoute(name, irq) => write!(f, "{name}'s IRQ {irq} reaches no I/O APIC input"),
            Self::NoRandom => f.write_str("RDRAND gave no random number for the boot nonce"),
        }
    }
}

/// What [`start`] set up, for the boot log.
pub struct Started {
    pub config: Config,
    pub boot_nonce: BootNonce,
    pub link: comports::Port,
    pub field: Option<comports::Port>,
}

impl core::fmt::Display for Started {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let link = &self.config.link;
        write!(
            f,
            "The node runs: boot nonce {:#018x}; the gateway's link on COM3 at {:#x} (IRQ {}), {} baud 8{}{}{}",
            self.boot_nonce.0,
            self.link.base,
            self.link.irq,
            link.format.baud,
            parity_letter(link.format.parity),
            link.format.stop_bits,
            direction_words(link.direction),
        )?;
        match (&self.config.field, &self.field) {
            (Some(field), Some(port)) if let Some(serial) = field.serial() => write!(
                f,
                "; the field bus on COM2 at {:#x} (IRQ {}), {} baud 8{}{}{}, {}",
                port.base,
                port.irq,
                serial.format.baud,
                parity_letter(serial.format.parity),
                serial.format.stop_bits,
                direction_words(serial.direction),
                PlcWords(field.plc),
            )?,
            (Some(field), None) if let Some(network) = field.network() => {
                let [a, b, c, d] = network.address;
                write!(
                    f,
                    "; the field on the field network, Modbus TCP, the node at {a}.{b}.{c}.{d}/{}",
                    network.prefix
                )?;
                if let Some(at) = network.plc {
                    let [a, b, c, d] = at.address;
                    write!(
                        f,
                        ", {} at {a}.{b}.{c}.{d}:{}",
                        PlcWords(field.plc),
                        at.port
                    )?;
                } else {
                    f.write_str(", no PLC")?;
                }
            }
            _ => f.write_str("; no field bus")?,
        }
        match self.config.battery {
            config::Battery::Simulated => f.write_str("; the battery simulated"),
            config::Battery::Field { unit, .. } => {
                write!(f, "; the battery at unit {unit} on the field bus")?;
                if let Some(at) = self
                    .config
                    .field
                    .as_ref()
                    .and_then(config::Field::network)
                    .and_then(|n| n.battery)
                {
                    let [a, b, c, d] = at.address;
                    write!(f, ", at {a}.{b}.{c}.{d}:{}", at.port)?;
                }
                Ok(())
            }
        }
    }
}

struct PlcWords(Option<u8>);

impl core::fmt::Display for PlcWords {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(unit) => write!(f, "the PLC at unit {unit}"),
            None => f.write_str("no PLC"),
        }
    }
}

fn parity_letter(parity: governor_modbus::rtu::line::Parity) -> char {
    match parity {
        governor_modbus::rtu::line::Parity::None => 'N',
        governor_modbus::rtu::line::Parity::Even => 'E',
        governor_modbus::rtu::line::Parity::Odd => 'O',
    }
}

fn direction_words(direction: Direction) -> &'static str {
    match direction {
        Direction::Auto => "",
        Direction::Rts => ", direction by RTS",
    }
}

/// Whether the running node has a field bus, for which tasks to start.
pub fn has_field_bus() -> bool {
    with_node(|n| n.field.is_some())
}

fn settings(serial: &config::Serial) -> (LineSettings, uart16550::Direction) {
    let format = &serial.format;
    let parity = match format.parity {
        governor_modbus::rtu::line::Parity::None => uart16550::Parity::None,
        governor_modbus::rtu::line::Parity::Even => uart16550::Parity::Even,
        governor_modbus::rtu::line::Parity::Odd => uart16550::Parity::Odd,
    };
    let direction = match serial.direction {
        Direction::Auto => uart16550::Direction::Auto,
        Direction::Rts => uart16550::Direction::Rts,
    };
    (
        LineSettings {
            baud: format.baud,
            parity,
            stop_bits: format.stop_bits,
        },
        direction,
    )
}

fn open(
    name: &'static str,
    port: Option<comports::Port>,
    serial: &config::Serial,
) -> Result<(comports::Port, Line), Problem> {
    let port = port.filter(|p| p.answers).ok_or(Problem::NoPort(name))?;
    let (line, direction) = settings(serial);
    // SAFETY: the address is a COM port's, which answered at it, and only
    // the node drives it from here on.
    let uart = Port::new(unsafe { PortIo::new(port.base) }, line, direction)
        .map_err(|e| Problem::Line(name, e))?;
    Ok((
        port,
        Line {
            port: uart,
            receiver: Receiver::new(Timing::new(serial.format)),
            news: false,
            waker: None,
        },
    ))
}

/// Starts the node, as `bytes` configure it: the runtime, COM3 and COM2
/// programmed, their interrupt handlers in place and their IRQs unmasked.
/// The tasks start once the executor runs ([`spawn`]).
pub fn start(
    bytes: &[u8],
    random: Option<u64>,
    boot: BootRecord,
    attestation: Attestation,
    devices: &Devices,
    ports: &[Option<comports::Port>; 4],
) -> Result<Started, Problem> {
    let config = Config::decode(bytes).map_err(Problem::Config)?;
    let boot_nonce = BootNonce::from_random(random.ok_or(Problem::NoRandom)?);
    let now = time::now_ns();
    let mut runtime =
        Runtime::new(&config, boot_nonce, boot, instant(now)).map_err(Problem::Runtime)?;
    runtime.attest(attestation);
    let (link_port, link) = open("COM3", ports[2], &config.link)?;
    let field = match config.field.as_ref().and_then(config::Field::serial) {
        Some(serial) => Some(open("COM2", ports[1], serial)?),
        None => None,
    };
    let on_network = config.field.as_ref().is_some_and(|f| f.network().is_some());
    let field_port = field.as_ref().map(|(p, _)| *p);
    NODE.with(|node| {
        *node = Some(Node {
            runtime,
            link,
            field: field.map(|(_, line)| line),
            net: on_network.then(net::Net::new),
            watchdog: None,
            reset: devices.reset,
        })
    });
    // COM3 and COM2 may share an IRQ with each other or with COM1 (QEMU
    // puts COM3 on COM1's IRQ 4, the box puts COM3 and COM4 on 7): one
    // handler services both lines, whichever raised it.
    for (name, port) in core::iter::once(("COM3", link_port)).chain(field_port.map(|p| ("COM2", p)))
    {
        idt::set_handler(interrupts::ISA_BASE + port.irq, com_interrupt);
        if interrupts::unmask(devices, port.irq).is_none() {
            return Err(Problem::NoRoute(name, port.irq));
        }
    }
    // An ISA IRQ is edge-triggered, and an edge that came while it was
    // masked is lost: a byte that arrived between programming a UART and
    // unmasking its IRQ holds the line high with no edge to come. Servicing
    // both lines once clears whatever they hold, so the next one raises a
    // fresh edge.
    let now = time::now_ns();
    NODE.with(|node| {
        if let Some(node) = node {
            service(&mut node.link, now);
            if let Some(field) = &mut node.field {
                service(field, now);
            }
        }
    });
    Ok(Started {
        config,
        boot_nonce,
        link: link_port,
        field: field_port,
    })
}

/// COM2's and COM3's interrupt: each line's FIFO read into its receiver,
/// its transmitter fed, and its task woken if anything happened.
fn com_interrupt(_frame: &Frame) {
    let now = time::now_ns();
    NODE.with(|node| {
        if let Some(node) = node {
            service(&mut node.link, now);
            if let Some(field) = &mut node.field {
                service(field, now);
            }
        }
    });
    interrupts::end_of_interrupt();
}

fn service(line: &mut Line, now: u64) {
    let Line {
        port,
        receiver,
        news,
        waker,
    } = line;
    let mut got = false;
    let done = port.interrupt(|batch| {
        let how = if batch.timed_out {
            Arrival::Timeout
        } else {
            Arrival::Trigger
        };
        receiver.batch(batch.bytes(), now, how, batch.errors);
        got = true;
    });
    if got || done {
        *news = true;
        if let Some(waker) = waker.take() {
            waker.wake();
        }
    }
}

/// Until the line's handler has news, or until `deadline` in ns.
struct News {
    which: Which,
    timer: Option<Timer>,
}

impl Future for News {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let which = self.which;
        let news = NODE.with(|node| {
            let line = node.as_mut().expect("the node runs").line(which);
            if line.news {
                line.news = false;
                true
            } else {
                line.waker = Some(cx.waker().clone());
                false
            }
        });
        if news {
            return Poll::Ready(());
        }
        match &mut self.timer {
            Some(timer) => Pin::new(timer).poll(cx),
            None => Poll::Pending,
        }
    }
}

fn news(which: Which, deadline: Option<u64>) -> News {
    News {
        which,
        timer: deadline.map(|ns| Timer::at(embassy_time::Instant::from_micros(ns.div_ceil(1000)))),
    }
}

/// Runs `f` on the node with interrupts masked.
fn with_node<R>(f: impl FnOnce(&mut Node) -> R) -> R {
    NODE.with(|node| f(node.as_mut().expect("the node runs")))
}

/// Sends `frame` on a line: after RTU's silence, a FIFO at a time, and
/// back to listening once its last stop bit has left.
async fn transmit(which: Which, frame: &[u8]) {
    loop {
        let quiet = with_node(|n| n.line(which).receiver.quiet_at());
        match quiet {
            Some(at) if time::now_ns() < at => until(at).await,
            _ => break,
        }
    }
    let char_ns = with_node(|n| {
        let line = n.line(which);
        // Busy can't happen: a line sends one frame at a time, from its
        // own task, which waits for each to finish.
        let _ = line.port.send(frame);
        line.receiver.timing().char_ns
    });
    // A frame that fits the FIFO went in whole as it was sent; a longer
    // one goes in a FIFO at a time from the handler.
    while with_node(|n| n.line(which).port.sending() == Sending::Filling) {
        news(which, None).await;
    }
    while !with_node(|n| n.line(which).port.finish()) {
        until(time::now_ns() + char_ns).await;
    }
    let now = time::now_ns();
    with_node(|n| n.line(which).receiver.sent(now));
}

/// COM3: frames from the gateway in, replies out.
#[embassy_executor::task]
pub async fn link() {
    let mut reply = [0u8; MAX_ADU];
    loop {
        let deadline = with_node(|n| n.link.receiver.deadline());
        news(Which::Link, deadline).await;
        let now = time::now_ns();
        let send = with_node(|n| {
            let mut send = None;
            while let Some(event) = n.link.receiver.poll(now) {
                if let Event::Frame {
                    address,
                    pdu,
                    last_ns,
                } = event
                {
                    // A frame after another before its reply went: the
                    // gateway has given up on the first, so only the last
                    // gets one.
                    send = n
                        .runtime
                        .link_frame(address, pdu, instant(last_ns), &mut reply);
                }
            }
            let field = n
                .field
                .as_ref()
                .map_or(0, |f| f.receiver.counts().dropped());
            n.runtime.dropped(n.link.receiver.counts().dropped(), field);
            send
        });
        if let Some(len) = send {
            transmit(Which::Link, &reply[..len]).await;
        }
        // A restart the gateway asked for, now its answer has left: the
        // machine resets, as at a power cut, and the loader chooses the
        // kernel again. The battery's own heartbeat timeout covers the
        // output meanwhile, as for any stop of the node.
        if with_node(|n| n.runtime.restart_requested()) {
            restart();
        }
    }
}

/// Resets the machine, with a line on COM1 saying how.
fn restart() -> ! {
    let register = with_node(|n| n.reset);
    // Nothing more may run: interrupts off, so neither the control step, a
    // watchdog feed nor another task comes between this and the reset.
    // SAFETY: masking interrupts only stops handlers.
    unsafe { core::arch::asm!("cli", options(nomem, nostack)) };
    // SAFETY: COM1's owner, the status task, can't run again: this task
    // never yields and interrupts stay masked. The panic handler takes the
    // port over the same way.
    let mut com1 = Uart16550::new(unsafe { PortIo::new(COM1_BASE) }, BAUD_115200);
    let _ = match register {
        Some(r) => writeln!(
            SerialWriter(&mut com1),
            "The gateway asked for a restart: resetting through the FADT's reset register, {:#x} to port {:#x}",
            r.value,
            r.port
        ),
        None => writeln!(
            SerialWriter(&mut com1),
            "The gateway asked for a restart: resetting through port 0xcf9, as the FADT has no reset register"
        ),
    };
    // SAFETY: the chipset's and the keyboard controller's ports belong to
    // no driver here, and nothing needs to run afterwards.
    unsafe {
        reset::reset(register, || {
            let start = time::now_ns();
            while time::now_ns().saturating_sub(start) < 50_000_000 {
                core::hint::spin_loop();
            }
        })
    }
}

/// COM2: the field bus's master, a request at a time.
#[embassy_executor::task]
pub async fn field() {
    let mut out = [0u8; governor_node::field::MAX_FRAME];
    loop {
        let now = time::now_ns();
        let (action, receiving) = with_node(|n| {
            let Node { runtime, field, .. } = n;
            let line = field.as_mut().expect("a field bus");
            while let Some(event) = line.receiver.poll(now) {
                if let Event::Frame {
                    address,
                    pdu,
                    last_ns,
                } = event
                {
                    runtime.field_frame(address, pdu, instant(last_ns));
                }
            }
            (
                runtime.field_poll(instant(now), &mut out),
                line.receiver.deadline(),
            )
        });
        match action {
            Some(Action::Send(len)) => transmit(Which::Field, &out[..len]).await,
            Some(Action::Wait(at)) => {
                let at = nanos(at);
                news(Which::Field, Some(receiving.map_or(at, |r| r.min(at)))).await;
            }
            None => return,
        }
    }
}

/// The control step, which the local APIC timer's interrupt runs every
/// [`governor_node::site::PERIOD`] (`time::control_every`): no task, however long it holds
/// the CPU, can delay it, only another interrupt handler, and the
/// telemetry's widest step gap says by how much.
///
/// It's also the only place the watchdog is fed, so a step that stops
/// running stops the feeding; and it feeds only while the tasks have run
/// within the grace (governor_node::watchdog).
pub fn control_step(now_ns: u64) {
    NODE.with(|node| {
        if let Some(node) = node {
            let now = instant(now_ns);
            node.runtime.step(now);
            if let Some(w) = &mut node.watchdog
                && w.feeder.step(now) == Decision::Feed
                && w.chip.feed().is_err()
            {
                w.failed = w.failed.saturating_add(1);
            }
        }
    });
}

/// Arms the hardware watchdog, once the node and its control step run, and
/// writes the boot log's line about it, or why there's none.
pub fn watch(devices: &Devices, out: &mut impl Write) {
    let rules = feeding::RULES;
    match watchdog::arm(devices, &rules) {
        Ok((chip, armed)) => {
            let _ = writeln!(
                out,
                "{}",
                watchdog::Report {
                    watchdog: &chip,
                    armed: &armed,
                    rules: &rules,
                }
            );
            let feeder = Feeder::armed(rules, instant(time::now_ns()));
            with_node(|n| {
                n.watchdog = Some(Watched {
                    chip,
                    feeder,
                    failed: 0,
                })
            });
        }
        Err(unwatched) => {
            let _ = writeln!(out, "{unwatched}");
        }
    }
}

/// A line on COM1 every second: where the lease stands, the output, the
/// field bus, and the node's timings and counts, as `key=value` words.
#[embassy_executor::task]
pub async fn status(mut com1: Uart16550<PortIo>) {
    let mut next = time::now_ns();
    loop {
        next = next.saturating_add(1_000_000_000);
        until(next).await;
        let now = time::now_ns();
        let (t, beat, fed_ms, failed, links) = with_node(|n| {
            let (fed_ms, failed) = match &mut n.watchdog {
                Some(w) => {
                    w.feeder.tasks_ran(instant(now));
                    (
                        i64::try_from(w.feeder.fed_ago(instant(now)).as_millis())
                            .unwrap_or(i64::MAX),
                        w.failed,
                    )
                }
                None => (-1, 0),
            };
            (
                n.runtime.telemetry(instant(now)),
                n.runtime.beat(),
                fed_ms,
                failed,
                n.net.as_ref().map(net::Net::counts),
            )
        });
        let (lease, setpoint, ms) = match t.lease {
            LeaseStatus::NeverHeld => ("none", 0, 0),
            LeaseStatus::Valid {
                setpoint,
                remaining,
                ..
            } => ("valid", setpoint.0, remaining.as_millis()),
            LeaseStatus::Lapsed { since } => ("lapsed", 0, since.as_millis()),
        };
        let battery = match t.battery {
            Battery::Simulated => "simulated",
            Battery::Fresh { .. } => "fresh",
            Battery::Silent => "silent",
        };
        let plc = match t.plc {
            Plc::Absent => "absent",
            Plc::Fresh(_) => "fresh",
            Plc::Silent => "silent",
        };
        let _ = writeln!(
            SerialWriter(&mut com1),
            "node status t_ms={} lease={lease} setpoint_w={setpoint} lease_ms={ms} output_w={} output_var={} soc_permille={} battery={battery} plc={plc} beat={beat} widest_step_ms={} cycle_ms={} field_timeouts={} link_dropped={} field_dropped={} watchdog_fed_ms={fed_ms} watchdog_failed={failed} nmis={}",
            now / 1_000_000,
            t.output_w,
            t.output_var,
            t.soc.map_or(-1, |s| i32::from(s.permille())),
            t.widest_step_ms,
            t.cycle_ms,
            t.field_timeouts,
            t.link_dropped,
            t.field_dropped,
            watchdog::nmis(),
        );
        // On the field network: its connections up, made in all, and the
        // requests dropped while their slave's was down.
        if let Some((up, made, dropped)) = links {
            let _ = writeln!(
                SerialWriter(&mut com1),
                "node field_net links_up={up} connects={made} dropped={dropped} strays={}",
                with_node(|n| n.runtime.field().map_or(0, |f| f.strays())),
            );
        }
    }
}

/// The watchdog drill's hang: after `stall.after_s` seconds it says so on
/// COM1 and then never yields, with interrupts on (the other tasks stop, the
/// control step goes on) or masked (everything stops). Either way the
/// watchdog has to reset the machine, which `scripts/watchdog-check.sh`
/// checks in QEMU and the box's checks with an image built with
/// GOVERNOR_STALL.
#[embassy_executor::task]
pub async fn stall(stall: governor_platform::drill::Stall) {
    use governor_platform::drill::Hang;

    Timer::after_secs(u64::from(stall.after_s)).await;
    // A port of its own, as the panic handler makes: the status task has
    // COM1, and writes only while it runs, which this task now keeps it from
    // doing.
    // SAFETY: COM1 is a 16550 at its usual port.
    let regs = unsafe { PortIo::new(uart16550::COM1_BASE) };
    let mut com1 = Uart16550::new(regs, uart16550::BAUD_115200);
    let how = match stall.how {
        Hang::Tasks => "a task that never yields",
        Hang::Masked => "a loop with interrupts masked",
    };
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Stall drill: hanging the node now, with {how}"
    );
    if stall.how == Hang::Masked {
        let _ = interrupts::mask();
    }
    loop {
        core::hint::spin_loop();
    }
}
