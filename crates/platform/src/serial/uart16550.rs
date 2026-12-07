//! A 16550-compatible UART, driven directly.
//!
//! The driver only needs to read and write the UART's eight registers. How it
//! reaches them is a separate [`Registers`] implementation. [`PortIo`] covers
//! COM ports at I/O ports: QEMU's, and the Supermicro box's, where a Super I/O
//! chip provides legacy 16550s with COM1 at 0x3F8 and COM2 at 0x2F8.
//!
//! Two drivers. [`Uart16550`] is the console's: polled transmit at 8N1, for
//! COM1. [`Port`] is the Modbus RTU links': any parity and stop bits (8E1 by
//! default), the receive FIFO interrupting at 14 bytes, every received byte
//! checked for overrun, parity, framing and break errors, both directions
//! driven by the UART's interrupt, and the line turned around either by the
//! hardware or by RTS, released only once the last stop bit has left.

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
const MSR: u8 = 6; // modem status
const SCR: u8 = 7; // scratch: a spare byte that does nothing to the UART

const LCR_DLAB: u8 = 0x80; // divisor latch access
const LCR_8N1: u8 = 0x03; // 8 data bits, no parity, 1 stop bit
const FCR_ENABLE_AND_CLEAR: u8 = 0xC7; // FIFOs on, both cleared, 14-byte RX trigger
const MCR_DTR_RTS: u8 = 0x03; // OUT2 stays off: on a PC it gates the UART's IRQ line
const LSR_THR_EMPTY: u8 = 0x20; // the UART can take another byte
const IER_THR_EMPTY: u8 = 0x02; // interrupt when the transmitter can take a byte
const MCR_OUT2: u8 = 0x08; // on a PC, connects the UART's interrupt to its IRQ line
const MCR_DTR: u8 = 0x01;
const MCR_RTS: u8 = 0x02;
const IER_RECEIVED: u8 = 0x01; // data available, and the FIFO's character timeout
const IER_LINE_STATUS: u8 = 0x04; // an error on a received byte, or a break
const LSR_DATA_READY: u8 = 0x01;
const LSR_OVERRUN: u8 = 0x02;
const LSR_PARITY: u8 = 0x04;
const LSR_FRAMING: u8 = 0x08;
const LSR_BREAK: u8 = 0x10;
/// The transmitter is empty: the FIFO and the shift register, so the last
/// stop bit has left. Not THRE, which only says the FIFO is empty while the
/// shift register may still be sending the last byte.
const LSR_TEMT: u8 = 0x40;
const IIR_NONE: u8 = 0x01; // bit 0 set: no interrupt pending
const IIR_ID: u8 = 0x0F;
const IIR_LINE_STATUS: u8 = 0x06;
const IIR_RECEIVED: u8 = 0x04;
const IIR_TIMEOUT: u8 = 0x0C;
const IIR_THR_EMPTY: u8 = 0x02;
const IIR_MODEM: u8 = 0x00;
/// Bits 6 and 7 of IIR, both set when the FIFOs are on and work (a 16550A
/// or later; the first 16550's FIFO was broken, and the 16450 has none).
const IIR_FIFOS: u8 = 0xC0;
const LCR_TWO_STOP: u8 = 0x04;
const LCR_PARITY: u8 = 0x08;
const LCR_EVEN: u8 = 0x10;
/// The transmit FIFO's depth: the most bytes one THRE interrupt can take.
pub const TX_FIFO: usize = 16;
/// The receive FIFO's depth.
pub const RX_FIFO: usize = 16;
/// The receive FIFO's trigger level FCR_ENABLE_AND_CLEAR sets.
pub const RX_TRIGGER: usize = 14;
/// A PC UART's clock over 16: the baud a divisor of 1 gives.
pub const BASE_BAUD: u32 = 115_200;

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

/// A character's parity bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parity {
    None,
    Even,
    Odd,
}

/// A line's settings: 8 data bits always, as Modbus RTU has them, and the
/// rate, the parity and the stop bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    pub baud: u32,
    pub parity: Parity,
    /// 1 or 2.
    pub stop_bits: u8,
}

/// Why a line can't be set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineError {
    /// A rate the UART's clock can't divide down to exactly.
    Baud(u32),
    StopBits(u8),
}

impl core::fmt::Display for LineError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Baud(baud) => write!(f, "{baud} baud isn't 115200 over a whole divisor"),
            Self::StopBits(n) => write!(f, "{n} stop bits: 1 or 2"),
        }
    }
}

impl Line {
    /// Modbus RTU's default: 19200 baud, 8 data bits, even parity, 1 stop bit.
    pub const RTU: Self = Self {
        baud: 19_200,
        parity: Parity::Even,
        stop_bits: 1,
    };

    /// The divisor for this rate from a PC UART's 1.8432 MHz clock.
    pub fn divisor(&self) -> Result<u16, LineError> {
        if self.baud == 0 || !BASE_BAUD.is_multiple_of(self.baud) {
            return Err(LineError::Baud(self.baud));
        }
        Ok((BASE_BAUD / self.baud) as u16)
    }

    /// The line control register's value: 8 data bits, the parity, the
    /// stop bits, and DLAB clear.
    pub fn lcr(&self) -> Result<u8, LineError> {
        let stop = match self.stop_bits {
            1 => 0,
            2 => LCR_TWO_STOP,
            n => return Err(LineError::StopBits(n)),
        };
        let parity = match self.parity {
            Parity::None => 0,
            Parity::Odd => LCR_PARITY,
            Parity::Even => LCR_PARITY | LCR_EVEN,
        };
        Ok(0x03 | stop | parity)
    }
}

/// Who turns an RS-485 line around between sending and receiving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The hardware, by itself: RTS is left as it is (the box's RS-485 mode,
    /// per Supermicro, has automatic flow control).
    Auto,
    /// RTS: set before the first byte of a frame goes into the FIFO, and
    /// cleared only once the line status register says the transmitter is
    /// empty (TEMT), so the last byte's stop bit isn't cut off.
    Rts,
}

/// Errors on received bytes, counted as the line status register reported
/// them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Errors {
    /// A byte arrived with the FIFO full, and was lost.
    pub overrun: u32,
    pub parity: u32,
    pub framing: u32,
    /// The line held at 0 for longer than a character.
    pub breaks: u32,
}

/// Bytes read from the receive FIFO in one go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batch {
    bytes: [u8; RX_FIFO],
    len: usize,
    /// Bit n is set when byte n came with a line error, or a byte was lost
    /// to an overrun just before it.
    pub errors: u32,
    /// The FIFO's character timeout raised the interrupt: the last byte
    /// arrived 4 characters ago. Otherwise the trigger level did, just now.
    pub timed_out: bool,
}

impl Batch {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Where a frame being sent stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sending {
    /// Nothing to send.
    Idle,
    /// Bytes are still going into the FIFO, a THRE interrupt at a time.
    Filling,
    /// Every byte is in the FIFO or the shift register; [`Port::finish`]
    /// says when the last has left.
    Draining,
}

/// Why a frame wasn't taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// A frame is still going out.
    Busy,
    /// Longer than the buffer.
    TooLong,
}

/// The longest frame [`Port::send`] takes: Modbus RTU's longest.
pub const MAX_FRAME: usize = 256;

/// A 16550 driven by its interrupt, for a Modbus RTU link. See the module's
/// documentation.
pub struct Port<R: Registers> {
    regs: R,
    direction: Direction,
    fifos: bool,
    tx: [u8; MAX_FRAME],
    tx_len: usize,
    tx_at: usize,
    sending: Sending,
    errors: Errors,
}

impl<R: Registers> Port<R> {
    /// Programs the UART from scratch for `line`: interrupts off while it's
    /// set up, the divisor and the line control, the FIFOs on and cleared
    /// with the receive trigger at 14 bytes, DTR on, RTS off in the RTS
    /// mode and on otherwise, OUT2 on, then the received-data and
    /// line-status interrupts on. The transmit interrupt comes on with each
    /// frame sent.
    pub fn new(mut regs: R, line: Line, direction: Direction) -> Result<Self, LineError> {
        let divisor = line.divisor()?;
        let lcr = line.lcr()?;
        let [low, high] = divisor.to_le_bytes();
        regs.write(IER, 0);
        regs.write(LCR, LCR_DLAB);
        regs.write(THR, low);
        regs.write(IER, high);
        regs.write(LCR, lcr);
        regs.write(FCR, FCR_ENABLE_AND_CLEAR);
        let fifos = regs.read(IIR) & IIR_FIFOS == IIR_FIFOS;
        let rts = match direction {
            Direction::Auto => MCR_RTS,
            Direction::Rts => 0,
        };
        regs.write(MCR, MCR_DTR | rts | MCR_OUT2);
        // Clear whatever was pending before: a stale byte, a line status, a
        // modem status change.
        let _ = regs.read(LSR);
        let _ = regs.read(MSR);
        while regs.read(LSR) & LSR_DATA_READY != 0 {
            let _ = regs.read(THR);
        }
        regs.write(IER, IER_RECEIVED | IER_LINE_STATUS);
        Ok(Self {
            regs,
            direction,
            fifos,
            tx: [0; MAX_FRAME],
            tx_len: 0,
            tx_at: 0,
            sending: Sending::Idle,
            errors: Errors::default(),
        })
    }

    /// Whether the UART's FIFOs are on and work, as its IIR reports: a
    /// 16550A or later. Without them the trigger level and the timeout
    /// don't exist, and every byte interrupts on its own.
    pub fn has_fifos(&self) -> bool {
        self.fifos
    }

    pub fn errors(&self) -> Errors {
        self.errors
    }

    pub fn sending(&self) -> Sending {
        self.sending
    }

    /// Starts sending `frame`. The caller keeps RTU's 3.5-character silence
    /// before it; the bytes then go out back to back, a FIFO at a time.
    pub fn send(&mut self, frame: &[u8]) -> Result<(), SendError> {
        if self.sending != Sending::Idle {
            return Err(SendError::Busy);
        }
        if frame.len() > MAX_FRAME {
            return Err(SendError::TooLong);
        }
        self.tx[..frame.len()].copy_from_slice(frame);
        self.tx_len = frame.len();
        self.tx_at = 0;
        if self.direction == Direction::Rts {
            let mcr = self.regs.read(MCR);
            self.regs.write(MCR, mcr | MCR_RTS);
        }
        self.sending = Sending::Filling;
        self.fill();
        Ok(())
    }

    /// Services the UART's interrupt: everything it has pending, until its
    /// IIR says nothing is. Received bytes go to `received`, a batch at a
    /// time, with which carried errors and whether the FIFO's timeout
    /// raised the interrupt. Returns true once the frame being sent is all
    /// in the transmitter, so the caller can wait for [`finish`](Self::finish).
    /// A frame that fits the FIFO is all in as soon as [`send`](Self::send)
    /// returns, with no interrupt to say so: [`sending`](Self::sending) is
    /// the state to wait on.
    pub fn interrupt(&mut self, mut received: impl FnMut(&Batch)) -> bool {
        let mut drained = false;
        // A UART has four interrupt sources, and each pass clears one; a
        // stuck one can't hold the CPU here for ever.
        for _ in 0..64 {
            let iir = self.regs.read(IIR);
            if iir & IIR_NONE != 0 {
                break;
            }
            match iir & IIR_ID {
                IIR_LINE_STATUS | IIR_RECEIVED => self.drain(false, &mut received),
                IIR_TIMEOUT => self.drain(true, &mut received),
                IIR_THR_EMPTY => {
                    if self.fill() {
                        drained = true;
                    }
                }
                IIR_MODEM => {
                    let _ = self.regs.read(MSR);
                }
                _ => {
                    // Not a 16550 source: read the line status, which clears
                    // the commonest stuck one, and stop.
                    let _ = self.regs.read(LSR);
                    break;
                }
            }
        }
        drained
    }

    /// Once the frame is all in the transmitter: true when its last stop bit
    /// has left (TEMT), which in the RTS mode is when RTS is cleared and the
    /// bus released. Until then false; the caller asks again after about a
    /// character's time.
    pub fn finish(&mut self) -> bool {
        match self.sending {
            Sending::Idle => true,
            Sending::Filling => false,
            Sending::Draining => {
                if self.regs.read(LSR) & LSR_TEMT == 0 {
                    return false;
                }
                if self.direction == Direction::Rts {
                    let mcr = self.regs.read(MCR);
                    self.regs.write(MCR, mcr & !MCR_RTS);
                }
                self.sending = Sending::Idle;
                true
            }
        }
    }

    /// Puts the next bytes of the frame into the transmit FIFO, as many as
    /// it holds, and turns the transmit interrupt on until all are in.
    /// Returns true when the last byte has gone in.
    fn fill(&mut self) -> bool {
        if self.sending != Sending::Filling {
            self.set_tx_interrupt(false);
            return false;
        }
        let room = if self.fifos { TX_FIFO } else { 1 };
        let end = self.tx_len.min(self.tx_at + room);
        for &byte in &self.tx[self.tx_at..end] {
            self.regs.write(THR, byte);
        }
        self.tx_at = end;
        if self.tx_at == self.tx_len {
            self.sending = Sending::Draining;
            self.set_tx_interrupt(false);
            true
        } else {
            self.set_tx_interrupt(true);
            false
        }
    }

    fn set_tx_interrupt(&mut self, on: bool) {
        let base = IER_RECEIVED | IER_LINE_STATUS;
        self.regs
            .write(IER, if on { base | IER_THR_EMPTY } else { base });
    }

    /// Reads the receive FIFO until it's empty, a batch at a time, checking
    /// the line status before every byte: the 16550 reports a byte's
    /// parity, framing and break errors while it's at the FIFO's head, and an
    /// overrun once, after the byte that filled the FIFO.
    fn drain(&mut self, timed_out: bool, received: &mut impl FnMut(&Batch)) {
        let mut batch = Batch {
            bytes: [0; RX_FIFO],
            len: 0,
            errors: 0,
            timed_out,
        };
        // A bounded number of batches: a line streaming garbage faster than
        // this can drain still lets the interrupt return.
        for _ in 0..(MAX_FRAME / RX_FIFO + 2) * RX_FIFO {
            let lsr = self.regs.read(LSR);
            if lsr & LSR_OVERRUN != 0 {
                self.errors.overrun = self.errors.overrun.saturating_add(1);
            }
            let bad = lsr & (LSR_PARITY | LSR_FRAMING | LSR_BREAK);
            if bad & LSR_PARITY != 0 {
                self.errors.parity = self.errors.parity.saturating_add(1);
            }
            if bad & LSR_FRAMING != 0 {
                self.errors.framing = self.errors.framing.saturating_add(1);
            }
            if bad & LSR_BREAK != 0 {
                self.errors.breaks = self.errors.breaks.saturating_add(1);
            }
            if lsr & LSR_DATA_READY == 0 {
                if lsr & LSR_OVERRUN != 0 && batch.len > 0 {
                    // Lost after the last byte read: the frame is broken.
                    batch.errors |= 1 << (batch.len - 1);
                }
                break;
            }
            let byte = self.regs.read(THR);
            if bad != 0 || lsr & LSR_OVERRUN != 0 {
                batch.errors |= 1 << batch.len;
            }
            batch.bytes[batch.len] = byte;
            batch.len += 1;
            if batch.len == RX_FIFO {
                received(&batch);
                batch.len = 0;
                batch.errors = 0;
            }
        }
        if batch.len > 0 {
            received(&batch);
        }
    }
}

#[cfg(test)]
mod tests;
