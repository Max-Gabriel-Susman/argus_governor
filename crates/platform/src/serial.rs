//! Serial output behind one small trait, from `governor_uart`.
//!
//! Everything that prints over serial goes through [`SerialPort`], so the
//! backend can change without touching the code that prints:
//!
//! - [`uart16550::Uart16550`]: a 16550 UART driven directly, with or without
//!   boot services. Its registers come through a [`uart16550::Registers`]
//!   implementation, so far I/O ports, as on the box's COM ports
//!   ([`uart16550::PortIo`]).
//! - The loader's `FirmwareSerial`: the firmware's Serial I/O protocol, only
//!   valid while boot services are running.

pub mod uart16550;

pub use governor_uart::{SerialPort, SerialWriter};
