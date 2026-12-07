//! The data link layer: frames, their CRCs, and the secondary station's
//! rules, which are all an outstation needs, since it sends its own data
//! without asking for link confirmations.
//!
//! A frame is a ten-octet header (the start octets 0x05 0x64, a length, a
//! control octet, the destination and source addresses, low byte first, and
//! the header's CRC) followed by up to 250 octets of user data in blocks of
//! 16, each block followed by its own CRC. The length counts the octets
//! after it, CRCs left out: the control octet, the two addresses and the
//! user data, so 5 to 255.

use crate::crc;

#[cfg(test)]
mod tests;

/// The two octets every frame starts with.
pub const START: [u8; 2] = [0x05, 0x64];
/// The most user data one frame carries.
pub const MAX_USER_DATA: usize = 250;
/// User data comes in blocks of this many octets, each followed by a CRC.
pub const BLOCK: usize = 16;
/// A header's octets, its CRC included.
pub const HEADER: usize = 10;
/// The longest frame: a header and 250 octets of user data in 16 blocks.
pub const MAX_FRAME: usize = frame_len(MAX_USER_DATA);

/// The octets a frame carrying `user_data` octets takes, CRCs included.
pub const fn frame_len(user_data: usize) -> usize {
    HEADER + user_data + 2 * user_data.div_ceil(BLOCK)
}

/// The function codes of frames from a primary station: here, the master.
pub mod primary {
    pub const RESET_LINK_STATES: u8 = 0x0;
    pub const TEST_LINK_STATES: u8 = 0x2;
    pub const CONFIRMED_USER_DATA: u8 = 0x3;
    pub const UNCONFIRMED_USER_DATA: u8 = 0x4;
    pub const REQUEST_LINK_STATUS: u8 = 0x9;
}

/// The function codes of frames from a secondary station: the answers.
pub mod secondary {
    pub const ACK: u8 = 0x0;
    pub const NACK: u8 = 0x1;
    pub const LINK_STATUS: u8 = 0xB;
    pub const NOT_SUPPORTED: u8 = 0xF;
}

/// The first of the reserved addresses, which a frame may not be sent to.
const RESERVED_FIRST: u16 = 0xFFF0;
/// The broadcast addresses: don't confirm, shall confirm, optional confirm.
/// Which of the three makes no difference here, since the application layer
/// answers no broadcast and only reports one in its next response.
const BROADCAST_FIRST: u16 = 0xFFFD;

/// Whether a frame may be addressed to `address`: not one of the reserved
/// addresses 0xFFF0 to 0xFFFC.
pub fn valid_destination(address: u16) -> bool {
    !(RESERVED_FIRST..BROADCAST_FIRST).contains(&address)
}

/// Whether `address` is one of the three broadcast addresses.
pub fn is_broadcast(address: u16) -> bool {
    address >= BROADCAST_FIRST
}

/// The control octet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Control {
    /// Set on frames from the master, clear on frames from an outstation.
    pub dir: bool,
    /// Set on frames from a primary station, clear on its answers.
    pub prm: bool,
    /// The frame count bit, on primary frames. Always clear on secondary
    /// frames, where its bit is reserved.
    pub fcb: bool,
    /// On primary frames, whether the frame count bit is in use (FCV). On
    /// secondary frames the same bit is DFC, which says the secondary can't
    /// take more data; this outstation never sets it.
    pub fcv: bool,
    /// The function code, 0 to 15.
    pub function: u8,
}

impl Control {
    pub fn to_byte(self) -> u8 {
        u8::from(self.dir) << 7
            | u8::from(self.prm) << 6
            | u8::from(self.fcb) << 5
            | u8::from(self.fcv) << 4
            | (self.function & 0x0F)
    }

    pub fn from_byte(b: u8) -> Self {
        Self {
            dir: b & 0x80 != 0,
            prm: b & 0x40 != 0,
            fcb: b & 0x20 != 0,
            fcv: b & 0x10 != 0,
            function: b & 0x0F,
        }
    }
}

/// A frame's header without its start octets, length and CRC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub control: Control,
    pub destination: u16,
    pub source: u16,
}

/// Why a frame couldn't be encoded or was thrown away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The header's CRC doesn't match its octets.
    HeaderCrc,
    /// A length under 5, which can't hold the control octet and addresses.
    Length(u8),
    /// A block of user data whose CRC doesn't match its octets. The whole
    /// frame is thrown away.
    BodyCrc,
    /// More than 250 octets of user data, or a buffer too small to encode
    /// into.
    TooLong,
}

/// Encodes a frame carrying `user_data` into `out`, and returns its length.
pub fn encode(header: Header, user_data: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if user_data.len() > MAX_USER_DATA {
        return Err(Error::TooLong);
    }
    let n = frame_len(user_data.len());
    let out = out.get_mut(..n).ok_or(Error::TooLong)?;
    out[..2].copy_from_slice(&START);
    // At most 250 + 5, so it fits.
    out[2] = (user_data.len() + 5) as u8;
    out[3] = header.control.to_byte();
    out[4..6].copy_from_slice(&header.destination.to_le_bytes());
    out[6..8].copy_from_slice(&header.source.to_le_bytes());
    let header_crc = crc::crc(&out[..8]);
    out[8..10].copy_from_slice(&header_crc.to_le_bytes());
    let mut at = HEADER;
    for block in user_data.chunks(BLOCK) {
        out[at..at + block.len()].copy_from_slice(block);
        let block_crc = crc::crc(block);
        at += block.len();
        out[at..at + 2].copy_from_slice(&block_crc.to_le_bytes());
        at += 2;
    }
    debug_assert_eq!(at, n);
    Ok(n)
}

/// Reads frames out of a stream of octets, one octet at a time, so it works
/// the same over TCP and a serial line. It finds the start octets anywhere,
/// and after a header that fails its checks it looks for them again from the
/// octet after the failed start, so one corrupt octet loses one frame at
/// most.
pub struct Parser {
    buf: [u8; MAX_FRAME],
    /// The octets of the frame being read, from its start octets.
    len: usize,
    /// The frame's whole length once its header has been checked, 0 before.
    need: usize,
    data: [u8; MAX_USER_DATA],
    data_len: usize,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_FRAME],
            len: 0,
            need: 0,
            data: [0; MAX_USER_DATA],
            data_len: 0,
        }
    }

    /// Takes the next octet. Returns a frame's header when the octet ends a
    /// frame whose CRCs all match ([`Parser::user_data`] then has its user
    /// data until the next call), an error when it ends a frame that's thrown
    /// away, and None otherwise.
    pub fn push(&mut self, byte: u8) -> Option<Result<Header, Error>> {
        match self.len {
            0 => {
                if byte == START[0] {
                    self.buf[0] = byte;
                    self.len = 1;
                }
                None
            }
            1 => {
                if byte == START[1] {
                    self.buf[1] = byte;
                    self.len = 2;
                } else if byte != START[0] {
                    self.len = 0;
                }
                None
            }
            _ => {
                self.buf[self.len] = byte;
                self.len += 1;
                if self.need == 0 {
                    if self.len < HEADER {
                        return None;
                    }
                    return self.end_of_header();
                }
                if self.len < self.need {
                    return None;
                }
                Some(self.end_of_frame())
            }
        }
    }

    /// The user data of the frame [`Parser::push`] last returned.
    pub fn user_data(&self) -> &[u8] {
        &self.data[..self.data_len]
    }

    fn end_of_header(&mut self) -> Option<Result<Header, Error>> {
        let length = self.buf[2];
        let error = if !crc::check(&self.buf[..HEADER]) {
            Some(Error::HeaderCrc)
        } else if length < 5 {
            Some(Error::Length(length))
        } else {
            None
        };
        if let Some(error) = error {
            // Look for a start in the octets after the failed one. Nine
            // octets can't hold a whole header, so this returns nothing.
            let mut rest = [0u8; HEADER - 1];
            rest.copy_from_slice(&self.buf[1..HEADER]);
            self.len = 0;
            for b in rest {
                let none = self.push(b);
                debug_assert!(none.is_none());
            }
            return Some(Err(error));
        }
        self.need = frame_len(usize::from(length) - 5);
        if self.need == HEADER {
            return Some(self.end_of_frame());
        }
        None
    }

    fn end_of_frame(&mut self) -> Result<Header, Error> {
        let frame = &self.buf[..self.need];
        self.len = 0;
        self.need = 0;
        self.data_len = 0;
        for block in frame[HEADER..].chunks(BLOCK + 2) {
            if !crc::check(block) {
                self.data_len = 0;
                return Err(Error::BodyCrc);
            }
            let data = &block[..block.len() - 2];
            self.data[self.data_len..self.data_len + data.len()].copy_from_slice(data);
            self.data_len += data.len();
        }
        Ok(Header {
            control: Control::from_byte(frame[3]),
            destination: u16::from_le_bytes([frame[4], frame[5]]),
            source: u16::from_le_bytes([frame[6], frame[7]]),
        })
    }
}

/// What the secondary station's rules make of one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Received {
    /// The frame to answer with, a secondary frame with no user data.
    pub reply: Option<Header>,
    /// Whether the frame's user data goes up to the transport layer, and
    /// whether it came to a broadcast address.
    pub deliver: Option<Delivery>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Sent to this outstation's own address.
    Addressed,
    /// Sent to a broadcast address.
    Broadcast,
}

/// The secondary station's rules, for an outstation at one address talking
/// to one master.
///
/// - Frames from an outstation (DIR clear), to another address, from
///   another master, or with FCV wrong for their function are ignored.
/// - RESET_LINK_STATES is acknowledged and resets the expected frame count
///   bit to 1.
/// - TEST_LINK_STATES and CONFIRMED_USER_DATA are ignored until the link
///   has been reset. After that, a frame with the expected frame count bit is
///   acknowledged and toggles it; a frame with the other bit is a repeat of
///   the last, acknowledged again without toggling, and its user data isn't
///   delivered a second time.
/// - UNCONFIRMED_USER_DATA is delivered without an answer, reset or not.
/// - REQUEST_LINK_STATUS is answered with LINK_STATUS.
/// - Any other primary function is answered with NOT_SUPPORTED.
/// - To a broadcast address, only user data is taken, and nothing is
///   answered.
/// - Secondary frames are ignored: this outstation sends its own data
///   unconfirmed, so it never waits for one.
pub struct Secondary {
    pub address: u16,
    pub master: u16,
    reset: bool,
    expected_fcb: bool,
}

impl Secondary {
    pub fn new(address: u16, master: u16) -> Self {
        Self {
            address,
            master,
            reset: false,
            expected_fcb: true,
        }
    }

    /// Whether the master has reset the link since the start.
    pub fn is_reset(&self) -> bool {
        self.reset
    }

    /// The header of a frame carrying the outstation's own user data to the
    /// master, sent without asking for a confirmation.
    pub fn data_header(&self) -> Header {
        Header {
            control: Control {
                dir: false,
                prm: true,
                fcb: false,
                fcv: false,
                function: primary::UNCONFIRMED_USER_DATA,
            },
            destination: self.master,
            source: self.address,
        }
    }

    fn answer(&self, function: u8) -> Header {
        Header {
            control: Control {
                dir: false,
                prm: false,
                fcb: false,
                fcv: false,
                function,
            },
            destination: self.master,
            source: self.address,
        }
    }

    /// Applies the rules to a frame the parser returned.
    pub fn on_frame(&mut self, header: &Header) -> Received {
        let c = header.control;
        let broadcast = is_broadcast(header.destination);
        if !c.dir || !c.prm || header.source != self.master {
            return Received::default();
        }
        if header.destination != self.address && !broadcast {
            return Received::default();
        }
        let fcv_expected = match c.function {
            primary::TEST_LINK_STATES | primary::CONFIRMED_USER_DATA => Some(true),
            primary::RESET_LINK_STATES
            | primary::UNCONFIRMED_USER_DATA
            | primary::REQUEST_LINK_STATUS => Some(false),
            _ => None,
        };
        let Some(fcv_expected) = fcv_expected else {
            if broadcast {
                return Received::default();
            }
            return Received {
                reply: Some(self.answer(secondary::NOT_SUPPORTED)),
                deliver: None,
            };
        };
        if c.fcv != fcv_expected {
            return Received::default();
        }
        let delivery = if broadcast {
            Delivery::Broadcast
        } else {
            Delivery::Addressed
        };
        match c.function {
            primary::UNCONFIRMED_USER_DATA => Received {
                reply: None,
                deliver: Some(delivery),
            },
            primary::CONFIRMED_USER_DATA => {
                if !self.reset {
                    return Received::default();
                }
                let reply = (!broadcast).then(|| self.answer(secondary::ACK));
                let fresh = c.fcb == self.expected_fcb;
                if fresh {
                    self.expected_fcb = !self.expected_fcb;
                }
                Received {
                    reply,
                    deliver: fresh.then_some(delivery),
                }
            }
            _ if broadcast => Received::default(),
            primary::RESET_LINK_STATES => {
                self.reset = true;
                self.expected_fcb = true;
                Received {
                    reply: Some(self.answer(secondary::ACK)),
                    deliver: None,
                }
            }
            primary::TEST_LINK_STATES => {
                if !self.reset {
                    return Received::default();
                }
                if c.fcb == self.expected_fcb {
                    self.expected_fcb = !self.expected_fcb;
                }
                Received {
                    reply: Some(self.answer(secondary::ACK)),
                    deliver: None,
                }
            }
            // REQUEST_LINK_STATUS, the one left.
            _ => Received {
                reply: Some(self.answer(secondary::LINK_STATUS)),
                deliver: None,
            },
        }
    }
}
