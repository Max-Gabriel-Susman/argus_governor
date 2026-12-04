//! MQTT 3.1.1's control packets, encoded and decoded.
//!
//! Section numbers below are the MQTT Version 3.1.1 OASIS Standard's. Every
//! packet is a fixed header (the packet type and four flag bits in one byte,
//! then the remaining length in one to four bytes, seven bits each, least
//! significant first: section 2.2.3), a variable header and a payload.
//!
//! This crate does QoS 0 and 1 only. A QoS 2 PUBLISH, a QoS 2 will, a
//! subscription granted QoS 2 and the three packets of QoS 2's handshake
//! (PUBREC, PUBREL and PUBCOMP) decode as [`DecodeError::QoS2`]: the client
//! never asks for QoS 2, so a broker that sends one has broken the
//! protocol.
//!
//! Decoding is for a byte stream: [`Packet::decode`] answers `Ok(None)` when
//! the bytes so far are the start of a packet and more are needed, and an
//! error as soon as they can't be one. The remaining length is checked
//! against a limit before the packet's bytes arrive, so a peer can't make
//! the reader hold more than the limit. Nothing in here panics on any
//! input.

use std::fmt;

/// The largest remaining length four bytes can carry (section 2.2.3).
pub const MAX_REMAINING_LENGTH: usize = 268_435_455;

// Packet types (2.2.1).
const CONNECT: u8 = 1;
const CONNACK: u8 = 2;
const PUBLISH: u8 = 3;
const PUBACK: u8 = 4;
const PUBREC: u8 = 5;
const PUBREL: u8 = 6;
const PUBCOMP: u8 = 7;
const SUBSCRIBE: u8 = 8;
const SUBACK: u8 = 9;
const UNSUBSCRIBE: u8 = 10;
const UNSUBACK: u8 = 11;
const PINGREQ: u8 = 12;
const PINGRESP: u8 = 13;
const DISCONNECT: u8 = 14;

// CONNECT's flags (3.1.2.3).
const USERNAME: u8 = 0x80;
const PASSWORD: u8 = 0x40;
const WILL_RETAIN: u8 = 0x20;
const WILL_QOS_SHIFT: u8 = 3;
const WILL: u8 = 0x04;
const CLEAN_SESSION: u8 = 0x02;
const CONNECT_RESERVED: u8 = 0x01;

// PUBLISH's flags (3.3.1).
const DUP: u8 = 0x08;
const QOS_SHIFT: u8 = 1;
const RETAIN: u8 = 0x01;

/// SUBACK's failure return code (3.9.3).
const SUBSCRIBE_FAILURE: u8 = 0x80;

/// The protocol name and level of MQTT 3.1.1 (3.1.2.1 and 3.1.2.2).
const PROTOCOL_NAME: &[u8] = b"MQTT";
const PROTOCOL_LEVEL: u8 = 4;

/// The delivery levels this crate does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QoS {
    AtMostOnce,
    AtLeastOnce,
}

impl QoS {
    fn bits(self) -> u8 {
        match self {
            Self::AtMostOnce => 0,
            Self::AtLeastOnce => 1,
        }
    }

    fn from_bits(bits: u8) -> Result<Self, DecodeError> {
        match bits {
            0 => Ok(Self::AtMostOnce),
            1 => Ok(Self::AtLeastOnce),
            2 => Err(DecodeError::QoS2),
            _ => Err(DecodeError::BadQoS),
        }
    }
}

/// The message the broker publishes for a client whose connection ends
/// without a DISCONNECT (3.1.2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Will {
    pub topic: String,
    pub message: Vec<u8>,
    pub qos: QoS,
    pub retain: bool,
}

/// CONNECT (3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connect {
    pub client_id: String,
    /// The client always asks for a clean session; the codec reads and
    /// writes the flag as it is.
    pub clean_session: bool,
    /// Seconds; 0 turns the keepalive off (3.1.2.10).
    pub keep_alive_s: u16,
    pub will: Option<Will>,
    pub username: Option<String>,
    /// Only with a username (3.1.2.9).
    pub password: Option<Vec<u8>>,
}

/// CONNACK's return codes (3.2.2.3). Codes 6 to 255 are reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectReturnCode {
    Accepted,
    UnacceptableProtocolVersion,
    IdentifierRejected,
    ServerUnavailable,
    BadUsernameOrPassword,
    NotAuthorized,
}

impl ConnectReturnCode {
    fn byte(self) -> u8 {
        match self {
            Self::Accepted => 0,
            Self::UnacceptableProtocolVersion => 1,
            Self::IdentifierRejected => 2,
            Self::ServerUnavailable => 3,
            Self::BadUsernameOrPassword => 4,
            Self::NotAuthorized => 5,
        }
    }

    fn from_byte(byte: u8) -> Result<Self, DecodeError> {
        Ok(match byte {
            0 => Self::Accepted,
            1 => Self::UnacceptableProtocolVersion,
            2 => Self::IdentifierRejected,
            3 => Self::ServerUnavailable,
            4 => Self::BadUsernameOrPassword,
            5 => Self::NotAuthorized,
            _ => return Err(DecodeError::BadReturnCode),
        })
    }
}

impl fmt::Display for ConnectReturnCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Accepted => "accepted",
            Self::UnacceptableProtocolVersion => "the broker doesn't speak MQTT 3.1.1",
            Self::IdentifierRejected => "the client identifier was rejected",
            Self::ServerUnavailable => "the broker is unavailable",
            Self::BadUsernameOrPassword => "a bad user name or password",
            Self::NotAuthorized => "not authorized",
        })
    }
}

/// PUBLISH (3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publish {
    pub topic: String,
    pub qos: QoS,
    /// Present exactly when `qos` is at least once, and never 0 (2.3.1).
    pub packet_id: Option<u16>,
    pub retain: bool,
    /// A resend of a QoS 1 publish. Always false at QoS 0 (3.3.1.1).
    pub dup: bool,
    pub payload: Vec<u8>,
}

/// One MQTT 3.1.1 control packet, of the kinds this crate does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    Connect(Connect),
    ConnAck {
        session_present: bool,
        code: ConnectReturnCode,
    },
    Publish(Publish),
    PubAck {
        packet_id: u16,
    },
    Subscribe {
        packet_id: u16,
        /// At least one (3.8.3).
        filters: Vec<(String, QoS)>,
    },
    SubAck {
        packet_id: u16,
        /// One per filter, in order: the QoS granted, or None for the
        /// failure code 0x80.
        results: Vec<Option<QoS>>,
    },
    Unsubscribe {
        packet_id: u16,
        /// At least one (3.10.3).
        filters: Vec<String>,
    },
    UnsubAck {
        packet_id: u16,
    },
    PingReq,
    PingResp,
    Disconnect,
}

/// Why a topic name or a topic filter isn't one (4.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicError {
    /// Topics are at least one character long (4.7.3).
    Empty,
    /// A topic name, in a PUBLISH or a will, with `+` or `#` in it (3.3.2.1).
    Wildcard,
    /// A filter with `#` anywhere but alone in its last level, or `+`
    /// sharing a level with anything else (4.7.1).
    BadWildcard,
}

impl fmt::Display for TopicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "an empty topic",
            Self::Wildcard => "a wildcard in a topic name",
            Self::BadWildcard => "a wildcard out of place in a topic filter",
        })
    }
}

/// Checks a topic name, for a PUBLISH or a will. Strings in general (no
/// U+0000, at most 65,535 bytes) are checked where they're written.
pub fn check_topic(topic: &str) -> Result<(), TopicError> {
    if topic.is_empty() {
        Err(TopicError::Empty)
    } else if topic.contains(['+', '#']) {
        Err(TopicError::Wildcard)
    } else {
        Ok(())
    }
}

/// Checks a topic filter, for a SUBSCRIBE or an UNSUBSCRIBE.
pub fn check_filter(filter: &str) -> Result<(), TopicError> {
    if filter.is_empty() {
        return Err(TopicError::Empty);
    }
    let levels: Vec<&str> = filter.split('/').collect();
    let last = levels.len() - 1;
    for (i, level) in levels.iter().enumerate() {
        let ok = match *level {
            "#" => i == last,
            "+" => true,
            other => !other.contains(['+', '#']),
        };
        if !ok {
            return Err(TopicError::BadWildcard);
        }
    }
    Ok(())
}

/// Why bytes aren't an MQTT 3.1.1 packet this crate reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Packet type 0 or 15, which are reserved (2.2.1).
    ReservedPacketType(u8),
    /// Flag bits the standard reserves, set otherwise than it says (2.2.2,
    /// 3.1.2.3, 3.2.2.1, 3.8.3), or DUP on a QoS 0 PUBLISH (3.3.1.1).
    ReservedBits {
        packet_type: u8,
    },
    /// A remaining length that runs past four bytes (2.2.3).
    RemainingLengthTooLong,
    /// A remaining length over the reader's limit.
    TooLarge {
        length: usize,
        limit: usize,
    },
    /// A packet shorter than its fields.
    Truncated,
    /// A packet longer than its fields, where they have no room for more.
    TrailingBytes,
    /// A string that isn't UTF-8 (1.5.3).
    NotUtf8,
    /// A string with U+0000 in it (1.5.3).
    NulInString,
    Topic(TopicError),
    /// QoS 3, which doesn't exist (3.3.1.2).
    BadQoS,
    /// QoS 2, which this crate doesn't do: see the module's docs.
    QoS2,
    /// A packet identifier of 0 (2.3.1).
    ZeroPacketId,
    /// A CONNECT for another protocol than MQTT 3.1.1 (3.1.2.1, 3.1.2.2).
    BadProtocol,
    /// A CONNACK return code from the reserved 6 to 255, or a SUBACK return
    /// code other than 0, 1, 2 and 0x80.
    BadReturnCode,
    /// A SUBSCRIBE, SUBACK or UNSUBSCRIBE with nothing in its payload
    /// (3.8.3, 3.10.3).
    EmptyPayload,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservedPacketType(t) => write!(f, "packet type {t}, which is reserved"),
            Self::ReservedBits { packet_type } => {
                write!(
                    f,
                    "reserved bits set wrongly in a packet of type {packet_type}"
                )
            }
            Self::RemainingLengthTooLong => f.write_str("a remaining length past four bytes"),
            Self::TooLarge { length, limit } => {
                write!(f, "a packet of {length} bytes, over the limit of {limit}")
            }
            Self::Truncated => f.write_str("a packet shorter than its fields"),
            Self::TrailingBytes => f.write_str("a packet longer than its fields"),
            Self::NotUtf8 => f.write_str("a string that isn't UTF-8"),
            Self::NulInString => f.write_str("a string with U+0000 in it"),
            Self::Topic(e) => write!(f, "{e}"),
            Self::BadQoS => f.write_str("QoS 3"),
            Self::QoS2 => f.write_str("QoS 2, which this client doesn't do"),
            Self::ZeroPacketId => f.write_str("a packet identifier of 0"),
            Self::BadProtocol => f.write_str("a protocol other than MQTT 3.1.1"),
            Self::BadReturnCode => f.write_str("a return code the standard doesn't define"),
            Self::EmptyPayload => f.write_str("a packet with no topics in it"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Why a packet can't be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// A string or binary field over 65,535 bytes.
    FieldTooLong,
    /// A packet whose remaining length would pass [`MAX_REMAINING_LENGTH`].
    TooLarge,
    NulInString,
    Topic(TopicError),
    ZeroPacketId,
    /// A QoS 1 PUBLISH without a packet identifier, or a QoS 0 one with
    /// one or with DUP set.
    PacketIdMismatch,
    /// A password without a user name (3.1.2.9).
    PasswordWithoutUsername,
    /// A SUBSCRIBE, SUBACK or UNSUBSCRIBE with nothing to say.
    EmptyPayload,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FieldTooLong => f.write_str("a field over 65,535 bytes"),
            Self::TooLarge => f.write_str("a packet over MQTT's largest remaining length"),
            Self::NulInString => f.write_str("a string with U+0000 in it"),
            Self::Topic(e) => write!(f, "{e}"),
            Self::ZeroPacketId => f.write_str("a packet identifier of 0"),
            Self::PacketIdMismatch => {
                f.write_str("a packet identifier or DUP that doesn't match the QoS")
            }
            Self::PasswordWithoutUsername => f.write_str("a password without a user name"),
            Self::EmptyPayload => f.write_str("a packet with no topics in it"),
        }
    }
}

impl std::error::Error for EncodeError {}

impl Packet {
    /// Appends the packet to `out`. On an error, `out` is unchanged.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let mut body = Vec::new();
        let first = match self {
            Self::Connect(connect) => {
                encode_connect(connect, &mut body)?;
                CONNECT << 4
            }
            Self::ConnAck {
                session_present,
                code,
            } => {
                body.push(u8::from(*session_present));
                body.push(code.byte());
                CONNACK << 4
            }
            Self::Publish(publish) => {
                check_topic(publish.topic.as_str()).map_err(EncodeError::Topic)?;
                put_string(&mut body, &publish.topic)?;
                match (publish.qos, publish.packet_id) {
                    (QoS::AtMostOnce, None) if !publish.dup => {}
                    (QoS::AtLeastOnce, Some(id)) => put_packet_id(&mut body, id)?,
                    _ => return Err(EncodeError::PacketIdMismatch),
                }
                body.extend_from_slice(&publish.payload);
                let mut first = PUBLISH << 4 | publish.qos.bits() << QOS_SHIFT;
                if publish.dup {
                    first |= DUP;
                }
                if publish.retain {
                    first |= RETAIN;
                }
                first
            }
            Self::PubAck { packet_id } => {
                put_packet_id(&mut body, *packet_id)?;
                PUBACK << 4
            }
            Self::Subscribe { packet_id, filters } => {
                put_packet_id(&mut body, *packet_id)?;
                if filters.is_empty() {
                    return Err(EncodeError::EmptyPayload);
                }
                for (filter, qos) in filters {
                    check_filter(filter).map_err(EncodeError::Topic)?;
                    put_string(&mut body, filter)?;
                    body.push(qos.bits());
                }
                SUBSCRIBE << 4 | 0b0010
            }
            Self::SubAck { packet_id, results } => {
                put_packet_id(&mut body, *packet_id)?;
                if results.is_empty() {
                    return Err(EncodeError::EmptyPayload);
                }
                for result in results {
                    body.push(result.map_or(SUBSCRIBE_FAILURE, QoS::bits));
                }
                SUBACK << 4
            }
            Self::Unsubscribe { packet_id, filters } => {
                put_packet_id(&mut body, *packet_id)?;
                if filters.is_empty() {
                    return Err(EncodeError::EmptyPayload);
                }
                for filter in filters {
                    check_filter(filter).map_err(EncodeError::Topic)?;
                    put_string(&mut body, filter)?;
                }
                UNSUBSCRIBE << 4 | 0b0010
            }
            Self::UnsubAck { packet_id } => {
                put_packet_id(&mut body, *packet_id)?;
                UNSUBACK << 4
            }
            Self::PingReq => PINGREQ << 4,
            Self::PingResp => PINGRESP << 4,
            Self::Disconnect => DISCONNECT << 4,
        };
        if body.len() > MAX_REMAINING_LENGTH {
            return Err(EncodeError::TooLarge);
        }
        out.push(first);
        put_remaining_length(out, body.len());
        out.extend_from_slice(&body);
        Ok(())
    }

    /// The packet's bytes, in a new vector.
    pub fn to_bytes(&self) -> Result<Vec<u8>, EncodeError> {
        let mut out = Vec::new();
        self.encode(&mut out)?;
        Ok(out)
    }

    /// Reads the packet at the start of `bytes`, and how many bytes it took.
    /// `Ok(None)` means `bytes` is the start of a packet, so far, and more
    /// are needed. A remaining length over `limit` is an error at once.
    pub fn decode(bytes: &[u8], limit: usize) -> Result<Option<(Self, usize)>, DecodeError> {
        let Some(&first) = bytes.first() else {
            return Ok(None);
        };
        let packet_type = first >> 4;
        let flags = first & 0x0f;
        check_flags(packet_type, flags)?;

        let mut length = 0usize;
        let mut header = 0usize;
        for i in 0..4 {
            let Some(&byte) = bytes.get(1 + i) else {
                return Ok(None);
            };
            length |= usize::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                header = 2 + i;
                break;
            }
            if i == 3 {
                return Err(DecodeError::RemainingLengthTooLong);
            }
        }
        if length > limit {
            return Err(DecodeError::TooLarge { length, limit });
        }
        let Some(body) = bytes.get(header..header + length) else {
            return Ok(None);
        };
        let packet = decode_body(packet_type, flags, body)?;
        Ok(Some((packet, header + length)))
    }
}

fn check_flags(packet_type: u8, flags: u8) -> Result<(), DecodeError> {
    let expected = match packet_type {
        0 | 15 => return Err(DecodeError::ReservedPacketType(packet_type)),
        PUBREC | PUBREL | PUBCOMP => return Err(DecodeError::QoS2),
        PUBLISH => {
            let qos = QoS::from_bits(flags >> QOS_SHIFT & 0b11)?;
            if qos == QoS::AtMostOnce && flags & DUP != 0 {
                return Err(DecodeError::ReservedBits { packet_type });
            }
            return Ok(());
        }
        SUBSCRIBE | UNSUBSCRIBE => 0b0010,
        _ => 0,
    };
    if flags == expected {
        Ok(())
    } else {
        Err(DecodeError::ReservedBits { packet_type })
    }
}

fn decode_body(packet_type: u8, flags: u8, body: &[u8]) -> Result<Packet, DecodeError> {
    let mut r = Reader { bytes: body };
    let packet = match packet_type {
        CONNECT => Packet::Connect(decode_connect(&mut r)?),
        CONNACK => {
            let ack_flags = r.u8()?;
            if ack_flags & 0xfe != 0 {
                return Err(DecodeError::ReservedBits { packet_type });
            }
            let code = ConnectReturnCode::from_byte(r.u8()?)?;
            Packet::ConnAck {
                session_present: ack_flags & 1 != 0,
                code,
            }
        }
        PUBLISH => {
            let qos = QoS::from_bits(flags >> QOS_SHIFT & 0b11)?;
            let topic = r.string()?;
            check_topic(&topic).map_err(DecodeError::Topic)?;
            let packet_id = match qos {
                QoS::AtMostOnce => None,
                QoS::AtLeastOnce => Some(r.packet_id()?),
            };
            return Ok(Packet::Publish(Publish {
                topic,
                qos,
                packet_id,
                retain: flags & RETAIN != 0,
                dup: flags & DUP != 0,
                payload: r.bytes.to_vec(),
            }));
        }
        PUBACK => Packet::PubAck {
            packet_id: r.packet_id()?,
        },
        SUBSCRIBE => {
            let packet_id = r.packet_id()?;
            let mut filters = Vec::new();
            while !r.bytes.is_empty() {
                let filter = r.string()?;
                check_filter(&filter).map_err(DecodeError::Topic)?;
                let options = r.u8()?;
                if options & 0xfc != 0 {
                    return Err(DecodeError::ReservedBits { packet_type });
                }
                filters.push((filter, QoS::from_bits(options)?));
            }
            if filters.is_empty() {
                return Err(DecodeError::EmptyPayload);
            }
            Packet::Subscribe { packet_id, filters }
        }
        SUBACK => {
            let packet_id = r.packet_id()?;
            let mut results = Vec::new();
            for &code in r.bytes {
                results.push(match code {
                    0 => Some(QoS::AtMostOnce),
                    1 => Some(QoS::AtLeastOnce),
                    2 => return Err(DecodeError::QoS2),
                    SUBSCRIBE_FAILURE => None,
                    _ => return Err(DecodeError::BadReturnCode),
                });
            }
            r.bytes = &[];
            if results.is_empty() {
                return Err(DecodeError::EmptyPayload);
            }
            Packet::SubAck { packet_id, results }
        }
        UNSUBSCRIBE => {
            let packet_id = r.packet_id()?;
            let mut filters = Vec::new();
            while !r.bytes.is_empty() {
                let filter = r.string()?;
                check_filter(&filter).map_err(DecodeError::Topic)?;
                filters.push(filter);
            }
            if filters.is_empty() {
                return Err(DecodeError::EmptyPayload);
            }
            Packet::Unsubscribe { packet_id, filters }
        }
        UNSUBACK => Packet::UnsubAck {
            packet_id: r.packet_id()?,
        },
        PINGREQ => Packet::PingReq,
        PINGRESP => Packet::PingResp,
        DISCONNECT => Packet::Disconnect,
        // check_flags has refused every other type already.
        _ => return Err(DecodeError::ReservedPacketType(packet_type)),
    };
    if r.bytes.is_empty() {
        Ok(packet)
    } else {
        Err(DecodeError::TrailingBytes)
    }
}

fn encode_connect(connect: &Connect, body: &mut Vec<u8>) -> Result<(), EncodeError> {
    let mut flags = 0;
    if connect.clean_session {
        flags |= CLEAN_SESSION;
    }
    if let Some(will) = &connect.will {
        flags |= WILL | will.qos.bits() << WILL_QOS_SHIFT;
        if will.retain {
            flags |= WILL_RETAIN;
        }
    }
    if connect.username.is_some() {
        flags |= USERNAME;
    }
    if connect.password.is_some() {
        if connect.username.is_none() {
            return Err(EncodeError::PasswordWithoutUsername);
        }
        flags |= PASSWORD;
    }
    put_binary(body, PROTOCOL_NAME)?;
    body.push(PROTOCOL_LEVEL);
    body.push(flags);
    body.extend_from_slice(&connect.keep_alive_s.to_be_bytes());
    put_string(body, &connect.client_id)?;
    if let Some(will) = &connect.will {
        check_topic(&will.topic).map_err(EncodeError::Topic)?;
        put_string(body, &will.topic)?;
        put_binary(body, &will.message)?;
    }
    if let Some(username) = &connect.username {
        put_string(body, username)?;
    }
    if let Some(password) = &connect.password {
        put_binary(body, password)?;
    }
    Ok(())
}

fn decode_connect(r: &mut Reader<'_>) -> Result<Connect, DecodeError> {
    if r.binary()? != PROTOCOL_NAME || r.u8()? != PROTOCOL_LEVEL {
        return Err(DecodeError::BadProtocol);
    }
    let flags = r.u8()?;
    let reserved = DecodeError::ReservedBits {
        packet_type: CONNECT,
    };
    if flags & CONNECT_RESERVED != 0 {
        return Err(reserved);
    }
    let will_qos_bits = flags >> WILL_QOS_SHIFT & 0b11;
    if flags & WILL == 0 && (will_qos_bits != 0 || flags & WILL_RETAIN != 0) {
        return Err(reserved);
    }
    if flags & PASSWORD != 0 && flags & USERNAME == 0 {
        return Err(reserved);
    }
    let keep_alive_s = r.u16()?;
    let client_id = r.string()?;
    let will = if flags & WILL != 0 {
        let qos = QoS::from_bits(will_qos_bits)?;
        let topic = r.string()?;
        check_topic(&topic).map_err(DecodeError::Topic)?;
        Some(Will {
            topic,
            message: r.binary()?.to_vec(),
            qos,
            retain: flags & WILL_RETAIN != 0,
        })
    } else {
        None
    };
    let username = if flags & USERNAME != 0 {
        Some(r.string()?)
    } else {
        None
    };
    let password = if flags & PASSWORD != 0 {
        Some(r.binary()?.to_vec())
    } else {
        None
    };
    Ok(Connect {
        client_id,
        clean_session: flags & CLEAN_SESSION != 0,
        keep_alive_s,
        will,
        username,
        password,
    })
}

/// Seven bits a byte, least significant first, the top bit saying another
/// byte follows (2.2.3). `length` is at most [`MAX_REMAINING_LENGTH`].
fn put_remaining_length(out: &mut Vec<u8>, mut length: usize) {
    loop {
        let mut byte = (length % 128) as u8;
        length /= 128;
        if length > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if length == 0 {
            break;
        }
    }
}

fn put_binary(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), EncodeError> {
    let length = u16::try_from(bytes.len()).map_err(|_| EncodeError::FieldTooLong)?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_string(out: &mut Vec<u8>, text: &str) -> Result<(), EncodeError> {
    if text.contains('\0') {
        return Err(EncodeError::NulInString);
    }
    put_binary(out, text.as_bytes())
}

fn put_packet_id(out: &mut Vec<u8>, id: u16) -> Result<(), EncodeError> {
    if id == 0 {
        return Err(EncodeError::ZeroPacketId);
    }
    out.extend_from_slice(&id.to_be_bytes());
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.bytes.len() < n {
            return Err(DecodeError::Truncated);
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn packet_id(&mut self) -> Result<u16, DecodeError> {
        match self.u16()? {
            0 => Err(DecodeError::ZeroPacketId),
            id => Ok(id),
        }
    }

    fn binary(&mut self) -> Result<&'a [u8], DecodeError> {
        let length = self.u16()?;
        self.take(usize::from(length))
    }

    fn string(&mut self) -> Result<String, DecodeError> {
        let text = std::str::from_utf8(self.binary()?).map_err(|_| DecodeError::NotUtf8)?;
        if text.contains('\0') {
            return Err(DecodeError::NulInString);
        }
        Ok(text.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 1 << 20;

    fn decode_all(bytes: &[u8]) -> Result<Packet, DecodeError> {
        match Packet::decode(bytes, LIMIT)? {
            Some((packet, used)) => {
                assert_eq!(used, bytes.len(), "the packet should take every byte");
                Ok(packet)
            }
            None => panic!("a whole packet read as incomplete"),
        }
    }

    /// Encodes `packet`, checks the bytes, and reads them back.
    fn check(packet: Packet, bytes: &[u8]) {
        assert_eq!(packet.to_bytes().unwrap(), bytes);
        assert_eq!(decode_all(bytes).unwrap(), packet);
    }

    fn publish(qos: QoS, packet_id: Option<u16>) -> Publish {
        Publish {
            topic: "a/b".into(),
            qos,
            packet_id,
            retain: false,
            dup: false,
            payload: b"hi".to_vec(),
        }
    }

    #[test]
    fn a_connect_with_a_will_and_credentials_is_laid_out_as_the_standard_says() {
        // 3.1: the protocol name and level, the flags (user name, password,
        // will retain, will QoS 1, will, clean session: 0xee), the
        // keepalive, then the client ID, the will's topic and message, the
        // user name and the password, each with a two-byte length.
        let connect = Connect {
            client_id: "c1".into(),
            clean_session: true,
            keep_alive_s: 60,
            will: Some(Will {
                topic: "w".into(),
                message: vec![0xde, 0xad],
                qos: QoS::AtLeastOnce,
                retain: true,
            }),
            username: Some("u".into()),
            password: Some(vec![0x70]),
        };
        let bytes = [
            0x10, 27, 0, 4, b'M', b'Q', b'T', b'T', 4, 0xee, 0, 60, 0, 2, b'c', b'1', 0, 1, b'w',
            0, 2, 0xde, 0xad, 0, 1, b'u', 0, 1, 0x70,
        ];
        check(Packet::Connect(connect), &bytes);
    }

    #[test]
    fn a_plain_connect_has_only_the_clean_session_flag() {
        let connect = Connect {
            client_id: String::new(),
            clean_session: true,
            keep_alive_s: 5,
            will: None,
            username: None,
            password: None,
        };
        let bytes = [0x10, 12, 0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 5, 0, 0];
        check(Packet::Connect(connect), &bytes);
    }

    #[test]
    fn a_password_without_a_user_name_is_refused_both_ways() {
        let connect = Connect {
            client_id: "c".into(),
            clean_session: true,
            keep_alive_s: 0,
            will: None,
            username: None,
            password: Some(vec![1]),
        };
        assert_eq!(
            Packet::Connect(connect).to_bytes(),
            Err(EncodeError::PasswordWithoutUsername)
        );
        let bytes = [
            0x10, 16, 0, 4, b'M', b'Q', b'T', b'T', 4, 0x42, 0, 0, 0, 1, b'c', 0, 1, 1,
        ];
        assert_eq!(
            decode_all(&bytes),
            Err(DecodeError::ReservedBits {
                packet_type: CONNECT
            })
        );
    }

    #[test]
    fn a_connect_breaking_the_flag_rules_is_refused() {
        let with_flags = |flags: u8| {
            vec![
                0x10, 13, 0, 4, b'M', b'Q', b'T', b'T', 4, flags, 0, 0, 0, 1, b'c',
            ]
        };
        let reserved = Err(DecodeError::ReservedBits {
            packet_type: CONNECT,
        });
        // The reserved bit (3.1.2.3).
        assert_eq!(decode_all(&with_flags(0x03)), reserved);
        // Will QoS or will retain without a will (3.1.2.11, 3.1.2.15).
        assert_eq!(decode_all(&with_flags(0x0a)), reserved);
        assert_eq!(decode_all(&with_flags(0x22)), reserved);
        // Another protocol level, and another protocol name.
        let mut level = with_flags(0x02);
        level[8] = 3;
        assert_eq!(decode_all(&level), Err(DecodeError::BadProtocol));
        let mut name = with_flags(0x02);
        name[4] = b'X';
        assert_eq!(decode_all(&name), Err(DecodeError::BadProtocol));
    }

    #[test]
    fn a_will_at_qos_2_or_3_is_refused() {
        let with_will_qos = |bits: u8| {
            vec![
                0x10,
                18,
                0,
                4,
                b'M',
                b'Q',
                b'T',
                b'T',
                4,
                0x06 | bits << 3,
                0,
                0,
                0,
                1,
                b'c',
                0,
                1,
                b'w',
                0,
                0,
            ]
        };
        assert!(decode_all(&with_will_qos(1)).is_ok());
        assert_eq!(decode_all(&with_will_qos(2)), Err(DecodeError::QoS2));
        assert_eq!(decode_all(&with_will_qos(3)), Err(DecodeError::BadQoS));
    }

    #[test]
    fn connack_carries_session_present_and_each_return_code() {
        check(
            Packet::ConnAck {
                session_present: false,
                code: ConnectReturnCode::Accepted,
            },
            &[0x20, 2, 0, 0],
        );
        check(
            Packet::ConnAck {
                session_present: true,
                code: ConnectReturnCode::Accepted,
            },
            &[0x20, 2, 1, 0],
        );
        let codes = [
            ConnectReturnCode::UnacceptableProtocolVersion,
            ConnectReturnCode::IdentifierRejected,
            ConnectReturnCode::ServerUnavailable,
            ConnectReturnCode::BadUsernameOrPassword,
            ConnectReturnCode::NotAuthorized,
        ];
        for (i, code) in codes.into_iter().enumerate() {
            let byte = i as u8 + 1;
            check(
                Packet::ConnAck {
                    session_present: false,
                    code,
                },
                &[0x20, 2, 0, byte],
            );
        }
        assert_eq!(
            decode_all(&[0x20, 2, 0, 6]),
            Err(DecodeError::BadReturnCode)
        );
        assert_eq!(
            decode_all(&[0x20, 2, 2, 0]),
            Err(DecodeError::ReservedBits {
                packet_type: CONNACK
            })
        );
        assert_eq!(decode_all(&[0x20, 1, 0]), Err(DecodeError::Truncated));
        assert_eq!(
            decode_all(&[0x20, 3, 0, 0, 0]),
            Err(DecodeError::TrailingBytes)
        );
    }

    #[test]
    fn a_publish_at_qos_0_has_no_packet_identifier() {
        check(
            Packet::Publish(publish(QoS::AtMostOnce, None)),
            &[0x30, 7, 0, 3, b'a', b'/', b'b', b'h', b'i'],
        );
    }

    #[test]
    fn a_publish_at_qos_1_has_its_identifier_after_the_topic() {
        check(
            Packet::Publish(publish(QoS::AtLeastOnce, Some(0x1234))),
            &[0x32, 9, 0, 3, b'a', b'/', b'b', 0x12, 0x34, b'h', b'i'],
        );
    }

    #[test]
    fn retain_and_dup_are_the_low_and_high_flag_bits() {
        let mut p = publish(QoS::AtLeastOnce, Some(1));
        p.retain = true;
        p.dup = true;
        let bytes = Packet::Publish(p.clone()).to_bytes().unwrap();
        assert_eq!(bytes[0], 0x3b);
        assert_eq!(decode_all(&bytes), Ok(Packet::Publish(p)));
        let mut p = publish(QoS::AtMostOnce, None);
        p.retain = true;
        assert_eq!(Packet::Publish(p).to_bytes().unwrap()[0], 0x31);
    }

    #[test]
    fn a_publish_with_an_empty_payload_reads_back() {
        let mut p = publish(QoS::AtMostOnce, None);
        p.payload.clear();
        check(Packet::Publish(p), &[0x30, 5, 0, 3, b'a', b'/', b'b']);
    }

    #[test]
    fn a_malformed_publish_is_an_error() {
        // QoS 3, and QoS 2.
        assert_eq!(
            decode_all(&[0x36, 5, 0, 1, b'a', 0, 1]),
            Err(DecodeError::BadQoS)
        );
        assert_eq!(
            decode_all(&[0x34, 5, 0, 1, b'a', 0, 1]),
            Err(DecodeError::QoS2)
        );
        // DUP at QoS 0.
        assert_eq!(
            decode_all(&[0x38, 3, 0, 1, b'a']),
            Err(DecodeError::ReservedBits {
                packet_type: PUBLISH
            })
        );
        // A QoS 1 publish whose packet identifier is 0, or missing.
        assert_eq!(
            decode_all(&[0x32, 5, 0, 1, b'a', 0, 0]),
            Err(DecodeError::ZeroPacketId)
        );
        assert_eq!(
            decode_all(&[0x32, 3, 0, 1, b'a']),
            Err(DecodeError::Truncated)
        );
        // Wildcards in the topic, and an empty topic.
        assert_eq!(
            decode_all(&[0x30, 3, 0, 1, b'+']),
            Err(DecodeError::Topic(TopicError::Wildcard))
        );
        assert_eq!(
            decode_all(&[0x30, 5, 0, 3, b'a', b'/', b'#']),
            Err(DecodeError::Topic(TopicError::Wildcard))
        );
        assert_eq!(
            decode_all(&[0x30, 2, 0, 0]),
            Err(DecodeError::Topic(TopicError::Empty))
        );
        // A topic that isn't UTF-8, or holds U+0000.
        assert_eq!(
            decode_all(&[0x30, 4, 0, 2, 0xc3, 0x28]),
            Err(DecodeError::NotUtf8)
        );
        assert_eq!(
            decode_all(&[0x30, 4, 0, 2, b'a', 0]),
            Err(DecodeError::NulInString)
        );
        // A topic longer than the packet.
        assert_eq!(
            decode_all(&[0x30, 3, 0, 5, b'a']),
            Err(DecodeError::Truncated)
        );
    }

    #[test]
    fn a_publish_that_breaks_the_rules_cant_be_written() {
        let bad = |p: Publish| Packet::Publish(p).to_bytes();
        let mut p = publish(QoS::AtMostOnce, None);
        p.topic = "a/+".into();
        assert_eq!(bad(p), Err(EncodeError::Topic(TopicError::Wildcard)));
        assert_eq!(
            bad(publish(QoS::AtLeastOnce, None)),
            Err(EncodeError::PacketIdMismatch)
        );
        assert_eq!(
            bad(publish(QoS::AtMostOnce, Some(1))),
            Err(EncodeError::PacketIdMismatch)
        );
        assert_eq!(
            bad(publish(QoS::AtLeastOnce, Some(0))),
            Err(EncodeError::ZeroPacketId)
        );
        let mut p = publish(QoS::AtMostOnce, None);
        p.dup = true;
        assert_eq!(bad(p), Err(EncodeError::PacketIdMismatch));
        let mut p = publish(QoS::AtMostOnce, None);
        p.topic = "a\0".into();
        assert_eq!(bad(p), Err(EncodeError::NulInString));
        let mut p = publish(QoS::AtMostOnce, None);
        p.topic = "a".repeat(65_536);
        assert_eq!(bad(p), Err(EncodeError::FieldTooLong));
    }

    #[test]
    fn puback_and_unsuback_are_two_bytes_of_identifier() {
        check(Packet::PubAck { packet_id: 7 }, &[0x40, 2, 0, 7]);
        check(Packet::UnsubAck { packet_id: 0x0102 }, &[0xb0, 2, 1, 2]);
        assert_eq!(decode_all(&[0x40, 2, 0, 0]), Err(DecodeError::ZeroPacketId));
        assert_eq!(decode_all(&[0x40, 1, 0]), Err(DecodeError::Truncated));
        assert_eq!(
            decode_all(&[0x40, 3, 0, 1, 0]),
            Err(DecodeError::TrailingBytes)
        );
        assert_eq!(
            decode_all(&[0x42, 2, 0, 1]),
            Err(DecodeError::ReservedBits {
                packet_type: PUBACK
            })
        );
    }

    #[test]
    fn subscribe_has_the_reserved_flags_0010_and_a_qos_byte_per_filter() {
        check(
            Packet::Subscribe {
                packet_id: 10,
                filters: vec![
                    ("a/+".into(), QoS::AtLeastOnce),
                    ("#".into(), QoS::AtMostOnce),
                ],
            },
            &[0x82, 12, 0, 10, 0, 3, b'a', b'/', b'+', 1, 0, 1, b'#', 0],
        );
        assert_eq!(
            decode_all(&[0x80, 6, 0, 10, 0, 1, b'a', 0]),
            Err(DecodeError::ReservedBits {
                packet_type: SUBSCRIBE
            })
        );
        assert_eq!(
            decode_all(&[0x82, 6, 0, 10, 0, 1, b'a', 4]),
            Err(DecodeError::ReservedBits {
                packet_type: SUBSCRIBE
            })
        );
        assert_eq!(
            decode_all(&[0x82, 6, 0, 10, 0, 1, b'a', 2]),
            Err(DecodeError::QoS2)
        );
        assert_eq!(
            decode_all(&[0x82, 2, 0, 10]),
            Err(DecodeError::EmptyPayload)
        );
        assert_eq!(
            decode_all(&[0x82, 5, 0, 10, 0, 1, b'a']),
            Err(DecodeError::Truncated)
        );
        assert_eq!(
            decode_all(&[0x82, 7, 0, 10, 0, 2, b'#', b'a', 0]),
            Err(DecodeError::Topic(TopicError::BadWildcard))
        );
    }

    #[test]
    fn suback_has_a_return_code_per_filter_with_0x80_for_failure() {
        check(
            Packet::SubAck {
                packet_id: 10,
                results: vec![Some(QoS::AtLeastOnce), None, Some(QoS::AtMostOnce)],
            },
            &[0x90, 5, 0, 10, 1, 0x80, 0],
        );
        assert_eq!(decode_all(&[0x90, 3, 0, 10, 2]), Err(DecodeError::QoS2));
        assert_eq!(
            decode_all(&[0x90, 3, 0, 10, 3]),
            Err(DecodeError::BadReturnCode)
        );
        assert_eq!(
            decode_all(&[0x90, 2, 0, 10]),
            Err(DecodeError::EmptyPayload)
        );
    }

    #[test]
    fn unsubscribe_has_the_reserved_flags_0010_and_filters_only() {
        check(
            Packet::Unsubscribe {
                packet_id: 3,
                filters: vec!["a/b".into(), "c/#".into()],
            },
            &[
                0xa2, 12, 0, 3, 0, 3, b'a', b'/', b'b', 0, 3, b'c', b'/', b'#',
            ],
        );
        assert_eq!(decode_all(&[0xa2, 2, 0, 3]), Err(DecodeError::EmptyPayload));
        assert_eq!(
            decode_all(&[0xa0, 5, 0, 3, 0, 1, b'a']),
            Err(DecodeError::ReservedBits {
                packet_type: UNSUBSCRIBE
            })
        );
    }

    #[test]
    fn the_packets_without_a_body_are_two_bytes() {
        check(Packet::PingReq, &[0xc0, 0]);
        check(Packet::PingResp, &[0xd0, 0]);
        check(Packet::Disconnect, &[0xe0, 0]);
        assert_eq!(decode_all(&[0xd0, 1, 0]), Err(DecodeError::TrailingBytes));
        assert_eq!(
            decode_all(&[0xc1, 0]),
            Err(DecodeError::ReservedBits {
                packet_type: PINGREQ
            })
        );
    }

    #[test]
    fn errors_and_return_codes_say_what_they_are() {
        assert_eq!(
            ConnectReturnCode::NotAuthorized.to_string(),
            "not authorized"
        );
        assert_eq!(
            TopicError::Wildcard.to_string(),
            "a wildcard in a topic name"
        );
        assert_eq!(
            DecodeError::TooLarge {
                length: 300,
                limit: 256
            }
            .to_string(),
            "a packet of 300 bytes, over the limit of 256"
        );
        assert_eq!(
            DecodeError::Topic(TopicError::Empty).to_string(),
            "an empty topic"
        );
        assert_eq!(
            EncodeError::PasswordWithoutUsername.to_string(),
            "a password without a user name"
        );
        assert_eq!(
            EncodeError::Topic(TopicError::BadWildcard).to_string(),
            "a wildcard out of place in a topic filter"
        );
    }

    #[test]
    fn reserved_and_qos_2_packet_types_are_errors() {
        assert_eq!(
            decode_all(&[0x00, 0]),
            Err(DecodeError::ReservedPacketType(0))
        );
        assert_eq!(
            decode_all(&[0xf0, 0]),
            Err(DecodeError::ReservedPacketType(15))
        );
        // The type is what's wrong, whatever the flags say.
        assert_eq!(
            decode_all(&[0x01, 0]),
            Err(DecodeError::ReservedPacketType(0))
        );
        assert_eq!(
            decode_all(&[0xf3, 0]),
            Err(DecodeError::ReservedPacketType(15))
        );
        for first in [0x50, 0x62, 0x70] {
            assert_eq!(decode_all(&[first, 2, 0, 1]), Err(DecodeError::QoS2));
        }
    }

    #[test]
    fn the_remaining_length_takes_one_to_four_bytes() {
        // 2.2.3's table: the first and last values of each length.
        let cases: [(usize, &[u8]); 8] = [
            (0, &[0x00]),
            (127, &[0x7f]),
            (128, &[0x80, 0x01]),
            (16_383, &[0xff, 0x7f]),
            (16_384, &[0x80, 0x80, 0x01]),
            (2_097_151, &[0xff, 0xff, 0x7f]),
            (2_097_152, &[0x80, 0x80, 0x80, 0x01]),
            (268_435_455, &[0xff, 0xff, 0xff, 0x7f]),
        ];
        for (length, encoded) in cases {
            let mut out = Vec::new();
            put_remaining_length(&mut out, length);
            assert_eq!(out, encoded, "length {length}");
            // The reader gets the same length back: one under it is over
            // the limit, and at the limit it waits for the packet's bytes.
            // (Length 0 is a whole packet already: a PUBLISH too short.)
            let mut header = vec![0x30];
            header.extend_from_slice(encoded);
            if length > 0 {
                assert_eq!(Packet::decode(&header, length), Ok(None), "{length}");
                assert_eq!(
                    Packet::decode(&header, length - 1),
                    Err(DecodeError::TooLarge {
                        length,
                        limit: length - 1
                    })
                );
            }
        }
        // And through whole packets, up to three bytes of length.
        for length in [3, 127, 128, 16_383, 16_384, 2_097_152] {
            let p = Publish {
                topic: "t".into(),
                qos: QoS::AtMostOnce,
                packet_id: None,
                retain: false,
                dup: false,
                payload: vec![0; length - 3],
            };
            let bytes = Packet::Publish(p.clone()).to_bytes().unwrap();
            let (packet, used) = Packet::decode(&bytes, MAX_REMAINING_LENGTH)
                .unwrap()
                .unwrap();
            assert_eq!(used, bytes.len());
            assert_eq!(packet, Packet::Publish(p));
        }
    }

    #[test]
    fn a_packet_past_the_largest_remaining_length_cant_be_written() {
        // A QoS 0 PUBLISH on "t" has three bytes of body before its
        // payload, so this one's body is exactly the largest remaining
        // length four bytes can carry (2.2.3).
        let mut packet = Packet::Publish(Publish {
            topic: "t".into(),
            qos: QoS::AtMostOnce,
            packet_id: None,
            retain: false,
            dup: false,
            payload: vec![0; MAX_REMAINING_LENGTH - 3],
        });
        let mut out = Vec::new();
        packet.encode(&mut out).unwrap();
        assert_eq!(out[..5], [0x30, 0xff, 0xff, 0xff, 0x7f]);
        assert_eq!(out.len(), 5 + MAX_REMAINING_LENGTH);
        drop(out);
        // One byte more needs a fifth byte of length, which no reader takes.
        let Packet::Publish(publish) = &mut packet else {
            unreachable!()
        };
        publish.payload.push(0);
        let mut out = vec![1, 2, 3];
        assert_eq!(packet.encode(&mut out), Err(EncodeError::TooLarge));
        assert_eq!(out, [1, 2, 3], "nothing written");
    }

    #[test]
    fn a_remaining_length_past_four_bytes_is_an_error() {
        assert_eq!(
            Packet::decode(&[0x30, 0xff, 0xff, 0xff, 0xff, 0x01], usize::MAX),
            Err(DecodeError::RemainingLengthTooLong)
        );
        assert_eq!(
            Packet::decode(&[0x30, 0x80, 0x80, 0x80, 0x80], usize::MAX),
            Err(DecodeError::RemainingLengthTooLong)
        );
    }

    #[test]
    fn a_remaining_length_over_the_limit_is_an_error_before_the_bytes_come() {
        assert_eq!(
            Packet::decode(&[0x30, 0x81, 0x01], 128),
            Err(DecodeError::TooLarge {
                length: 129,
                limit: 128
            })
        );
        assert_eq!(Packet::decode(&[0x30, 0x80, 0x01], 128), Ok(None));
    }

    #[test]
    fn a_packet_cut_short_is_incomplete_until_its_last_byte() {
        let bytes = Packet::Publish(publish(QoS::AtLeastOnce, Some(9)))
            .to_bytes()
            .unwrap();
        for end in 0..bytes.len() {
            assert_eq!(Packet::decode(&bytes[..end], LIMIT), Ok(None), "{end}");
        }
        let mut two = bytes.clone();
        two.extend_from_slice(&[0xd0, 0]);
        let (packet, used) = Packet::decode(&two, LIMIT).unwrap().unwrap();
        assert_eq!(packet, Packet::Publish(publish(QoS::AtLeastOnce, Some(9))));
        assert_eq!(used, bytes.len());
        assert_eq!(
            Packet::decode(&two[used..], LIMIT),
            Ok(Some((Packet::PingResp, 2)))
        );
    }

    #[test]
    fn topic_names_and_filters_follow_the_wildcard_rules() {
        assert_eq!(check_topic("spBv1.0/g/NBIRTH/n"), Ok(()));
        assert_eq!(check_topic("/"), Ok(()));
        assert_eq!(check_topic(""), Err(TopicError::Empty));
        assert_eq!(check_topic("a/+/b"), Err(TopicError::Wildcard));
        assert_eq!(check_topic("#"), Err(TopicError::Wildcard));
        for good in [
            "#",
            "+",
            "a/#",
            "+/+",
            "/+",
            "a//b",
            "a/+/c",
            "spBv1.0/STATE/h",
        ] {
            assert_eq!(check_filter(good), Ok(()), "{good}");
        }
        for bad in ["a#", "a/#/b", "#/", "a+", "+a/b", "a/b+", "##"] {
            assert_eq!(check_filter(bad), Err(TopicError::BadWildcard), "{bad}");
        }
        assert_eq!(check_filter(""), Err(TopicError::Empty));
    }

    #[test]
    fn a_subscription_that_breaks_the_rules_cant_be_written() {
        assert_eq!(
            Packet::Subscribe {
                packet_id: 1,
                filters: vec![]
            }
            .to_bytes(),
            Err(EncodeError::EmptyPayload)
        );
        assert_eq!(
            Packet::Subscribe {
                packet_id: 1,
                filters: vec![("a/#/b".into(), QoS::AtMostOnce)]
            }
            .to_bytes(),
            Err(EncodeError::Topic(TopicError::BadWildcard))
        );
        assert_eq!(
            Packet::Unsubscribe {
                packet_id: 0,
                filters: vec!["a".into()]
            }
            .to_bytes(),
            Err(EncodeError::ZeroPacketId)
        );
    }

    #[test]
    fn a_failed_encode_leaves_the_buffer_as_it_was() {
        let mut out = vec![1, 2, 3];
        let bad = Packet::Publish(publish(QoS::AtLeastOnce, None));
        assert!(bad.encode(&mut out).is_err());
        assert_eq!(out, [1, 2, 3]);
    }
}
