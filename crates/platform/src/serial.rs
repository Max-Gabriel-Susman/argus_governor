//! Serial output behind one small trait.
//!
//! Everything that prints over serial goes through [`SerialPort`], so the
//! backend can change without touching the code that prints:
//!
//! - [`uart16550::Uart16550`]: a 16550 UART driven directly, with or without
//!   boot services. Its registers come through a [`uart16550::Registers`]
//!   implementation, so far I/O ports, as on the box's COM ports.
//! - The loader's `FirmwareSerial`: the firmware's Serial I/O protocol, only
//!   valid while boot services are running.

pub mod uart16550;

use core::fmt;

/// A byte sink that ends at a UART.
pub trait SerialPort {
    /// Sends `bytes` exactly as given, blocking until every byte is accepted.
    fn write_bytes(&mut self, bytes: &[u8]);
}

/// Lets `write!` and `writeln!` target any [`SerialPort`].
///
/// Serial terminals need `\r\n` to start a new line, so each `\n` goes out as
/// `\r\n`. [`SerialPort::write_bytes`] itself stays raw, which keeps it usable
/// for binary framing later.
pub struct SerialWriter<'a, P: SerialPort + ?Sized>(pub &'a mut P);

impl<P: SerialPort + ?Sized> fmt::Write for SerialWriter<'_, P> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for (i, line) in s.split('\n').enumerate() {
            if i > 0 {
                self.0.write_bytes(b"\r\n");
            }
            if !line.is_empty() {
                self.0.write_bytes(line.as_bytes());
            }
        }
        Ok(())
    }
}
