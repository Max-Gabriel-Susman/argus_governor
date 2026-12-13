//! The 16550 drivers, from `governor_uart`, with what reaches a 16550 at I/O
//! ports on a PC: [`PortIo`], the COM ports' bases, and the two checks that
//! go straight to the ports.
//!
//! [`Uart16550`] is the console's driver and [`Port`] the Modbus RTU links'.
//! On the Supermicro box a Super I/O chip provides legacy 16550s with COM1
//! at 0x3F8 and COM2 at 0x2F8, as QEMU's are.

pub use governor_uart::uart16550::*;

use crate::port;
use governor_uart::uart16550::reg::{IER, IIR, MCR, MCR_DTR_RTS, SCR};

/// I/O base of COM1 on a PC.
pub const COM1_BASE: u16 = 0x3F8;

/// Divisor for 115200 baud with a PC UART's 1.8432 MHz clock.
pub const BAUD_115200: u16 = 1;

/// I/O bases of the four legacy COM ports, COM1 to COM4. COM1 and COM2 are
/// fixed on a PC. COM3 and COM4 are only where firmware usually puts them;
/// the box's firmware says where in its ACPI tables.
pub const LEGACY_COM_BASES: [u16; 4] = [0x3F8, 0x2F8, 0x3E8, 0x2E8];

/// Registers at eight consecutive I/O ports, as on a PC's COM ports.
pub struct PortIo {
    base: u16,
}

impl PortIo {
    /// # Safety
    ///
    /// `base` must be the first of the eight I/O ports of a 16550-compatible
    /// UART, and nothing else may drive that UART while this value exists.
    pub const unsafe fn new(base: u16) -> Self {
        Self { base }
    }
}

impl Registers for PortIo {
    fn read(&mut self, register: u8) -> u8 {
        // SAFETY: new()'s contract says these ports are a UART we own.
        unsafe { port::inb(self.base + u16::from(register)) }
    }

    fn write(&mut self, register: u8, value: u8) {
        // SAFETY: as above.
        unsafe { port::outb(self.base + u16::from(register), value) }
    }
}

/// For an interrupt handler: turns the UART's interrupts off again, OUT2
/// with them, and reads its interrupt identification, which is what clears
/// a transmitter-empty interrupt. Returns that identification.
///
/// # Safety
///
/// As for [`PortIo::new`]: `base` is a 16550's, and while this runs nothing
/// else touches its IER, MCR or IIR.
pub unsafe fn quiet(base: u16) -> u8 {
    // SAFETY: as the caller promises.
    let mut regs = unsafe { PortIo::new(base) };
    regs.write(IER, 0);
    regs.write(MCR, MCR_DTR_RTS);
    regs.read(IIR)
}

/// Whether a 16550-compatible UART answers at I/O base `base`, by the scratch
/// register test: a UART gives back what was written to its scratch register.
///
/// A port nothing answers reads as 0xFF on a PC, so two patterns that differ
/// from that and from each other can't both come back by chance. The scratch
/// register gets its old value back afterwards.
///
/// # Safety
///
/// `base` must be the first of eight I/O ports that belong to a 16550 or to
/// nothing, as the legacy COM port addresses do on a PC. Only the scratch
/// register is touched, and no driver uses it, so a UART in use isn't
/// disturbed, even one a [`Uart16550`] is driving.
pub unsafe fn responds(base: u16) -> bool {
    let scratch = base + u16::from(SCR);
    // SAFETY: a UART's scratch register or a port of nothing, per the
    // contract above. The same goes for every access below.
    let saved = unsafe { port::inb(scratch) };
    let answers = [0x55, 0xAA].into_iter().all(|pattern| {
        // SAFETY: as above.
        unsafe { port::outb(scratch, pattern) };
        // SAFETY: as above.
        unsafe { port::inb(scratch) == pattern }
    });
    // SAFETY: as above.
    unsafe { port::outb(scratch, saved) };
    answers
}
