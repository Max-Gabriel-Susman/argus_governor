//! Stopping the CPU for good.

use core::arch::asm;

/// Halts this CPU with interrupts masked. This is how a run ends on the real
/// box, where nothing is waiting for an exit status.
///
/// HLT sits in a loop because a non-maskable interrupt can still wake the CPU.
pub fn forever() -> ! {
    loop {
        // SAFETY: CLI and HLT touch no memory, and nothing runs after this.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
