//! Modbus RTU's framing (the serial line specification, section 2.5.1): the
//! server's address, the PDU, and a CRC-16 over both, low byte first. The
//! frame's end on the wire is a silence of 3.5 characters, which belongs to
//! whatever drives the UART; [`request_length`] and [`response_length`] tell
//! from a frame's first bytes how long it is, for a reader that would rather
//! count. [`line`] keeps the time, for a receiver that times the silences.

pub mod line;

use crate::{
    Error, MAX_PDU, Out, Pdu, READ_HOLDING_REGISTERS, WRITE_MULTIPLE_REGISTERS,
    WRITE_SINGLE_REGISTER,
};

/// The longest frame: the address, the longest PDU and the CRC.
pub const MAX_ADU: usize = 1 + MAX_PDU + 2;
/// The shortest: the address, a function code and the CRC.
pub const MIN_ADU: usize = 4;
/// The broadcast address, which servers act on without answering.
pub const BROADCAST: u8 = 0;

/// CRC-16/MODBUS over `bytes`: the polynomial 0xA001 (0x8005 reflected),
/// starting from 0xFFFF, as the serial line specification's section 6.2.2
/// computes it.
pub fn crc(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in bytes {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            let carry = crc & 1 != 0;
            crc >>= 1;
            if carry {
                crc ^= 0xA001;
            }
        }
    }
    crc
}

/// Encodes `pdu` for the server at `address` into `buf`, and returns the
/// frame's length.
pub fn encode(buf: &mut [u8], address: u8, pdu: &(impl Pdu + ?Sized)) -> Result<usize, Error> {
    let (first, rest) = buf.split_first_mut().ok_or(Error::NoRoom)?;
    *first = address;
    let n = 1 + pdu.encode(rest)?;
    let sum = crc(&buf[..n]);
    let mut out = Out::new(buf.get_mut(n..).ok_or(Error::NoRoom)?);
    // The CRC goes low byte first, unlike every other field.
    out.u16(sum.swap_bytes())?;
    Ok(n + 2)
}

/// Checks a whole frame's CRC, and splits it into the address and the PDU.
pub fn split(frame: &[u8]) -> Result<(u8, &[u8]), Error> {
    if frame.len() < MIN_ADU {
        return Err(Error::TooShort);
    }
    if frame.len() > MAX_ADU {
        return Err(Error::TooLong);
    }
    let (body, sent) = frame.split_at(frame.len() - 2);
    let sent = u16::from_le_bytes([sent[0], sent[1]]);
    let computed = crc(body);
    if sent != computed {
        return Err(Error::Crc { sent, computed });
    }
    Ok((body[0], &body[1..]))
}

/// How long a frame is, as far as its first bytes tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Length {
    /// The whole frame's length, its CRC included.
    Is(usize),
    /// At least this many bytes are needed to tell.
    Needs(usize),
}

/// How long a request frame is, from its first bytes.
pub fn request_length(start: &[u8]) -> Result<Length, Error> {
    let Some(&function) = start.get(1) else {
        return Ok(Length::Needs(2));
    };
    match function {
        READ_HOLDING_REGISTERS | WRITE_SINGLE_REGISTER => Ok(Length::Is(8)),
        // Address, function, address, quantity, byte count, the values, CRC.
        WRITE_MULTIPLE_REGISTERS => match start.get(6) {
            Some(&byte_count) => Ok(Length::Is(9 + usize::from(byte_count))),
            None => Ok(Length::Needs(7)),
        },
        other => Err(Error::UnknownFunction(other)),
    }
}

/// How long a response frame is, from its first bytes.
pub fn response_length(start: &[u8]) -> Result<Length, Error> {
    let Some(&function) = start.get(1) else {
        return Ok(Length::Needs(2));
    };
    match function {
        READ_HOLDING_REGISTERS => match start.get(2) {
            Some(&byte_count) => Ok(Length::Is(5 + usize::from(byte_count))),
            None => Ok(Length::Needs(3)),
        },
        WRITE_SINGLE_REGISTER | WRITE_MULTIPLE_REGISTERS => Ok(Length::Is(8)),
        f if f & 0x80 != 0 && f != 0x80 => Ok(Length::Is(5)),
        other => Err(Error::UnknownFunction(other)),
    }
}
