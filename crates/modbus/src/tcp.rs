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

/// Gathers the frames of a TCP stream, which arrive in pieces of any size:
/// a header split across two reads, or two frames in one. Feed it what the
/// stream gives with [`Stream::push`], and take each whole frame with
/// [`Stream::frame`] until it has none.
///
/// A header that fails [`header`] leaves no way to find where the next
/// frame starts, so the stream is spoiled: `frame` keeps returning the
/// error, and the connection has to be closed and made again, with a fresh
/// `Stream`.
pub struct Stream {
    buf: [u8; MAX_ADU],
    len: usize,
    /// The frame `frame` last returned, still at the front of `buf`.
    taken: usize,
    spoiled: Option<Error>,
}

impl Default for Stream {
    fn default() -> Self {
        Self::new()
    }
}

impl Stream {
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_ADU],
            len: 0,
            taken: 0,
            spoiled: None,
        }
    }

    /// Takes as many of `bytes` as fit before the end of the frame being
    /// gathered, and returns how many. Call it again with the rest after
    /// taking the frame. Takes nothing once the stream is spoiled.
    pub fn push(&mut self, bytes: &[u8]) -> usize {
        self.drop_taken();
        if self.spoiled.is_some() {
            return 0;
        }
        let want = match self.wanted() {
            Ok(n) => n,
            Err(e) => {
                self.spoiled = Some(e);
                return 0;
            }
        };
        let n = want.saturating_sub(self.len).min(bytes.len());
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        n
    }

    /// The next whole frame, its header and PDU, if one has arrived; or the
    /// header that spoiled the stream.
    pub fn frame(&mut self) -> Option<Result<(Header, &[u8]), Error>> {
        self.drop_taken();
        if let Some(e) = self.spoiled {
            return Some(Err(e));
        }
        let want = match self.wanted() {
            Ok(n) => n,
            Err(e) => {
                self.spoiled = Some(e);
                return Some(Err(e));
            }
        };
        if self.len < want {
            return None;
        }
        self.taken = want;
        Some(split(&self.buf[..want]))
    }

    /// How many bytes the frame being gathered has in all: the header's
    /// seven until they're in, then the header and its PDU.
    fn wanted(&self) -> Result<usize, Error> {
        match self.buf[..self.len].first_chunk::<HEADER>() {
            None => Ok(HEADER),
            Some(head) => header(head).map(|(_, n)| HEADER + n),
        }
    }

    fn drop_taken(&mut self) {
        if self.taken > 0 {
            self.buf.copy_within(self.taken..self.len, 0);
            self.len -= self.taken;
            self.taken = 0;
        }
    }
}
