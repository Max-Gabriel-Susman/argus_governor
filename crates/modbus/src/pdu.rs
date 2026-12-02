//! The protocol data unit: a function code and its data, the same in every
//! framing (the application protocol specification, sections 4 and 6).

use core::fmt;

use crate::{Error, Out};

/// Function code 03: read a block of holding registers.
pub const READ_HOLDING_REGISTERS: u8 = 0x03;
/// Function code 06: write one holding register.
pub const WRITE_SINGLE_REGISTER: u8 = 0x06;
/// Function code 16: write a block of holding registers.
pub const WRITE_MULTIPLE_REGISTERS: u8 = 0x10;

/// The most registers one read may ask for (0x7D).
pub const MAX_READ: u16 = 125;
/// The most registers one write may carry (0x7B).
pub const MAX_WRITE: u16 = 123;
/// The longest PDU: 256 bytes on a serial line, less the address and the
/// CRC.
pub const MAX_PDU: usize = 253;

/// The bit an exception response sets in the function code it answers.
const EXCEPTION: u8 = 0x80;

/// A block of registers: either words to encode, or the big-endian bytes of
/// a decoded message, borrowed from it.
#[derive(Clone, Copy, Debug)]
pub enum Registers<'a> {
    Words(&'a [u16]),
    /// An even number of bytes, two to a register, high byte first.
    Bytes(&'a [u8]),
}

impl<'a> Registers<'a> {
    pub fn len(&self) -> usize {
        match self {
            Self::Words(words) => words.len(),
            Self::Bytes(bytes) => bytes.len() / 2,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> Option<u16> {
        match self {
            Self::Words(words) => words.get(i).copied(),
            Self::Bytes(bytes) => {
                let pair = bytes.get(2 * i..2 * i + 2)?;
                Some(u16::from_be_bytes([pair[0], pair[1]]))
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = u16> + '_ {
        (0..self.len()).filter_map(|i| self.get(i))
    }

    /// Copies the registers into `out`, which must be as long, and returns
    /// it.
    pub fn copy_to<'b>(&self, out: &'b mut [u16]) -> Result<&'b [u16], Error> {
        if out.len() != self.len() {
            return Err(Error::NoRoom);
        }
        for (slot, word) in out.iter_mut().zip(self.iter()) {
            *slot = word;
        }
        Ok(out)
    }

    fn put(&self, out: &mut Out<'_>) -> Result<(), Error> {
        for word in self.iter() {
            out.u16(word)?;
        }
        Ok(())
    }
}

impl PartialEq for Registers<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for Registers<'_> {}

/// A request, from a client to a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    /// Function code 03: `quantity` registers from `address`, 1 to 125.
    ReadHoldingRegisters { address: u16, quantity: u16 },
    /// Function code 06.
    WriteSingleRegister { address: u16, value: u16 },
    /// Function code 16: `values` from `address`, 1 to 123 of them.
    WriteMultipleRegisters { address: u16, values: Registers<'a> },
}

/// The exception codes of the application protocol specification, section
/// 7. A code it doesn't list is kept as it came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceptionCode {
    IllegalFunction,
    IllegalDataAddress,
    IllegalDataValue,
    ServerDeviceFailure,
    Acknowledge,
    ServerDeviceBusy,
    MemoryParityError,
    GatewayPathUnavailable,
    GatewayTargetFailedToRespond,
    Other(u8),
}

impl ExceptionCode {
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0x01 => Self::IllegalFunction,
            0x02 => Self::IllegalDataAddress,
            0x03 => Self::IllegalDataValue,
            0x04 => Self::ServerDeviceFailure,
            0x05 => Self::Acknowledge,
            0x06 => Self::ServerDeviceBusy,
            0x08 => Self::MemoryParityError,
            0x0A => Self::GatewayPathUnavailable,
            0x0B => Self::GatewayTargetFailedToRespond,
            other => Self::Other(other),
        }
    }

    pub fn byte(self) -> u8 {
        match self {
            Self::IllegalFunction => 0x01,
            Self::IllegalDataAddress => 0x02,
            Self::IllegalDataValue => 0x03,
            Self::ServerDeviceFailure => 0x04,
            Self::Acknowledge => 0x05,
            Self::ServerDeviceBusy => 0x06,
            Self::MemoryParityError => 0x08,
            Self::GatewayPathUnavailable => 0x0A,
            Self::GatewayTargetFailedToRespond => 0x0B,
            Self::Other(byte) => byte,
        }
    }
}

impl fmt::Display for ExceptionCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IllegalFunction => write!(f, "illegal function"),
            Self::IllegalDataAddress => write!(f, "illegal data address"),
            Self::IllegalDataValue => write!(f, "illegal data value"),
            Self::ServerDeviceFailure => write!(f, "server device failure"),
            Self::Acknowledge => write!(f, "acknowledge"),
            Self::ServerDeviceBusy => write!(f, "server device busy"),
            Self::MemoryParityError => write!(f, "memory parity error"),
            Self::GatewayPathUnavailable => write!(f, "gateway path unavailable"),
            Self::GatewayTargetFailedToRespond => {
                write!(f, "gateway target device failed to respond")
            }
            Self::Other(byte) => write!(f, "exception code {byte}"),
        }
    }
}

/// An exception response: the function code it answers (without the
/// exception bit) and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exception {
    pub function: u8,
    pub code: ExceptionCode,
}

/// A response, from a server to a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    /// Function code 03: the registers read.
    ReadHoldingRegisters {
        values: Registers<'a>,
    },
    /// Function code 06: the request, echoed.
    WriteSingleRegister {
        address: u16,
        value: u16,
    },
    /// Function code 16: where the write started and how many it wrote.
    WriteMultipleRegisters {
        address: u16,
        quantity: u16,
    },
    Exception(Exception),
}

/// A message that can be encoded as a PDU.
pub trait Pdu {
    /// Writes the PDU into `out`, and returns how many bytes it took.
    fn encode(&self, out: &mut [u8]) -> Result<usize, Error>;
}

/// Reads big-endian fields from a PDU.
struct In<'a> {
    bytes: &'a [u8],
}

impl<'a> In<'a> {
    fn u8(&mut self) -> Result<u8, Error> {
        let (&first, rest) = self.bytes.split_first().ok_or(Error::TooShort)?;
        self.bytes = rest;
        Ok(first)
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes([self.u8()?, self.u8()?]))
    }

    /// The rest, which must be `n` bytes exactly.
    fn rest(&mut self, n: usize) -> Result<&'a [u8], Error> {
        match self.bytes.len() {
            len if len < n => Err(Error::TooShort),
            len if len > n => Err(Error::TooLong),
            _ => Ok(core::mem::take(&mut self.bytes)),
        }
    }

    fn end(&mut self) -> Result<(), Error> {
        self.rest(0).map(|_| ())
    }
}

/// `quantity` registers from `address` stay within the 65536 registers.
fn within(address: u16, quantity: u16) -> Result<(), Error> {
    if u32::from(address) + u32::from(quantity) > 0x1_0000 {
        return Err(Error::PastTheEnd { address, quantity });
    }
    Ok(())
}

fn quantity(q: u16, max: u16) -> Result<(), Error> {
    if !(1..=max).contains(&q) {
        return Err(Error::Quantity(q));
    }
    Ok(())
}

/// A count of registers that fit the limits, as a u16.
fn count(len: usize, max: u16) -> Result<u16, Error> {
    let q = u16::try_from(len).map_err(|_| Error::Quantity(u16::MAX))?;
    quantity(q, max)?;
    Ok(q)
}

impl<'a> Request<'a> {
    pub fn function(&self) -> u8 {
        match self {
            Self::ReadHoldingRegisters { .. } => READ_HOLDING_REGISTERS,
            Self::WriteSingleRegister { .. } => WRITE_SINGLE_REGISTER,
            Self::WriteMultipleRegisters { .. } => WRITE_MULTIPLE_REGISTERS,
        }
    }

    /// The first register the request reads or writes.
    pub fn address(&self) -> u16 {
        match *self {
            Self::ReadHoldingRegisters { address, .. }
            | Self::WriteSingleRegister { address, .. }
            | Self::WriteMultipleRegisters { address, .. } => address,
        }
    }

    /// Decodes a request PDU, which must be all of `pdu`. The checks are the
    /// specification's, in its order: the function code, then the quantity
    /// (and for function code 16 the byte count), then the addresses.
    pub fn decode(pdu: &'a [u8]) -> Result<Self, Error> {
        let mut input = In { bytes: pdu };
        let function = input.u8()?;
        match function {
            READ_HOLDING_REGISTERS => {
                let address = input.u16()?;
                let q = input.u16()?;
                input.end()?;
                quantity(q, MAX_READ)?;
                within(address, q)?;
                Ok(Self::ReadHoldingRegisters {
                    address,
                    quantity: q,
                })
            }
            WRITE_SINGLE_REGISTER => {
                let address = input.u16()?;
                let value = input.u16()?;
                input.end()?;
                Ok(Self::WriteSingleRegister { address, value })
            }
            WRITE_MULTIPLE_REGISTERS => {
                let address = input.u16()?;
                let q = input.u16()?;
                let byte_count = input.u8()?;
                quantity(q, MAX_WRITE)?;
                if usize::from(byte_count) != 2 * usize::from(q) {
                    return Err(Error::ByteCount(byte_count));
                }
                let bytes = input.rest(usize::from(byte_count))?;
                within(address, q)?;
                Ok(Self::WriteMultipleRegisters {
                    address,
                    values: Registers::Bytes(bytes),
                })
            }
            other => Err(Error::UnknownFunction(other)),
        }
    }
}

impl Pdu for Request<'_> {
    fn encode(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let mut out = Out::new(buf);
        out.u8(self.function())?;
        match *self {
            Self::ReadHoldingRegisters {
                address,
                quantity: q,
            } => {
                quantity(q, MAX_READ)?;
                within(address, q)?;
                out.u16(address)?;
                out.u16(q)?;
            }
            Self::WriteSingleRegister { address, value } => {
                out.u16(address)?;
                out.u16(value)?;
            }
            Self::WriteMultipleRegisters { address, values } => {
                let q = count(values.len(), MAX_WRITE)?;
                within(address, q)?;
                out.u16(address)?;
                out.u16(q)?;
                out.u8((2 * q) as u8)?;
                values.put(&mut out)?;
            }
        }
        Ok(out.len())
    }
}

impl<'a> Response<'a> {
    /// The function code the response answers, without the exception bit.
    pub fn function(&self) -> u8 {
        match self {
            Self::ReadHoldingRegisters { .. } => READ_HOLDING_REGISTERS,
            Self::WriteSingleRegister { .. } => WRITE_SINGLE_REGISTER,
            Self::WriteMultipleRegisters { .. } => WRITE_MULTIPLE_REGISTERS,
            Self::Exception(e) => e.function,
        }
    }

    /// Decodes a response PDU, which must be all of `pdu`. An exception
    /// response may answer any function code; any other response must be
    /// one this crate knows.
    pub fn decode(pdu: &'a [u8]) -> Result<Self, Error> {
        let mut input = In { bytes: pdu };
        let function = input.u8()?;
        match function {
            READ_HOLDING_REGISTERS => {
                let byte_count = input.u8()?;
                if byte_count % 2 != 0 || byte_count == 0 || u16::from(byte_count) > 2 * MAX_READ {
                    return Err(Error::ByteCount(byte_count));
                }
                let bytes = input.rest(usize::from(byte_count))?;
                Ok(Self::ReadHoldingRegisters {
                    values: Registers::Bytes(bytes),
                })
            }
            WRITE_SINGLE_REGISTER => {
                let address = input.u16()?;
                let value = input.u16()?;
                input.end()?;
                Ok(Self::WriteSingleRegister { address, value })
            }
            WRITE_MULTIPLE_REGISTERS => {
                let address = input.u16()?;
                let q = input.u16()?;
                input.end()?;
                quantity(q, MAX_WRITE)?;
                within(address, q)?;
                Ok(Self::WriteMultipleRegisters {
                    address,
                    quantity: q,
                })
            }
            f if f & EXCEPTION != 0 => {
                let code = input.u8()?;
                input.end()?;
                let answered = f & !EXCEPTION;
                if answered == 0 {
                    return Err(Error::UnknownFunction(f));
                }
                Ok(Self::Exception(Exception {
                    function: answered,
                    code: ExceptionCode::from_byte(code),
                }))
            }
            other => Err(Error::UnknownFunction(other)),
        }
    }

    /// Whether this answers `request`: the same function code, and for a
    /// read as many registers as it asked for, for a write the same address
    /// and quantity (or value), echoed. An exception answers any request
    /// with its function code.
    pub fn answers(&self, request: &Request<'_>) -> Result<(), Error> {
        let fits = match (*self, *request) {
            (Self::Exception(e), r) => e.function == r.function(),
            (
                Self::ReadHoldingRegisters { values },
                Request::ReadHoldingRegisters { quantity, .. },
            ) => values.len() == usize::from(quantity),
            (
                Self::WriteSingleRegister { address, value },
                Request::WriteSingleRegister {
                    address: asked,
                    value: sent,
                },
            ) => address == asked && value == sent,
            (
                Self::WriteMultipleRegisters { address, quantity },
                Request::WriteMultipleRegisters {
                    address: asked,
                    values,
                },
            ) => address == asked && usize::from(quantity) == values.len(),
            _ => false,
        };
        if fits { Ok(()) } else { Err(Error::Mismatch) }
    }
}

impl Pdu for Response<'_> {
    fn encode(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let mut out = Out::new(buf);
        match *self {
            Self::ReadHoldingRegisters { values } => {
                let q = count(values.len(), MAX_READ)?;
                out.u8(READ_HOLDING_REGISTERS)?;
                out.u8((2 * q) as u8)?;
                values.put(&mut out)?;
            }
            Self::WriteSingleRegister { address, value } => {
                out.u8(WRITE_SINGLE_REGISTER)?;
                out.u16(address)?;
                out.u16(value)?;
            }
            Self::WriteMultipleRegisters {
                address,
                quantity: q,
            } => {
                quantity(q, MAX_WRITE)?;
                within(address, q)?;
                out.u8(WRITE_MULTIPLE_REGISTERS)?;
                out.u16(address)?;
                out.u16(q)?;
            }
            Self::Exception(Exception { function, code }) => {
                if function & EXCEPTION != 0 || function == 0 {
                    return Err(Error::ExceptionOfException(function));
                }
                out.u8(function | EXCEPTION)?;
                out.u8(code.byte())?;
            }
        }
        Ok(out.len())
    }
}
