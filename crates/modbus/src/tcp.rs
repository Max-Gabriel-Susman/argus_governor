//! Modbus TCP's framing: the MBAP header before the PDU (the application
//! protocol specification, section 4.1, and its TCP/IP implementation
//! guide). Seven bytes: the transaction identifier, which a server copies
//! into its response; the protocol identifier, 0 for Modbus; the length of
//! what follows (the unit identifier and the PDU); and the unit identifier.

use crate::{Error, MAX_PDU, Out, Pdu, Request, Response};

/// The MBAP header's length.
pub const HEADER: usize = 7;
/// The longest frame: the header and the longest PDU.
pub const MAX_ADU: usize = HEADER + MAX_PDU;

/// What the MBAP header says about a frame, beside its PDU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub transaction: u16,
    pub unit: u8,
}

/// Reads a header, and returns it with how many PDU bytes follow it, 1 to
/// 253. A stream reader reads the seven bytes, this, then the PDU.
pub fn header(bytes: &[u8; HEADER]) -> Result<(Header, usize), Error> {
    let word = |i: usize| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
    let protocol = word(2);
    if protocol != 0 {
        return Err(Error::Protocol(protocol));
    }
    let length = word(4);
    // The unit identifier and at least a function code, and no more than
    // the longest PDU.
    if !(2..=(MAX_PDU as u16 + 1)).contains(&length) {
        return Err(Error::Length(length));
    }
    let header = Header {
        transaction: word(0),
        unit: bytes[6],
    };
    Ok((header, usize::from(length) - 1))
}

/// Splits a whole frame into its header and PDU. The header's length must
/// match the bytes.
pub fn split(frame: &[u8]) -> Result<(Header, &[u8]), Error> {
    let (head, pdu) = frame.split_first_chunk::<HEADER>().ok_or(Error::TooShort)?;
    let (header, n) = header(head)?;
    if pdu.len() != n {
        return Err(Error::Length(
            (pdu.len() + 1).min(usize::from(u16::MAX)) as u16
        ));
    }
    Ok((header, pdu))
}

/// Decodes a whole frame holding a request.
pub fn decode_request(frame: &[u8]) -> Result<(Header, Request<'_>), Error> {
    let (header, pdu) = split(frame)?;
    Ok((header, Request::decode(pdu)?))
}

/// Decodes a whole frame holding a response.
pub fn decode_response(frame: &[u8]) -> Result<(Header, Response<'_>), Error> {
    let (header, pdu) = split(frame)?;
    Ok((header, Response::decode(pdu)?))
}

/// Encodes `pdu` behind its header into `buf`, and returns the frame's
/// length.
pub fn encode(buf: &mut [u8], header: Header, pdu: &(impl Pdu + ?Sized)) -> Result<usize, Error> {
    let (head, rest) = buf.split_at_mut_checked(HEADER).ok_or(Error::NoRoom)?;
    let n = pdu.encode(rest)?;
    let mut out = Out::new(head);
    out.u16(header.transaction)?;
    out.u16(0)?;
    out.u16(n as u16 + 1)?;
    out.u8(header.unit)?;
    Ok(HEADER + n)
}
