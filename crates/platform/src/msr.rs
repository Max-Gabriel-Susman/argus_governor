//! Model-specific registers and the time-stamp counter.
//!
//! The MSR numbers are from the Intel SDM, volume 4. Each function is one
//! instruction.

use core::arch::asm;

/// The local APIC's base address and mode bits (enable, x2APIC).
pub const IA32_APIC_BASE: u32 = 0x1B;
/// The page attribute table.
pub const IA32_PAT: u32 = 0x277;
/// The TSC value at which the local APIC timer fires in TSC-deadline mode.
pub const IA32_TSC_DEADLINE: u32 = 0x6E0;
/// The extended feature enables, NX among them.
pub const IA32_EFER: u32 = 0xC000_0080;

/// Reads `msr`.
///
/// # Safety
///
/// The CPU must have `msr`, or RDMSR raises #GP.
pub unsafe fn read(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the caller names an MSR the CPU has.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
    }
    u64::from(high) << 32 | u64::from(low)
}

/// Writes `value` to `msr`.
///
/// # Safety
///
/// The CPU must have `msr`, the value must be valid for it, and the change
/// it makes must be safe for everything running.
pub unsafe fn write(msr: u32, value: u64) {
    // SAFETY: as the caller promises.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack, preserves_flags));
    }
}

/// Reads the time-stamp counter.
///
/// RDTSC isn't serializing: the CPU may read the counter before earlier
/// instructions finish. The time base only compares readings milliseconds
/// apart, where that doesn't matter.
pub fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: RDTSC only reads the counter. CR4.TSD, which would make it
    // fault outside ring 0, doesn't matter in ring 0, where this runs.
    unsafe {
        asm!("rdtsc", out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags))
    };
    u64::from(high) << 32 | u64::from(low)
}
