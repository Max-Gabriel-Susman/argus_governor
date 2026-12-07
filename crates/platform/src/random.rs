//! RDRAND, the CPU's random number generator, which the node draws its boot
//! nonce from at every start (Intel's Digital Random Number Generator
//! Software Implementation Guide describes it).

use core::arch::asm;

/// How many times to ask before giving up: the guide's advice. RDRAND fails
/// only while the generator is drained, which a few tries outlast unless it
/// has broken.
const TRIES: u32 = 10;

/// 64 random bits, or None if the generator gave none in [`TRIES`] tries.
///
/// # Safety
///
/// The CPU must have RDRAND: CPUID's flag says so ([`crate::cpuid::RDRAND`]).
/// Without it the instruction faults.
pub unsafe fn rdrand() -> Option<u64> {
    for _ in 0..TRIES {
        let value: u64;
        let ok: u8;
        // SAFETY: RDRAND touches no memory; the caller checked that the CPU
        // has it. The carry flag says whether the value is good.
        unsafe {
            asm!(
                "rdrand {value}",
                "setc {ok}",
                value = out(reg) value,
                ok = out(reg_byte) ok,
                options(nomem, nostack),
            );
        }
        if ok != 0 {
            return Some(value);
        }
    }
    None
}
