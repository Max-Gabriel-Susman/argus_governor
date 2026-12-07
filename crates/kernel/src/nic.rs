//! The Ethernet ports: the igb devices the PCI scan finds (the box's I210s,
//! QEMU's 82576), brought up by governor_nic with their interrupts as MSI,
//! and the port check each runs (governor_nic::reflector): echoes, and PTP
//! timestamps in both directions, read off the wire by
//! scripts/nic-check.sh under QEMU and by the same checker on the bench.
//!
//! The check runs when the run asks for it: fw_cfg's `opt/governor/nic`
//! under QEMU, GOVERNOR_NIC in a bench build (build.rs). Each port's task
//! counts what it did; the report task, which has COM1, prints link changes
//! and, as each port is told to stop, what it did, and the run ends once
//! every port has stopped.

use core::fmt::Write;
use core::future::poll_fn;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use core::task::Poll;

use embassy_time::{Instant, Timer};
use governor_nic::reflector::{self, LaunchPlan, Refusal, Seen};
use governor_nic::{Clock, Memory, Model, Nic, Registers, Unsupported, Variant, WakerSlot};
use governor_platform::idt::{self, Frame};
use governor_platform::pci::{self, Bdf, Config, Kind};
use governor_platform::serial::SerialWriter;
use governor_platform::serial::uart16550::{PortIo, Uart16550};

use crate::interrupts;

/// The ports the kernel drives: the box has two.
pub const MAX_PORTS: usize = 2;
/// Their MSI vectors, above the ISA IRQs and the timer's.
pub const VECTORS: [u8; MAX_PORTS] = [0x50, 0x51];

/// A port, brought up.
pub type Port = Nic<Mmio, Model>;

/// Registers in BAR 0, which the loader maps uncached.
pub struct Mmio {
    base: u64,
}

impl Registers for Mmio {
    fn read(&mut self, offset: u32) -> u32 {
        // SAFETY: `base` is a memory BAR of 128 KiB, mapped uncached, and
        // every offset the driver uses is inside it and 4-byte aligned.
        unsafe { core::ptr::read_volatile((self.base + u64::from(offset)) as *const u32) }
    }

    fn write(&mut self, offset: u32, value: u32) {
        // SAFETY: as in read.
        unsafe { core::ptr::write_volatile((self.base + u64::from(offset)) as *mut u32, value) }
    }
}

/// The kernel's clock, for bring-up's waits, before the executor runs:
/// pauses spin.
struct Spin;

impl Clock for Spin {
    fn now_us(&mut self) -> u64 {
        Instant::now().as_micros()
    }

    fn pause_us(&mut self, us: u64) {
        let end = Instant::now().as_micros() + us;
        while Instant::now().as_micros() < end {
            core::hint::spin_loop();
        }
    }
}

/// The ports' wakers, which their interrupt handlers wake.
static WAKERS: [WakerSlot; MAX_PORTS] = [const { WakerSlot::new() }; MAX_PORTS];

/// Their rings and buffers. RAM is identity mapped, so a pointer is the bus
/// address the device needs. All zeros, so it's in .bss.
static mut MEMORY: [Memory; MAX_PORTS] = [const { Memory::new() }; MAX_PORTS];
static MEMORY_TAKEN: [AtomicBool; MAX_PORTS] = [const { AtomicBool::new(false) }; MAX_PORTS];

fn memory(index: usize) -> &'static mut Memory {
    if MEMORY_TAKEN[index].swap(true, Ordering::AcqRel) {
        panic!("port {index}'s memory was handed out twice");
    }
    let all: *mut [Memory; MAX_PORTS] = &raw mut MEMORY;
    // SAFETY: each element is handed out once, just above, and nothing
    // else names MEMORY.
    unsafe { &mut (*all)[index] }
}

fn bus_address(pointer: usize) -> u64 {
    pointer as u64
}

fn port0_interrupt(_frame: &Frame) {
    WAKERS[0].wake();
    interrupts::end_of_interrupt();
}

fn port1_interrupt(_frame: &Frame) {
    WAKERS[1].wake();
    interrupts::end_of_interrupt();
}

const HANDLERS: [fn(&Frame); MAX_PORTS] = [port0_interrupt, port1_interrupt];

/// An igb function the scan found: where, and the model, or why it isn't
/// driven.
#[derive(Clone, Copy)]
pub struct Found {
    pub at: Bdf,
    pub model: Result<Model, Unsupported>,
}

/// The igb functions on the buses, in scan order, at most [`MAX_PORTS`];
/// how many there were in all.
pub fn find(config: &impl Config, out: &mut [Option<Found>; MAX_PORTS]) -> usize {
    let mut count = 0;
    pci::scan(config, |function| {
        if let Some(model) = Model::from_ids(function.vendor, function.device) {
            if let Some(slot) = out.get_mut(count) {
                *slot = Some(Found {
                    at: function.at,
                    model,
                });
            }
            count += 1;
        }
    });
    count
}

/// Why a port didn't come up.
pub enum Problem {
    NoFunction,
    NoBar,
    Msi(pci::MsiProblem),
    Device(governor_nic::Problem),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Problem::NoFunction => write!(f, "it stopped answering"),
            Problem::NoBar => write!(f, "it has no memory BAR 0"),
            Problem::Msi(p) => write!(f, "MSI: {p}"),
            Problem::Device(p) => write!(f, "{p}"),
        }
    }
}

/// Brings port `index` up: memory and bus mastering, its MSI to the boot
/// CPU's local APIC at its vector, then the device itself.
pub fn start(
    config: &impl Config,
    at: Bdf,
    model: Model,
    index: usize,
    apic_id: u8,
) -> Result<Port, Problem> {
    let function = pci::identify(config, at).ok_or(Problem::NoFunction)?;
    let bar = pci::bars(config, &function)[0]
        .filter(|bar| bar.kind != Kind::Io && bar.address != 0)
        .ok_or(Problem::NoBar)?;
    if !pci::enable_driver(config, at) {
        return Err(Problem::NoFunction);
    }
    idt::set_handler(VECTORS[index], HANDLERS[index]);
    let (address, data) = pci::msi_message(apic_id, VECTORS[index]);
    pci::enable_msi(config, at, address, data).map_err(Problem::Msi)?;
    Nic::new(
        Mmio { base: bar.address },
        model,
        memory(index),
        bus_address,
        &WAKERS[index],
        &mut Spin,
    )
    .map_err(Problem::Device)
}

/// What a port's task has done, for the report task.
struct Stats {
    /// The link's speed in Mb/s, 0 while it's down.
    link: AtomicU16,
    echoed: AtomicU32,
    synced: AtomicU32,
    launched: AtomicU32,
    dropped: AtomicU32,
    stopped: AtomicBool,
}

static STATS: [Stats; MAX_PORTS] = [const {
    Stats {
        link: AtomicU16::new(0),
        echoed: AtomicU32::new(0),
        synced: AtomicU32::new(0),
        launched: AtomicU32::new(0),
        dropped: AtomicU32::new(0),
        stopped: AtomicBool::new(false),
    }
}; MAX_PORTS];

static DONE: AtomicBool = AtomicBool::new(false);

/// Whether every port has stopped and the report said so.
pub fn done() -> bool {
    DONE.load(Ordering::Acquire)
}

/// Waits for room for a frame. The task is the port's only user, so the
/// room is still there when it sends.
async fn room(port: &mut Port) {
    poll_fn(|cx| {
        if port.check(cx).room {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Waits for room for a launched frame and its context descriptor.
async fn launch_room(port: &mut Port) {
    poll_fn(|cx| {
        if port.check(cx).launch_room {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// How long a Sync's transmit timestamp may take to appear.
const TX_TIMESTAMP_WITHIN_US: u64 = 10_000;

/// Port `index`'s check, until it's told to stop.
#[embassy_executor::task(pool_size = 2)]
pub async fn reflect(mut port: Port, index: usize) {
    let stats = &STATS[index];
    let mac = port.mac();
    let mut copy = [0u8; governor_nic::MTU];
    let mut sequence = 0u16;
    loop {
        let link = stats.link.load(Ordering::Relaxed) != 0;
        poll_fn(|cx| {
            let waiting = port.check(cx);
            if waiting.frame || waiting.link != link {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        stats
            .link
            .store(port.speed().unwrap_or(0), Ordering::Relaxed);
        while let Some((seen, length)) = port.receive_with(|frame| {
            let seen = reflector::classify(frame, mac);
            if seen == Seen::Echo {
                copy[..frame.len()].copy_from_slice(frame);
            }
            (seen, frame.len())
        }) {
            match seen {
                Seen::Echo => {
                    room(&mut port).await;
                    let _ = port.transmit_with(length, false, |out| {
                        reflector::write_echo(out, &copy[..length], mac)
                    });
                    stats.echoed.fetch_add(1, Ordering::Relaxed);
                }
                Seen::Sync {
                    sequence: theirs,
                    from,
                } => {
                    let arrived = port.rx_timestamp();
                    if let Some(arrived) = arrived {
                        room(&mut port).await;
                        let _ = port.transmit_with(reflector::REPORT_LENGTH, false, |out| {
                            reflector::write_report(out, from, mac, theirs, arrived)
                        });
                    }
                    room(&mut port).await;
                    let _ = port.transmit_with(reflector::SYNC_FRAME, true, |out| {
                        reflector::write_sync(out, mac, sequence)
                    });
                    let start = Instant::now();
                    let left = loop {
                        if let Some(left) = port.tx_timestamp() {
                            break Some(left);
                        }
                        if start.elapsed().as_micros() > TX_TIMESTAMP_WITHIN_US {
                            break None;
                        }
                        Timer::after_micros(50).await;
                    };
                    if let Some(left) = left {
                        room(&mut port).await;
                        let _ = port.transmit_with(reflector::SYNC_FRAME, false, |out| {
                            reflector::write_follow_up(out, mac, sequence, left)
                        });
                        if arrived.is_some() {
                            stats.synced.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    sequence = sequence.wrapping_add(1);
                }
                Seen::Launch {
                    count,
                    interval_us,
                    from,
                } => {
                    let plan = if port.variant().launch_time() {
                        LaunchPlan::new(port.now_ns(), count, interval_us)
                    } else {
                        Err(Refusal::NoLaunchTime)
                    };
                    let refused = match plan {
                        Err(why) => Some(why),
                        Ok(plan) => {
                            let mut late = None;
                            for k in 0..plan.count {
                                launch_room(&mut port).await;
                                let at = plan.at(k);
                                match port.transmit_at(reflector::LAUNCHED_LENGTH, at, |out| {
                                    reflector::write_launched(out, from, mac, k, at)
                                }) {
                                    Ok(()) => {
                                        stats.launched.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(_) => {
                                        late = Some(Refusal::Late);
                                        break;
                                    }
                                }
                            }
                            late
                        }
                    };
                    if let Some(why) = refused {
                        room(&mut port).await;
                        let _ = port.transmit_with(reflector::REFUSED_LENGTH, false, |out| {
                            reflector::write_refusal(out, from, mac, why)
                        });
                    }
                }
                Seen::Stop => {
                    stats.dropped.store(port.dropped(), Ordering::Relaxed);
                    stats.stopped.store(true, Ordering::Release);
                    return;
                }
                Seen::Other => {}
            }
        }
    }
}

/// The ports' lines on COM1: each link change, and what each port did once
/// it stopped. Ends the run once all `count` have.
#[embassy_executor::task]
pub async fn report(mut com1: Uart16550<PortIo>, count: usize) {
    let mut link = [u16::MAX; MAX_PORTS];
    let mut said = [false; MAX_PORTS];
    loop {
        for (index, stats) in STATS.iter().enumerate().take(count) {
            let now = stats.link.load(Ordering::Relaxed);
            if now != link[index] && !said[index] {
                link[index] = now;
                let _ = match now {
                    0 => writeln!(SerialWriter(&mut com1), "Port {index}: link down"),
                    speed => writeln!(
                        SerialWriter(&mut com1),
                        "Port {index}: link up at {speed} Mb/s"
                    ),
                };
            }
            if !said[index] && stats.stopped.load(Ordering::Acquire) {
                said[index] = true;
                let _ = writeln!(
                    SerialWriter(&mut com1),
                    "Port {index} stopped: echoed {} frames, answered {} PTP Syncs with both timestamps, dropped {}, launched {}",
                    stats.echoed.load(Ordering::Relaxed),
                    stats.synced.load(Ordering::Relaxed),
                    stats.dropped.load(Ordering::Relaxed),
                    stats.launched.load(Ordering::Relaxed),
                );
            }
        }
        if said.iter().take(count).all(|s| *s) {
            DONE.store(true, Ordering::Release);
            return;
        }
        Timer::after_millis(10).await;
    }
}

/// A port's line at bring-up.
pub struct Started<'a> {
    pub index: usize,
    pub at: Bdf,
    pub port: &'a Port,
}

impl core::fmt::Display for Started<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mac = self.port.mac();
        write!(
            f,
            "Port {}: {} at {}, address {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, {} queues, MSI at vector {:#x}{}",
            self.index,
            self.port.variant().name(),
            self.at,
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            self.port.variant().queues(),
            VECTORS[self.index],
            if self.port.variant().launch_time() {
                ", LaunchTime on queue 0"
            } else {
                ""
            },
        )
    }
}
