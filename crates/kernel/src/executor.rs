//! A raw Embassy executor and the loop that polls it.
//!
//! `embassy-executor` is built without a `platform-*` feature, so it brings
//! no run loop of its own. It needs two things from us:
//!
//! - a function exported as `__pender`, which it calls whenever a task is
//!   spawned or woken. Ours only raises a flag;
//! - something that calls `poll` after that. Here that's [`run`].
//!
//! When there's nothing to poll and no timer has fired, the loop halts the
//! CPU until an interrupt: the APIC timer when the next timer is due, or a
//! device. It checks the flags with interrupts masked and unmasks them in
//! the instruction before HLT, which takes effect only once HLT has started,
//! so an interrupt that comes after the check still wakes it.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use embassy_executor::{Spawner, raw};
use static_cell::StaticCell;

use crate::time;

/// Raised by the pender, lowered by [`run`] just before it polls.
static WORK_PENDING: AtomicBool = AtomicBool::new(false);

/// How many times the loop has halted the CPU.
static HALTS: AtomicU64 = AtomicU64::new(0);

/// `poll` and `spawner` need a `&'static` executor. A `StaticCell` hands out
/// that reference once, at run time.
static EXECUTOR: StaticCell<raw::Executor> = StaticCell::new();

/// Called by the executor when a task becomes ready to run.
///
/// It must not call `poll` itself, because `poll` can call the pender and
/// `poll` must never run reentrantly. So it only records that there is work.
#[unsafe(export_name = "__pender")]
fn pender(_context: *mut ()) {
    WORK_PENDING.store(true, Ordering::Release);
}

/// How many times the CPU has halted waiting for work.
pub fn halts() -> u64 {
    HALTS.load(Ordering::Relaxed)
}

/// Creates the executor, lets `spawn` start tasks on it, then runs it until
/// `done` returns true. Interrupts must be set up, and are unmasked.
pub fn run(spawn: impl FnOnce(Spawner), done: impl Fn() -> bool) {
    // The context pointer is handed back to the pender. One executor needs
    // none. EXECUTOR.init panics if run is ever called twice.
    let executor: &'static raw::Executor = EXECUTOR.init(raw::Executor::new(core::ptr::null_mut()));
    spawn(executor.spawner());

    while !done() {
        // SAFETY: CLI only masks interrupts, and every path below unmasks them
        // again. No `nomem`: the flags must be read after it, not before.
        unsafe { asm!("cli", options(nostack)) };
        if time::take_fired() {
            // SAFETY: as above.
            unsafe { asm!("sti", options(nostack)) };
            time::service();
        } else if WORK_PENDING.swap(false, Ordering::AcqRel) {
            // SAFETY: as above.
            unsafe { asm!("sti", options(nostack)) };
            // SAFETY: only this loop calls poll, and the pender never does,
            // so poll is not reentered.
            unsafe { executor.poll() };
        } else {
            HALTS.fetch_add(1, Ordering::Relaxed);
            // SAFETY: STI then HLT: the interrupt shadow keeps interrupts
            // off until HLT has begun, so one that is already pending wakes
            // it rather than being taken before it and missed.
            unsafe { asm!("sti", "hlt", options(nostack)) };
        }
    }
}
