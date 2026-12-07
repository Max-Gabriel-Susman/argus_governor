//! A 16550-compatible UART, driven directly.
//!
//! The driver only needs to read and write the UART's eight registers. How it
//! reaches them is a separate [`Registers`] implementation. [`PortIo`] covers
//! COM ports at I/O ports: QEMU's, and the Supermicro box's, where a Super I/O
//! chip provides legacy 16550s with COM1 at 0x3F8 and COM2 at 0x2F8.

use super::SerialPort;
use crate::port;

/// I/O base of COM1 on a PC.
pub const COM1_BASE: u16 = 0x3F8;

/// Divisor for 115200 baud with a PC UART's 1.8432 MHz clock.
pub const BAUD_115200: u16 = 1;

/// I/O bases of the four legacy COM ports, COM1 to COM4. COM1 and COM2 are
/// fixed on a PC. COM3 and COM4 are only where firmware usually puts them;
/// the box's firmware says where in its ACPI tables.
pub const LEGACY_COM_BASES: [u16; 4] = [0x3F8, 0x2F8, 0x3E8, 0x2E8];

// Register offsets. With LCR.DLAB set, offsets 0 and 1 hold the divisor.
const THR: u8 = 0; // transmit holding register (write); divisor low byte with DLAB
const IER: u8 = 1; // interrupt enable; divisor high byte with DLAB
const FCR: u8 = 2; // FIFO control (write)
const IIR: u8 = 2; // interrupt identification (read)
const LCR: u8 = 3; // line control
const MCR: u8 = 4; // modem control
const LSR: u8 = 5; // line status
const SCR: u8 = 7; // scratch: a spare byte that does nothing to the UART

const LCR_DLAB: u8 = 0x80; // divisor latch access
const LCR_8N1: u8 = 0x03; // 8 data bits, no parity, 1 stop bit
const FCR_ENABLE_AND_CLEAR: u8 = 0xC7; // FIFOs on, both cleared, 14-byte RX trigger
const MCR_DTR_RTS: u8 = 0x03; // OUT2 stays off: on a PC it gates the UART's IRQ line
const LSR_THR_EMPTY: u8 = 0x20; // the UART can take another byte
const IER_THR_EMPTY: u8 = 0x02; // interrupt when the transmitter can take a byte
const MCR_OUT2: u8 = 0x08; // on a PC, connects the UART's interrupt to its IRQ line

/// How the driver reaches the UART's registers, numbered 0 to 7.
pub trait Registers {
    fn read(&mut self, register: u8) -> u8;
    fn write(&mut self, register: u8, value: u8);
}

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

/// A 16550 set up for polled transmit: no interrupts, FIFOs on, 8N1.
pub struct Uart16550<R: Registers> {
    regs: R,
}

impl<R: Registers> Uart16550<R> {
    /// Programs the UART from scratch. `divisor` is the UART clock divided by
    /// 16 × baud, so [`BAUD_115200`] for a PC's COM ports.
    ///
    /// Every register the driver relies on is written, so whatever state the
    /// firmware left behind doesn't matter, its serial console redirection
    /// included. Afterwards: interrupts off, 8N1 at the given baud, FIFOs on
    /// and cleared, DTR and RTS on, OUT2 off.
    pub fn new(mut regs: R, divisor: u16) -> Self {
        let [divisor_low, divisor_high] = divisor.to_le_bytes();
        regs.write(IER, 0x00); // no interrupts: transmit is polled
        regs.write(LCR, LCR_DLAB); // offsets 0 and 1 become the divisor
        regs.write(THR, divisor_low);
        regs.write(IER, divisor_high);
        regs.write(LCR, LCR_8N1); // clears DLAB again
        regs.write(FCR, FCR_ENABLE_AND_CLEAR);
        regs.write(MCR, MCR_DTR_RTS);
        Self { regs }
    }
}

impl<R: Registers> Uart16550<R> {
    /// Asks for one interrupt, to check that the UART's IRQ reaches the CPU:
    /// the transmitter-empty interrupt, which an idle UART raises at once.
    /// The interrupt handler turns it off again with [`quiet`].
    pub fn request_interrupt(&mut self) {
        self.regs.write(MCR, MCR_DTR_RTS | MCR_OUT2);
        self.regs.write(IER, IER_THR_EMPTY);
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

impl<R: Registers> SerialPort for Uart16550<R> {
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            // Wait until the transmitter can take a byte. A missing UART reads
            // as 0xFF, which has this bit set, so this can't hang on one.
            while self.regs.read(LSR) & LSR_THR_EMPTY == 0 {
                core::hint::spin_loop();
            }
            self.regs.write(THR, byte);
        }
    }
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
