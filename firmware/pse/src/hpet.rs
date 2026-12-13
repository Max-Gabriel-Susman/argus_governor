//! The PSE's HPET: embassy-time's clock and alarm on timer 0, and the
//! control step's interrupt on timer 1.
//!
//! Not the IA-PC HPET that the x86 side reads (governor_platform::hpet).
//! Intel's SEDI driver for the PSE (drivers/hpet/sedi_hpet.c, BSD-3-Clause)
//! shows the differences: it counts at 32.768 kHz and gives its period in
//! picoseconds, not femtoseconds; a status register at 0x160 says which
//! writes are still settling, and each write waits for its bits to clear;
//! and the 64-bit counter is read high, low, high. Timer 0 is 64 bits wide
//! and raises the PSE's interrupt 19; timer 1's comparator is 32 bits wide
//! and it raises interrupt 20 (sedi_soc_regs.h). Both are level-triggered,
//! so each handler clears its timer's status bit. Nothing here has run on a
//! board yet.

use core::cell::RefCell;
use core::ptr::{read_volatile, write_volatile};
use core::task::Waker;

use critical_section::Mutex;
use embassy_time_queue_utils::Queue;

const BASE: usize = 0x40A0_0000;

const GCID_HIGH: usize = 0x04;
const GCFG: usize = 0x10;
const GIS: usize = 0x20;
const MCV_LOW: usize = 0xF0;
const MCV_HIGH: usize = 0xF4;
const T0C: usize = 0x100;
const T0CV: usize = 0x108;
const T1C: usize = 0x120;
const T1CV: usize = 0x128;
const CTRL_STS: usize = 0x160;

// CTRL_STS: a write to this register hasn't settled yet.
const STS_GENERAL_CONFIG: u32 = 1 << 0;
const STS_GENERAL_INT_STATUS: u32 = 1 << 1;
const STS_MAIN_COUNTER: u32 = 3 << 2;
const STS_TIMER0_CONFIG: u32 = 1 << 4;
const STS_TIMER1_CONFIG: u32 = 1 << 5;
const STS_TIMER0_COMPARATOR: u32 = 3 << 7;
const STS_TIMER1_COMPARATOR: u32 = 1 << 9;

const ENABLE_CNF: u32 = 1 << 0;
const LEGACY_RT_CNF: u32 = 1 << 1;
const TN_INT_TYPE_LEVEL: u32 = 1 << 1;
const TN_INT_ENB: u32 = 1 << 2;
const TN_ROUTE_SHIFT: u32 = 9;
const TN_ROUTE_MASK: u32 = 0x1F << TN_ROUTE_SHIFT;

/// Timer 0's interrupt line on the PSE's NVIC: the clock.
pub const IRQ_CLOCK: u16 = 19;
/// Timer 1's: the control step.
pub const IRQ_STEP: u16 = 20;
/// 32.768 kHz as a period in picoseconds, SEDI's default.
pub const PERIOD_PS: u32 = 30_517_578;
/// The nearest a comparator may be set ahead of the counter, in ticks.
/// SEDI's `hpet_min_delay`.
pub const MIN_DELAY: u64 = 5;

// embassy-time is built for the HPET's own rate.
const _: () = assert!(embassy_time_driver::TICK_HZ == governor_pse::clock::HZ);

fn read(offset: usize) -> u32 {
    // SAFETY: a register of the PSE's HPET, which only this module touches.
    unsafe { read_volatile((BASE + offset) as *const u32) }
}

fn write(offset: usize, value: u32) {
    // SAFETY: as in read.
    unsafe { write_volatile((BASE + offset) as *mut u32, value) }
}

fn wait_idle(bits: u32) {
    while read(CTRL_STS) & bits != 0 {}
}

/// Why the HPET can't be the clock.
#[derive(Clone, Copy, Debug)]
pub enum Problem {
    /// Its period isn't 32.768 kHz; the value it gave, in picoseconds.
    Period(u32),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Period(ps) => write!(f, "its period is {ps} ps, not {PERIOD_PS} ps"),
        }
    }
}

/// Sets a timer's route to `irq`, level-triggered, with its interrupt off.
fn route(config: usize, irq: u16) {
    let tnc = read(config) & !TN_ROUTE_MASK & !TN_INT_ENB;
    write(
        config,
        tnc | TN_INT_TYPE_LEVEL | (u32::from(irq) << TN_ROUTE_SHIFT),
    );
}

/// Resets the counter to 0, routes timers 0 and 1 to their lines with their
/// interrupts off, and starts counting. SEDI's `sedi_hpet_init`, for the
/// two timers used here.
pub fn init() -> Result<(), Problem> {
    let period = read(GCID_HIGH);
    if period != PERIOD_PS {
        return Err(Problem::Period(period));
    }
    wait_idle(
        STS_GENERAL_CONFIG
            | STS_MAIN_COUNTER
            | STS_TIMER0_CONFIG
            | STS_TIMER0_COMPARATOR
            | STS_TIMER1_CONFIG
            | STS_TIMER1_COMPARATOR,
    );
    write(GCFG, read(GCFG) & !ENABLE_CNF);
    write(GIS, 0b111);
    write(MCV_LOW, 0);
    write(MCV_HIGH, 0);
    route(T0C, IRQ_CLOCK);
    route(T1C, IRQ_STEP);
    wait_idle(STS_GENERAL_CONFIG);
    write(GCFG, ENABLE_CNF | LEGACY_RT_CNF);
    Ok(())
}

/// The counter, in ticks of 1/32768 s since [`init`].
pub fn now() -> u64 {
    loop {
        let high = read(MCV_HIGH);
        let low = read(MCV_LOW);
        if read(MCV_HIGH) == high {
            return (u64::from(high) << 32) | u64::from(low);
        }
    }
}

/// Clears timer `n`'s interrupt status, as SEDI's handler does first.
fn clear(n: u32) {
    wait_idle(STS_GENERAL_INT_STATUS);
    write(GIS, 1 << n);
}

/// Arms timer 0 for `at`, or turns its interrupt off for `u64::MAX`.
fn arm_clock(at: u64) {
    wait_idle(STS_TIMER0_CONFIG);
    if at == u64::MAX {
        write(T0C, read(T0C) & !TN_INT_ENB);
        return;
    }
    wait_idle(STS_TIMER0_COMPARATOR);
    let at = at.max(now() + MIN_DELAY);
    // SEDI writes the comparator as one 64-bit store; so does this.
    // SAFETY: timer 0's comparator, 8-byte aligned.
    unsafe { write_volatile((BASE + T0CV) as *mut u64, at) };
    wait_idle(STS_TIMER0_CONFIG);
    write(T0C, read(T0C) | TN_INT_ENB);
}

/// Arms timer 1 for the control step due at `at`, which the caller has
/// made at least [`MIN_DELAY`] ahead (governor_pse::clock::next). Its
/// comparator holds the low 32 bits: about 36 hours of ticks, far more than
/// a period.
pub fn arm_step(at: u64) {
    wait_idle(STS_TIMER1_COMPARATOR);
    write(T1CV, at as u32);
    wait_idle(STS_TIMER1_CONFIG);
    write(T1C, read(T1C) | TN_INT_ENB);
}

/// Timer 1's interrupt, before the control step runs: clears it.
pub fn step_interrupt() {
    clear(1);
}

/// Timer 0's interrupt: clears it, wakes what is due, arms the next.
pub fn clock_interrupt() {
    clear(0);
    critical_section::with(|cs| {
        let next = QUEUE.borrow(cs).borrow_mut().next_expiration(now());
        arm_clock(next);
    });
}

static QUEUE: Mutex<RefCell<Queue>> = Mutex::new(RefCell::new(Queue::new()));

struct Driver;

impl embassy_time_driver::Driver for Driver {
    fn now(&self) -> u64 {
        now()
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        critical_section::with(|cs| {
            let mut queue = QUEUE.borrow(cs).borrow_mut();
            if queue.schedule_wake(at, waker) {
                let next = queue.next_expiration(now());
                arm_clock(next);
            }
        });
    }
}

embassy_time_driver::time_driver_impl!(static DRIVER: Driver = Driver);
