//! The PSE's interrupt lines, without a vendor crate to name them.
//!
//! No PAC or SVD exists for the PSE, so cortex-m-rt's default vector table
//! sends every device interrupt to `DefaultHandler`, which dispatches on the
//! line number. Lines come from Intel's pse.dtsi (rtos-if-drivers, branch
//! zephyr-pse): 106 of them, 3 priority bits.

use cortex_m::interrupt::InterruptNumber;
use cortex_m::peripheral::NVIC;
use cortex_m_rt::exception;

use crate::{hpet, node};

/// A PSE interrupt line by number.
#[derive(Clone, Copy)]
pub struct Line(pub u16);

// SAFETY: the numbers are the PSE's own lines, all below its 106.
unsafe impl InterruptNumber for Line {
    fn number(self) -> u16 {
        self.0
    }
}

/// The PSE implements 3 priority bits, the top of the byte, and 0 is the
/// most urgent. The control step comes before the clock.
const PRIORITY_STEP: u8 = 1 << 5;
const PRIORITY_CLOCK: u8 = 2 << 5;

/// Sets the lines' priorities and unmasks them.
pub fn enable(nvic: &mut NVIC) {
    // SAFETY: both handlers below are ready before the lines are unmasked,
    // and nothing relies on the priorities as a lock: everything the two
    // share with the tasks is behind a critical section.
    unsafe {
        nvic.set_priority(Line(hpet::IRQ_STEP), PRIORITY_STEP);
        nvic.set_priority(Line(hpet::IRQ_CLOCK), PRIORITY_CLOCK);
        NVIC::unmask(Line(hpet::IRQ_STEP));
        NVIC::unmask(Line(hpet::IRQ_CLOCK));
    }
}

#[exception]
unsafe fn DefaultHandler(line: i16) {
    match line {
        l if l == hpet::IRQ_STEP as i16 => node::control_step(),
        l if l == hpet::IRQ_CLOCK as i16 => hpet::clock_interrupt(),
        // An exception (negative) or a line nothing unmasked.
        _ => panic!("interrupt {line} has no handler"),
    }
}
