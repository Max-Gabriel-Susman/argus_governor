//! governor_modbus: Modbus at the byte level, with no I/O. The requests and
//! responses of function codes 03 (read holding registers), 06 (write single
//! register) and 16 (write multiple registers), exception responses, and the
//! two framings: the MBAP header of Modbus TCP ([`tcp`]) and RTU's address
//! and CRC-16 ([`rtu`]).
//!
//! It follows the Modbus Application Protocol Specification V1.1b3 and the
//! Modbus over Serial Line Specification and Implementation Guide V1.02
//! (see `docs/references.md`). It's `no_std` and needs no allocator: a
//! decoded message borrows its registers from the bytes it was decoded from,
//! and encoding writes into a buffer the caller gives. The gateway's battery
//! link uses it over a tokio TCP stream, and the node can use it as it is at
//! milestone 5.
//!
//! Malformed input is an error, never a panic: a frame that ends early or
//! runs on, counts that disagree, a quantity over the specification's limits
//! (125 registers to read, 123 to write), a bad CRC, an MBAP header that
//! isn't Modbus, an unknown function code. A server answers a request it
//! can't decode with the exception [`Error::exception`] gives, as the
//! specification's request checks do.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod pdu;
pub mod rtu;
pub mod tcp;

pub use pdu::{
    Exception, ExceptionCode, MAX_PDU, MAX_READ, MAX_WRITE, Pdu, READ_HOLDING_REGISTERS, Registers,
    Request, Response, WRITE_MULTIPLE_REGISTERS, WRITE_SINGLE_REGISTER,
};

use core::fmt;

/// Why bytes couldn't be decoded, or a message couldn't be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The bytes end before the message does.
    TooShort,
    /// Bytes follow the end of the message.
    TooLong,
    /// A function code this crate doesn't know.
    UnknownFunction(u8),
    /// A quantity of registers outside what its function code allows: 1 to
    /// 125 to read, 1 to 123 to write.
    Quantity(u16),
    /// A byte count that disagrees with the quantity, or with the bytes that
    /// follow it.
    ByteCount(u8),
    /// A start address and quantity that run past register 65535.
    PastTheEnd { address: u16, quantity: u16 },
    /// An exception response for a function code that is itself one.
    ExceptionOfException(u8),
    /// An MBAP header whose protocol identifier isn't 0, Modbus's.
    Protocol(u16),
    /// An MBAP length outside 2 to 254, or that disagrees with the bytes.
    Length(u16),
    /// An RTU frame whose CRC isn't the one its bytes give.
    Crc { sent: u16, computed: u16 },
    /// The buffer to encode into is too small.
    NoRoom,
    /// A response that doesn't answer the request it came for.
    Mismatch,
}

impl Error {
    /// The exception a server answers a request it can't decode with, as
    /// the specification's checks have it: an unknown function code is an
    /// illegal function, an address past the end an illegal data address,
    /// and a wrong quantity or count an illegal data value. None for a frame
    /// so broken there is nothing to answer (its framing, its CRC), which a
    /// server drops, as the serial line specification says.
    pub fn exception(self) -> Option<ExceptionCode> {
        match self {
            Self::UnknownFunction(_) => Some(ExceptionCode::IllegalFunction),
            Self::PastTheEnd { .. } => Some(ExceptionCode::IllegalDataAddress),
            Self::Quantity(_) | Self::ByteCount(_) | Self::TooShort | Self::TooLong => {
                Some(ExceptionCode::IllegalDataValue)
            }
            Self::ExceptionOfException(_)
            | Self::Protocol(_)
            | Self::Length(_)
            | Self::Crc { .. }
            | Self::NoRoom
            | Self::Mismatch => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => write!(f, "the message ends early"),
            Self::TooLong => write!(f, "bytes follow the end of the message"),
            Self::UnknownFunction(code) => write!(f, "unknown function code {code}"),
            Self::Quantity(q) => write!(f, "a quantity of {q} registers is out of range"),
            Self::ByteCount(n) => write!(f, "a byte count of {n} disagrees with the message"),
            Self::PastTheEnd { address, quantity } => {
                write!(
                    f,
                    "{quantity} registers from {address} run past register 65535"
                )
            }
            Self::ExceptionOfException(code) => {
                write!(
                    f,
                    "an exception for function code {code}, itself an exception"
                )
            }
            Self::Protocol(p) => write!(f, "protocol identifier {p}, not Modbus's 0"),
            Self::Length(n) => write!(f, "an MBAP length of {n} is wrong"),
            Self::Crc { sent, computed } => {
                write!(f, "CRC {sent:#06x} sent, {computed:#06x} computed")
            }
            Self::NoRoom => write!(f, "no room for the message in the buffer"),
            Self::Mismatch => write!(f, "the response doesn't answer the request"),
        }
    }
}

/// Writes big-endian fields into a buffer, refusing to run past its end.
pub(crate) struct Out<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl<'a> Out<'a> {
    pub(crate) fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, at: 0 }
    }

    pub(crate) fn u8(&mut self, byte: u8) -> Result<(), Error> {
        let slot = self.buf.get_mut(self.at).ok_or(Error::NoRoom)?;
        *slot = byte;
        self.at += 1;
        Ok(())
    }

    pub(crate) fn u16(&mut self, word: u16) -> Result<(), Error> {
        let [high, low] = word.to_be_bytes();
        self.u8(high)?;
        self.u8(low)
    }

    pub(crate) fn len(&self) -> usize {
        self.at
    }
}

#[cfg(test)]
mod tests;
