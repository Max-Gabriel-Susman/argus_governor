//! Resetting the machine, for a restart the gateway asks for.
//!
//! The ways, in order, each tried only if the one before left the machine
//! running: the FADT's reset register, if it has one in I/O space; then the
//! PCI reset control register at port 0xCF9, a soft reset (2) and then a
//! hard one (6), as Intel's chipsets define it and QEMU's q35 and PIIX
//! emulate it; then the keyboard controller's pulse of the reset line
//! (0xFE to port 0x64), the oldest way a PC has. What follows them all is a
//! halt, so a machine none of them resets stops rather than runs on.

use crate::acpi::ResetRegister;

/// The PCI reset control register.
pub const RESET_CONTROL: u16 = 0xCF9;
/// The keyboard controller's command port, and its reset pulse.
pub const KEYBOARD_COMMAND: u16 = 0x64;
pub const KEYBOARD_RESET: u8 = 0xFE;

/// The port writes to try, in order.
pub fn writes(register: Option<ResetRegister>) -> [Option<(u16, u8)>; 4] {
    [
        register.map(|r| (r.port, r.value)),
        Some((RESET_CONTROL, 0x02)),
        Some((RESET_CONTROL, 0x06)),
        Some((KEYBOARD_COMMAND, KEYBOARD_RESET)),
    ]
}

/// Resets the machine, calling `wait` after each write to give it time to
/// take.
///
/// # Safety
///
/// Nothing may need to run afterwards: whatever the caller hasn't finished
/// is lost, as at a power cut. The caller owns the ports, which on a PC
/// belong to the chipset and the keyboard controller, or to nothing.
pub unsafe fn reset(register: Option<ResetRegister>, mut wait: impl FnMut()) -> ! {
    for (port, value) in writes(register).into_iter().flatten() {
        // SAFETY: the caller owns the ports, and nothing needs to run after.
        unsafe { crate::port::outb(port, value) };
        wait();
    }
    loop {
        // SAFETY: a halt with interrupts masked touches nothing.
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fadt_register_goes_first_then_the_legacy_ways() {
        let fadt = Some(ResetRegister {
            port: 0xCF9,
            value: 0x0F,
        });
        assert_eq!(
            writes(fadt),
            [
                Some((0xCF9, 0x0F)),
                Some((0xCF9, 0x02)),
                Some((0xCF9, 0x06)),
                Some((0x64, 0xFE))
            ]
        );
        assert_eq!(writes(None)[0], None);
        assert_eq!(writes(None)[3], Some((0x64, 0xFE)));
    }
}
