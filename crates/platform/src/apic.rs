//! The local APIC: in xAPIC mode through its page of registers, in x2APIC
//! mode through MSRs.
//!
//! From the Intel SDM, volume 3A, the chapter on the APIC: "Local APIC
//! Registers" for the offsets, "x2APIC Mode" for the MSR numbers (0x800 plus
//! the xAPIC offset divided by 16), "Local Vector Table", "APIC Timer" with
//! its one-shot and TSC-deadline modes, "Spurious Interrupt" and "End of
//! Interrupt". The node uses only the boot CPU's.
//!
//! The rules are plain register values over a [`Registers`] trait, so the
//! tests check what gets written without a CPU.

/// The vector the APIC delivers when an interrupt goes away before the CPU
/// takes it. Its low four bits must be ones on older APICs, so 0xFF.
pub const SPURIOUS_VECTOR: u8 = 0xFF;

/// Register offsets in the xAPIC page.
pub const ID: u32 = 0x020;
pub const VERSION: u32 = 0x030;
pub const TASK_PRIORITY: u32 = 0x080;
pub const EOI: u32 = 0x0B0;
pub const SPURIOUS: u32 = 0x0F0;
pub const ERROR_STATUS: u32 = 0x280;
pub const LVT_TIMER: u32 = 0x320;
pub const LVT_LINT0: u32 = 0x350;
pub const LVT_LINT1: u32 = 0x360;
pub const LVT_ERROR: u32 = 0x370;
pub const INITIAL_COUNT: u32 = 0x380;
pub const CURRENT_COUNT: u32 = 0x390;
pub const DIVIDE: u32 = 0x3E0;

/// In the spurious-interrupt register: the APIC's software enable.
pub const SOFTWARE_ENABLE: u32 = 1 << 8;
/// In an LVT entry: masked.
pub const MASKED: u32 = 1 << 16;
/// In the timer's LVT entry, bits 17 and 18: one-shot is 0, periodic 1,
/// TSC-deadline 2.
pub const TIMER_TSC_DEADLINE: u32 = 2 << 17;
/// The divide configuration for dividing the timer's clock by 1.
pub const DIVIDE_BY_1: u32 = 0b1011;

/// The x2APIC MSR for xAPIC register `offset`.
pub const fn x2apic_msr(offset: u32) -> u32 {
    0x800 + (offset >> 4)
}

/// How the APIC's registers are reached, by xAPIC offset.
pub trait Registers {
    fn read(&mut self, offset: u32) -> u32;
    fn write(&mut self, offset: u32, value: u32);
}

/// Which mode the APIC is in, and so how its registers are reached. Plain
/// data, so an interrupt handler can make one to send its EOI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// xAPIC: the register page at this physical address, identity-mapped
    /// and uncached.
    XApic(u64),
    /// x2APIC: MSRs.
    X2Apic,
}

impl Registers for Access {
    fn read(&mut self, offset: u32) -> u32 {
        match *self {
            // SAFETY: an Access is only made for the APIC's own page, mapped
            // uncached, or for an APIC in x2APIC mode (see enable_x2apic).
            Self::XApic(base) => unsafe {
                core::ptr::read_volatile((base + u64::from(offset)) as usize as *const u32)
            },
            // SAFETY: as above; the x2APIC MSRs exist once x2APIC is on.
            Self::X2Apic => unsafe { crate::msr::read(x2apic_msr(offset)) as u32 },
        }
    }

    fn write(&mut self, offset: u32, value: u32) {
        match *self {
            // SAFETY: as in read.
            Self::XApic(base) => unsafe {
                core::ptr::write_volatile((base + u64::from(offset)) as usize as *mut u32, value)
            },
            // SAFETY: as in read.
            Self::X2Apic => unsafe { crate::msr::write(x2apic_msr(offset), value.into()) },
        }
    }
}

/// The boot CPU's local APIC.
pub struct LocalApic<R: Registers> {
    regs: R,
    x2apic: bool,
}

impl<R: Registers> LocalApic<R> {
    /// `x2apic` says which mode the APIC is in: it decides how wide the ID
    /// is.
    pub fn new(regs: R, x2apic: bool) -> Self {
        Self { regs, x2apic }
    }

    /// Turns the APIC on with every local interrupt masked: the timer, the
    /// error interrupt and LINT0, where a PC's 8259 is wired in virtual-wire
    /// mode. LINT1, normally NMI, stays as the firmware set it. All
    /// priorities pass, and spurious interrupts arrive at
    /// [`SPURIOUS_VECTOR`].
    pub fn enable(&mut self) {
        self.regs.write(LVT_TIMER, MASKED);
        self.regs.write(LVT_LINT0, MASKED);
        self.regs.write(LVT_ERROR, MASKED);
        self.regs.write(TASK_PRIORITY, 0);
        self.regs
            .write(SPURIOUS, SOFTWARE_ENABLE | u32::from(SPURIOUS_VECTOR));
        // Clear any error the firmware left: a write latches the errors,
        // the second clears them.
        self.regs.write(ERROR_STATUS, 0);
        self.regs.write(ERROR_STATUS, 0);
    }

    /// This CPU's APIC ID: the top byte in xAPIC mode, all 32 bits in
    /// x2APIC mode.
    pub fn id(&mut self) -> u32 {
        let id = self.regs.read(ID);
        if self.x2apic { id } else { id >> 24 }
    }

    /// The version register's version number.
    pub fn version(&mut self) -> u8 {
        self.regs.read(VERSION) as u8
    }

    /// Ends the interrupt being handled, so lower-priority ones can come.
    pub fn end_of_interrupt(&mut self) {
        self.regs.write(EOI, 0);
    }

    /// Puts the timer in TSC-deadline mode, firing `vector` when the TSC
    /// reaches the value written to IA32_TSC_DEADLINE.
    pub fn timer_tsc_deadline(&mut self, vector: u8) {
        self.regs
            .write(LVT_TIMER, TIMER_TSC_DEADLINE | u32::from(vector));
    }

    /// Puts the timer in one-shot mode at its full clock, firing `vector`
    /// once the count written by [`start`](Self::start) runs down. It
    /// stays stopped until then.
    pub fn timer_one_shot(&mut self, vector: u8) {
        self.regs.write(DIVIDE, DIVIDE_BY_1);
        self.regs.write(INITIAL_COUNT, 0);
        self.regs.write(LVT_TIMER, u32::from(vector));
    }

    /// Starts a one-shot count; 0 stops the timer.
    pub fn start(&mut self, count: u32) {
        self.regs.write(INITIAL_COUNT, count);
    }

    /// What's left of the one-shot count.
    pub fn remaining(&mut self) -> u32 {
        self.regs.read(CURRENT_COUNT)
    }

    /// Starts the timer counting down from `u32::MAX` at its full clock,
    /// masked, so its rate can be measured against another counter with
    /// [`counted`](Self::counted). [`mask_timer`](Self::mask_timer) stops
    /// it.
    pub fn free_run(&mut self) {
        self.regs.write(LVT_TIMER, MASKED);
        self.regs.write(DIVIDE, DIVIDE_BY_1);
        self.regs.write(INITIAL_COUNT, u32::MAX);
    }

    /// How far the timer has counted since [`free_run`](Self::free_run).
    pub fn counted(&mut self) -> u32 {
        u32::MAX - self.remaining()
    }

    /// Masks the timer.
    pub fn mask_timer(&mut self) {
        self.regs.write(INITIAL_COUNT, 0);
        self.regs.write(LVT_TIMER, MASKED);
    }
}

/// In IA32_APIC_BASE: the APIC is on, and in x2APIC mode.
const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
const APIC_X2APIC: u64 = 1 << 10;

/// Moves the APIC from xAPIC to x2APIC mode. The firmware leaves it in
/// xAPIC mode with the global enable on, the one state from which the
/// switch is allowed in one write.
///
/// # Safety
///
/// The CPU must have x2APIC (CPUID leaf 1, ECX bit 21), and nothing may be
/// using the xAPIC page.
pub unsafe fn enable_x2apic() {
    // SAFETY: every x86-64 CPU has IA32_APIC_BASE; the caller vouches for
    // x2APIC.
    unsafe {
        let base = crate::msr::read(crate::msr::IA32_APIC_BASE);
        crate::msr::write(
            crate::msr::IA32_APIC_BASE,
            base | APIC_GLOBAL_ENABLE | APIC_X2APIC,
        );
    }
}

/// Arms the TSC-deadline timer: it fires when the TSC reaches `tsc`. A
/// value already passed fires at once, and 0 disarms it.
///
/// # Safety
///
/// The CPU must have TSC-deadline mode (CPUID leaf 1, ECX bit 24), and the
/// timer's LVT entry must be in that mode.
pub unsafe fn arm_tsc_deadline(tsc: u64) {
    // SAFETY: as the caller promises. The SDM asks for a fence between an
    // xAPIC write to the LVT and this WRMSR, which isn't serializing, so
    // the timer is in its mode before it's armed.
    unsafe {
        core::arch::asm!("mfence", options(nostack, preserves_flags));
        crate::msr::write(crate::msr::IA32_TSC_DEADLINE, tsc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records writes; reads give what the test put there.
    #[derive(Default)]
    struct Fake {
        writes: Vec<(u32, u32)>,
        values: Vec<(u32, u32)>,
    }

    impl Registers for Fake {
        fn read(&mut self, offset: u32) -> u32 {
            self.values
                .iter()
                .find(|(o, _)| *o == offset)
                .map_or(0, |(_, v)| *v)
        }

        fn write(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
        }
    }

    #[test]
    fn x2apic_msrs_follow_the_offsets() {
        assert_eq!(x2apic_msr(ID), 0x802);
        assert_eq!(x2apic_msr(EOI), 0x80B);
        assert_eq!(x2apic_msr(SPURIOUS), 0x80F);
        assert_eq!(x2apic_msr(LVT_TIMER), 0x832);
        assert_eq!(x2apic_msr(INITIAL_COUNT), 0x838);
        assert_eq!(x2apic_msr(DIVIDE), 0x83E);
    }

    #[test]
    fn enabling_masks_the_local_interrupts_before_turning_it_on() {
        let mut apic = LocalApic::new(Fake::default(), false);
        apic.enable();
        let w = &apic.regs.writes;
        let at = |offset| w.iter().position(|(o, _)| *o == offset).unwrap();
        assert!(w.contains(&(LVT_TIMER, MASKED)));
        assert!(w.contains(&(LVT_LINT0, MASKED)));
        assert!(w.contains(&(LVT_ERROR, MASKED)));
        assert!(w.contains(&(SPURIOUS, 0x1FF)), "enabled, vector 0xFF");
        assert!(at(LVT_LINT0) < at(SPURIOUS), "masked before enabled");
        assert!(
            !w.iter().any(|(o, _)| *o == LVT_LINT1),
            "LINT1 (NMI) is left alone"
        );
    }

    #[test]
    fn the_id_is_the_top_byte_only_in_xapic_mode() {
        let regs = || Fake {
            values: vec![(ID, 0x0300_0000)],
            ..Fake::default()
        };
        assert_eq!(LocalApic::new(regs(), false).id(), 3);
        assert_eq!(LocalApic::new(regs(), true).id(), 0x0300_0000);
    }

    #[test]
    fn timer_modes() {
        let mut apic = LocalApic::new(Fake::default(), true);
        apic.timer_tsc_deadline(0x40);
        assert_eq!(apic.regs.writes, [(LVT_TIMER, 0x4_0040)]);
        let mut apic = LocalApic::new(Fake::default(), false);
        apic.timer_one_shot(0x40);
        apic.start(1000);
        assert_eq!(
            apic.regs.writes,
            [
                (DIVIDE, DIVIDE_BY_1),
                (INITIAL_COUNT, 0),
                (LVT_TIMER, 0x40),
                (INITIAL_COUNT, 1000)
            ]
        );
    }

    #[test]
    fn free_running_is_masked_and_counts_up_from_the_full_count() {
        let mut apic = LocalApic::new(
            Fake {
                values: vec![(CURRENT_COUNT, u32::MAX - 500)],
                ..Fake::default()
            },
            false,
        );
        apic.free_run();
        assert_eq!(
            apic.regs.writes,
            [
                (LVT_TIMER, MASKED),
                (DIVIDE, DIVIDE_BY_1),
                (INITIAL_COUNT, u32::MAX)
            ]
        );
        assert_eq!(apic.counted(), 500);
    }
}
