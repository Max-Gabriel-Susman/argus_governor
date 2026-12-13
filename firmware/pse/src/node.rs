//! The node: governor_node's runtime, the same rules the x86 kernel runs,
//! with the fake I/O around it (governor_pse::fake).
//!
//! - The control step runs every [`governor_node::site::PERIOD`] from HPET
//!   timer 1's interrupt ([`control_step`]). Only the step advances the
//!   heartbeat, as on x86.
//! - The `link` task is the gateway's side of the link, faked: leases in,
//!   telemetry out, through the node's own Modbus slave.
//! - The `field` task is the field bus: the node's master and a fake PLC.
//! - The `status` task copies a few figures into [`STATUS`] every second.
//!
//! Everything they share is in [`NODE`], reached only inside a critical
//! section, so the control step never finds it half changed.

use core::cell::{Cell, RefCell};

use critical_section::Mutex;
use embassy_time::{Duration, Instant as Tick, Timer};
use governor_core::time::Instant;
use governor_node::link::{self, BootRecord};
use governor_node::runtime::{Runtime, Unusable};
use governor_pse::clock;
use governor_pse::fake::{self, Gateway, Plc};

use crate::hpet;

struct Node {
    runtime: Runtime,
    gateway: Gateway,
    plc: Plc,
    /// When step 0 was, in ticks, and the step armed last.
    start: u64,
    step: u64,
}

static NODE: Mutex<RefCell<Option<Node>>> = Mutex::new(RefCell::new(None));

fn with_node<R>(f: impl FnOnce(&mut Node) -> R) -> Option<R> {
    critical_section::with(|cs| NODE.borrow_ref_mut(cs).as_mut().map(f))
}

fn now() -> Instant {
    clock::instant(hpet::now())
}

fn tick(at: Instant) -> Tick {
    Tick::from_ticks(clock::ticks(at))
}

/// A few figures, for a debugger or a later step's report to the host.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Status {
    /// The heartbeat: control steps so far, wrapping.
    pub beat: u16,
    /// The widest gap between steps lately, in ms.
    pub widest_step_ms: u16,
    /// The output, in whole watts.
    pub output_w: i32,
    /// Leases the node took from the fake gateway.
    pub leases: u32,
    /// Heartbeats written to the fake PLC.
    pub plc_writes: u32,
}

#[unsafe(no_mangle)]
pub static STATUS: Mutex<Cell<Status>> = Mutex::new(Cell::new(Status {
    beat: 0,
    widest_step_ms: 0,
    output_w: 0,
    leases: 0,
    plc_writes: 0,
}));

/// Starts the node with the fake I/O at step 0, and arms step 1.
pub fn start() -> Result<(), Unusable> {
    let start = hpet::now();
    let at = clock::instant(start);
    let runtime = Runtime::new(&fake::config(), fake::BOOT_NONCE, BootRecord::SIMULATED, at)?;
    let (step, due) = clock::next(start, 0, hpet::now(), hpet::MIN_DELAY);
    critical_section::with(|cs| {
        NODE.borrow(cs).replace(Some(Node {
            runtime,
            gateway: Gateway::new(at),
            plc: Plc::running(),
            start,
            step,
        }));
    });
    hpet::arm_step(due);
    Ok(())
}

/// HPET timer 1's interrupt: the control step, then the next one armed.
pub fn control_step() {
    hpet::step_interrupt();
    let now = hpet::now();
    let due = with_node(|node| {
        node.runtime.step(clock::instant(now));
        let (step, due) = clock::next(node.start, node.step, hpet::now(), hpet::MIN_DELAY);
        node.step = step;
        due
    });
    if let Some(due) = due {
        hpet::arm_step(due);
    }
}

#[embassy_executor::task]
pub async fn link() {
    loop {
        let Some(next) = with_node(|n| n.gateway.turn(&mut n.runtime, now())) else {
            return;
        };
        Timer::at(tick(next)).await;
    }
}

#[embassy_executor::task]
pub async fn field() {
    loop {
        let Some(Some(next)) = with_node(|n| fake::field_turn(&mut n.runtime, &mut n.plc, now()))
        else {
            return;
        };
        Timer::at(tick(next)).await;
    }
}

#[embassy_executor::task]
pub async fn status() {
    loop {
        with_node(|n| {
            let status = Status {
                beat: n.runtime.beat(),
                widest_step_ms: u16::try_from(n.runtime.widest_step().as_millis())
                    .unwrap_or(u16::MAX),
                output_w: link::whole(n.runtime.output().0),
                leases: n.gateway.accepted,
                plc_writes: n.plc.writes,
            };
            critical_section::with(|cs| STATUS.borrow(cs).set(status));
        });
        Timer::after(Duration::from_secs(1)).await;
    }
}
