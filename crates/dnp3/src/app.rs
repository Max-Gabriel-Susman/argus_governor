//! The application layer's octets: the control octet, function codes, the
//! internal indications (IIN), object headers and their qualifiers, and a
//! writer for responses.
//!
//! A request is the control octet, the function code and object headers. A
//! response is the control octet, the function code (0x81, or 0x82 sent
//! unsolicited), two octets of IIN, then object headers each followed by its
//! objects. An object header is the group, the variation, the qualifier and
//! the range the qualifier calls for; multi-octet fields are low byte first.

/// Function codes.
pub mod function {
    pub const CONFIRM: u8 = 0x00;
    pub const READ: u8 = 0x01;
    pub const WRITE: u8 = 0x02;
    pub const ENABLE_UNSOLICITED: u8 = 0x14;
    pub const DISABLE_UNSOLICITED: u8 = 0x15;
    pub const RESPONSE: u8 = 0x81;
    pub const UNSOLICITED_RESPONSE: u8 = 0x82;
}

/// The application control octet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Control {
    /// The first fragment of a message.
    pub fir: bool,
    /// The last fragment of a message.
    pub fin: bool,
    /// The sender wants an application confirmation.
    pub con: bool,
    /// An unsolicited response, or the confirmation of one.
    pub uns: bool,
    /// The sequence number, 0 to 15.
    pub seq: u8,
}

impl Control {
    pub fn to_byte(self) -> u8 {
        u8::from(self.fir) << 7
            | u8::from(self.fin) << 6
            | u8::from(self.con) << 5
            | u8::from(self.uns) << 4
            | (self.seq & 0x0F)
    }

    pub fn from_byte(b: u8) -> Self {
        Self {
            fir: b & 0x80 != 0,
            fin: b & 0x40 != 0,
            con: b & 0x20 != 0,
            uns: b & 0x10 != 0,
            seq: b & 0x0F,
        }
    }
}

/// The two octets of internal indications, IIN1 in the low byte and IIN2
/// in the high byte, as they go on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Iin(pub u16);

impl Iin {
    /// IIN1.0: the request came to a broadcast address.
    pub const BROADCAST: Iin = Iin(1 << 0);
    /// IIN1.1 to 1.3: events of class 1, 2 or 3 are waiting to be read.
    pub const CLASS_1: Iin = Iin(1 << 1);
    pub const CLASS_2: Iin = Iin(1 << 2);
    pub const CLASS_3: Iin = Iin(1 << 3);
    /// IIN1.4: the outstation wants its time set. Never set here: the site
    /// keeps its own clock.
    pub const NEED_TIME: Iin = Iin(1 << 4);
    /// IIN1.7: the outstation has restarted, until the master clears it.
    pub const RESTART: Iin = Iin(1 << 7);
    /// IIN2.0: the function code isn't supported.
    pub const NO_FUNCTION: Iin = Iin(1 << 8);
    /// IIN2.1: an object or variation the outstation doesn't have.
    pub const OBJECT_UNKNOWN: Iin = Iin(1 << 9);
    /// IIN2.2: a qualifier, range or value the outstation can't take.
    pub const PARAMETER_ERROR: Iin = Iin(1 << 10);
    /// IIN2.3: events were lost because a buffer was full.
    pub const EVENT_BUFFER_OVERFLOW: Iin = Iin(1 << 11);

    pub fn contains(self, other: Iin) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn to_bytes(self) -> [u8; 2] {
        self.0.to_le_bytes()
    }
}

impl core::ops::BitOr for Iin {
    type Output = Iin;
    fn bitor(self, rhs: Iin) -> Iin {
        Iin(self.0 | rhs.0)
    }
}

impl core::ops::BitOrAssign for Iin {
    fn bitor_assign(&mut self, rhs: Iin) {
        self.0 |= rhs.0;
    }
}

/// Qualifier codes.
pub mod qualifier {
    /// One-octet start and stop indexes.
    pub const START_STOP_8: u8 = 0x00;
    /// Two-octet start and stop indexes.
    pub const START_STOP_16: u8 = 0x01;
    /// Every object of the group and variation; no range.
    pub const ALL: u8 = 0x06;
    /// A one-octet count.
    pub const COUNT_8: u8 = 0x07;
    /// A two-octet count.
    pub const COUNT_16: u8 = 0x08;
    /// A two-octet count, each object after a two-octet index. Responses
    /// use it for events.
    pub const INDEX_16_COUNT_16: u8 = 0x28;
}

/// The range of an object header in a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    All,
    StartStop { start: u16, stop: u16 },
    Count(u16),
}

/// An object header from a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectHeader {
    pub group: u8,
    pub variation: u8,
    pub qualifier: u8,
    pub range: Range,
}

/// Why a request couldn't be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The octets end inside an object header or its data.
    TooShort,
    /// A qualifier this outstation doesn't take in requests: one with an
    /// index prefix, or a reserved code. The response sets IIN2.2.
    Qualifier(u8),
    /// A start index after the stop index.
    Range { start: u16, stop: u16 },
}

/// A request: its control octet, function code and the octets after them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub control: Control,
    pub function: u8,
    pub objects: Objects<'a>,
}

impl<'a> Request<'a> {
    /// Reads the request's first two octets. None for a fragment under two
    /// octets, which an outstation discards.
    pub fn parse(fragment: &'a [u8]) -> Option<Self> {
        let [control, function, objects @ ..] = fragment else {
            return None;
        };
        Some(Self {
            control: Control::from_byte(*control),
            function: *function,
            objects: Objects { rest: objects },
        })
    }
}

/// A request's object headers, read one at a time. The caller reads any
/// objects that follow a header (in a write) with [`Objects::take`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Objects<'a> {
    rest: &'a [u8],
}

impl<'a> Objects<'a> {
    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    /// The next object header, or None at the end.
    pub fn next_header(&mut self) -> Option<Result<ObjectHeader, ParseError>> {
        if self.rest.is_empty() {
            return None;
        }
        Some(self.header())
    }

    fn header(&mut self) -> Result<ObjectHeader, ParseError> {
        let [group, variation, qualifier] = *self.take(3)? else {
            unreachable!()
        };
        let range = match qualifier {
            qualifier::START_STOP_8 => {
                let [start, stop] = *self.take(2)? else {
                    unreachable!()
                };
                Range::StartStop {
                    start: start.into(),
                    stop: stop.into(),
                }
            }
            qualifier::START_STOP_16 => {
                let b = self.take(4)?;
                Range::StartStop {
                    start: u16::from_le_bytes([b[0], b[1]]),
                    stop: u16::from_le_bytes([b[2], b[3]]),
                }
            }
            qualifier::ALL => Range::All,
            qualifier::COUNT_8 => Range::Count(self.take(1)?[0].into()),
            qualifier::COUNT_16 => {
                let b = self.take(2)?;
                Range::Count(u16::from_le_bytes([b[0], b[1]]))
            }
            other => return Err(ParseError::Qualifier(other)),
        };
        if let Range::StartStop { start, stop } = range
            && start > stop
        {
            return Err(ParseError::Range { start, stop });
        }
        Ok(ObjectHeader {
            group,
            variation,
            qualifier,
            range,
        })
    }

    /// The next `n` octets, the objects after a header.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        if self.rest.len() < n {
            return Err(ParseError::TooShort);
        }
        let (taken, rest) = self.rest.split_at(n);
        self.rest = rest;
        Ok(taken)
    }
}

/// Writes a response into a buffer, refusing anything that doesn't fit, so
/// a caller can try an object and take it back with [`Writer::truncate`].
pub struct Writer<'a> {
    buf: &'a mut [u8],
    len: usize,
    /// Nothing is written past this, so room can be kept for what comes
    /// later.
    end: usize,
}

/// Where the IIN octets sit in a response.
pub const IIN_AT: usize = 2;
/// A response's header: control, function and IIN.
pub const RESPONSE_HEADER: usize = 4;

impl<'a> Writer<'a> {
    /// Starts a response with its control octet and function code, and IIN
    /// left at 0 to be set with [`Writer::set_iin`] once known.
    pub fn response(buf: &'a mut [u8], control: Control, function: u8) -> Self {
        assert!(buf.len() >= RESPONSE_HEADER);
        buf[0] = control.to_byte();
        buf[1] = function;
        buf[2] = 0;
        buf[3] = 0;
        let end = buf.len();
        Self {
            buf,
            len: RESPONSE_HEADER,
            end,
        }
    }

    /// Keeps the last `reserve` octets of the buffer free until
    /// [`Writer::release`].
    pub fn reserve(&mut self, reserve: usize) {
        self.end = self.buf.len().saturating_sub(reserve).max(self.len);
    }

    pub fn release(&mut self) {
        self.end = self.buf.len();
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn room(&self) -> usize {
        self.end - self.len
    }

    /// Appends `bytes` if they fit.
    pub fn put(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > self.room() {
            return false;
        }
        let dst = &mut self.buf[self.len..self.len + bytes.len()];
        dst.copy_from_slice(bytes);
        self.len += bytes.len();
        true
    }

    /// Goes back to `len` octets, dropping what was written after.
    pub fn truncate(&mut self, len: usize) {
        assert!((RESPONSE_HEADER..=self.len).contains(&len));
        self.len = len;
    }

    /// Overwrites two octets already written, for a count found after its
    /// objects.
    pub fn patch_u16(&mut self, at: usize, value: u16) {
        assert!(at + 2 <= self.len);
        self.buf[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    pub fn set_control(&mut self, control: Control) {
        self.buf[0] = control.to_byte();
    }

    pub fn set_iin(&mut self, iin: Iin) {
        self.buf[IIN_AT..IIN_AT + 2].copy_from_slice(&iin.to_bytes());
    }

    pub fn finish(self) -> usize {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::vec::Vec;

    fn headers(objects: &[u8]) -> Vec<Result<ObjectHeader, ParseError>> {
        let mut o = Objects { rest: objects };
        let mut out = Vec::new();
        while let Some(h) = o.next_header() {
            let stop = h.is_err();
            out.push(h);
            if stop {
                break;
            }
        }
        out
    }

    #[test]
    fn an_integrity_poll_is_four_class_headers() {
        // The integrity poll the public descriptions give, classes 1, 2 and
        // 3 then class 0, written out as octets here.
        let fragment = [
            0xC0, 0x01, 0x3C, 0x02, 0x06, 0x3C, 0x03, 0x06, 0x3C, 0x04, 0x06, 0x3C, 0x01, 0x06,
        ];
        let r = Request::parse(&fragment).unwrap();
        assert_eq!(
            r.control,
            Control {
                fir: true,
                fin: true,
                con: false,
                uns: false,
                seq: 0
            }
        );
        assert_eq!(r.function, function::READ);
        let got = headers(&fragment[2..]);
        let class = |variation| {
            Ok(ObjectHeader {
                group: 60,
                variation,
                qualifier: 6,
                range: Range::All,
            })
        };
        assert_eq!(got, [class(2), class(3), class(4), class(1)]);
    }

    #[test]
    fn each_range_qualifier_is_read() {
        let objects = [
            1, 2, 0x00, 3, 9, // start 3, stop 9
            30, 5, 0x01, 0x00, 0x01, 0x10, 0x01, // 256 to 272
            60, 2, 0x07, 5, // count 5
            60, 3, 0x08, 0x2C, 0x01, // count 300
        ];
        let got = headers(&objects);
        assert_eq!(
            got,
            [
                Ok(ObjectHeader {
                    group: 1,
                    variation: 2,
                    qualifier: 0,
                    range: Range::StartStop { start: 3, stop: 9 }
                }),
                Ok(ObjectHeader {
                    group: 30,
                    variation: 5,
                    qualifier: 1,
                    range: Range::StartStop {
                        start: 256,
                        stop: 272
                    }
                }),
                Ok(ObjectHeader {
                    group: 60,
                    variation: 2,
                    qualifier: 7,
                    range: Range::Count(5)
                }),
                Ok(ObjectHeader {
                    group: 60,
                    variation: 3,
                    qualifier: 8,
                    range: Range::Count(300)
                }),
            ]
        );
    }

    #[test]
    fn a_prefixed_or_reserved_qualifier_is_refused() {
        assert_eq!(
            headers(&[2, 1, 0x17, 1, 0]),
            [Err(ParseError::Qualifier(0x17))]
        );
        assert_eq!(
            headers(&[2, 1, 0x28, 1, 0, 0, 0]),
            [Err(ParseError::Qualifier(0x28))]
        );
        assert_eq!(headers(&[2, 1, 0x0A]), [Err(ParseError::Qualifier(0x0A))]);
    }

    #[test]
    fn a_header_cut_short_is_too_short() {
        assert_eq!(headers(&[60, 2]), [Err(ParseError::TooShort)]);
        assert_eq!(headers(&[1, 2, 0x01, 0, 0, 5]), [Err(ParseError::TooShort)]);
        assert_eq!(headers(&[60, 2, 0x08, 1]), [Err(ParseError::TooShort)]);
    }

    #[test]
    fn a_start_after_its_stop_is_refused() {
        assert_eq!(
            headers(&[1, 2, 0x00, 9, 3]),
            [Err(ParseError::Range { start: 9, stop: 3 })]
        );
    }

    #[test]
    fn a_fragment_under_two_octets_is_no_request() {
        assert_eq!(Request::parse(&[]), None);
        assert_eq!(Request::parse(&[0xC0]), None);
        assert!(Request::parse(&[0xC0, 0x01]).unwrap().objects.is_empty());
    }

    #[test]
    fn iin_bits_sit_where_the_descriptions_put_them() {
        assert_eq!((Iin::RESTART | Iin::CLASS_1).to_bytes(), [0x82, 0x00]);
        assert_eq!(
            (Iin::OBJECT_UNKNOWN | Iin::EVENT_BUFFER_OVERFLOW).to_bytes(),
            [0x00, 0x0A]
        );
        assert_eq!(Iin::NO_FUNCTION.to_bytes(), [0x00, 0x01]);
        assert_eq!(Iin::PARAMETER_ERROR.to_bytes(), [0x00, 0x04]);
        assert_eq!(Iin::BROADCAST.to_bytes(), [0x01, 0x00]);
        assert_eq!(Iin::NEED_TIME.to_bytes(), [0x10, 0x00]);
    }

    #[test]
    fn the_writer_refuses_what_does_not_fit_and_takes_back() {
        let mut buf = [0u8; 8];
        let mut w = Writer::response(&mut buf, Control::from_byte(0xC3), function::RESPONSE);
        assert!(w.put(&[1, 2]));
        let mark = w.len();
        assert!(w.put(&[3, 4]));
        assert!(!w.put(&[5]));
        w.truncate(mark);
        assert!(w.put(&[6]));
        w.reserve(1);
        assert!(!w.put(&[7]));
        w.release();
        assert!(w.put(&[7]));
        w.set_iin(Iin::RESTART);
        let n = w.finish();
        assert_eq!(&buf[..n], [0xC3, 0x81, 0x80, 0x00, 1, 2, 6, 7]);
    }

    proptest! {
        #[test]
        fn the_control_octet_round_trips(b in any::<u8>()) {
            prop_assert_eq!(Control::from_byte(b).to_byte(), b);
        }

        #[test]
        fn arbitrary_objects_never_panic(objects in proptest::collection::vec(any::<u8>(), 0..64)) {
            let mut o = Objects { rest: &objects };
            let mut steps = 0;
            while let Some(h) = o.next_header() {
                steps += 1;
                if h.is_err() || steps > 64 {
                    break;
                }
            }
        }
    }
}
