//! The parts of Sparkplug B's `Payload` message this crate uses, encoded and
//! decoded by hand in the protobuf wire format.
//!
//! The schema is the published one, Eclipse Tahu's `sparkplug_b.proto`,
//! which the Sparkplug 3.0 specification refers to; the field numbers below
//! are checked against it. A payload is a timestamp, a list of metrics and
//! a sequence number, and a metric is a name, an alias, a timestamp, a
//! datatype, two flags and one value. Of the values, this crate uses the
//! four its datatypes need: `int_value` (32-bit and narrower integers),
//! `long_value` (64-bit integers), `boolean_value` and `string_value`.
//!
//! Decoding follows protobuf's rules for a reader that knows only part of a
//! schema. A field it doesn't use (the payload's `uuid` and `body`, a
//! metric's metadata, properties, `is_transient`, or a float, double, bytes,
//! dataset, template or extension value) is skipped, whatever its wire type,
//! and so is a field number the schema doesn't have. When a field comes twice, the
//! last one counts. Input that isn't protobuf (a truncated field, a varint
//! over ten bytes, a length past the end, a string that isn't UTF-8, a field
//! numbered 0, a known field with the wrong wire type, or an unmatched
//! group) is an error. Nothing in here panics on any input.

use std::fmt;

/// One Sparkplug B payload, as far as this crate reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Payload {
    /// Milliseconds since the Unix epoch.
    pub timestamp: Option<u64>,
    pub metrics: Vec<Metric>,
    /// The message's sequence number, 0 to 255 in Sparkplug.
    pub seq: Option<u64>,
}

/// One metric.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metric {
    pub name: Option<String>,
    pub alias: Option<u64>,
    /// Milliseconds since the Unix epoch.
    pub timestamp: Option<u64>,
    /// A Sparkplug datatype number: see [`crate::metrics::DataType`].
    pub datatype: Option<u32>,
    /// Encoded only when true.
    pub is_historical: bool,
    /// Encoded only when true.
    pub is_null: bool,
    pub value: Option<Value>,
}

/// A metric's value, in the protobuf field it travels in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// `int_value`: Int8 to Int32 as their two's complement bits, and UInt8
    /// to UInt32.
    Int(u32),
    /// `long_value`: Int64 as its two's complement bits, UInt64 and
    /// DateTime.
    Long(u64),
    Boolean(bool),
    String(String),
}

/// Why a payload couldn't be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ends inside a field.
    Truncated,
    /// A varint runs past ten bytes, or past 64 bits.
    VarintTooLong,
    /// A field numbered 0, or past protobuf's 2^29 - 1.
    BadFieldNumber,
    /// A wire type protobuf doesn't define (6 or 7).
    BadWireType,
    /// A field this crate reads, sent with another wire type than the
    /// schema's.
    WrongWireType { field: u32 },
    /// A length-delimited field longer than what's left of its message.
    LengthPastEnd,
    /// A string that isn't UTF-8.
    NotUtf8,
    /// A group's end without its start, a start without its end, or groups
    /// nested deeper than [`MAX_GROUP_DEPTH`].
    BadGroup,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("the payload ends inside a field"),
            Self::VarintTooLong => f.write_str("a varint runs past 64 bits"),
            Self::BadFieldNumber => f.write_str("a field number outside 1 to 2^29 - 1"),
            Self::BadWireType => f.write_str("a wire type protobuf doesn't define"),
            Self::WrongWireType { field } => {
                write!(f, "field {field} with the wrong wire type")
            }
            Self::LengthPastEnd => f.write_str("a length past the end of its message"),
            Self::NotUtf8 => f.write_str("a string that isn't UTF-8"),
            Self::BadGroup => f.write_str("a group that doesn't close, or nests too deep"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// How deep unknown groups may nest before the input counts as malformed.
/// Groups are a deprecated protobuf feature that Sparkplug never uses; they
/// are skipped only so that the rule "unknown fields are skipped" has no
/// exception.
pub const MAX_GROUP_DEPTH: u32 = 16;

// Wire types.
const VARINT: u8 = 0;
const I64: u8 = 1;
const LEN: u8 = 2;
const START_GROUP: u8 = 3;
const END_GROUP: u8 = 4;
const I32: u8 = 5;

// Payload's fields.
const PAYLOAD_TIMESTAMP: u32 = 1;
const PAYLOAD_METRICS: u32 = 2;
const PAYLOAD_SEQ: u32 = 3;

// Metric's fields.
const METRIC_NAME: u32 = 1;
const METRIC_ALIAS: u32 = 2;
const METRIC_TIMESTAMP: u32 = 3;
const METRIC_DATATYPE: u32 = 4;
const METRIC_IS_HISTORICAL: u32 = 5;
const METRIC_IS_NULL: u32 = 7;
const METRIC_INT_VALUE: u32 = 10;
const METRIC_LONG_VALUE: u32 = 11;
const METRIC_BOOLEAN_VALUE: u32 = 14;
const METRIC_STRING_VALUE: u32 = 15;

impl Payload {
    /// The payload in protobuf's wire format, fields in number order, the
    /// way protobuf's own encoders write them.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(timestamp) = self.timestamp {
            put_varint_field(&mut out, PAYLOAD_TIMESTAMP, timestamp);
        }
        for metric in &self.metrics {
            let body = metric.encode();
            put_key(&mut out, PAYLOAD_METRICS, LEN);
            put_varint(&mut out, body.len() as u64);
            out.extend_from_slice(&body);
        }
        if let Some(seq) = self.seq {
            put_varint_field(&mut out, PAYLOAD_SEQ, seq);
        }
        out
    }

    /// Reads a payload. Fields it doesn't use are skipped; input that isn't
    /// protobuf is an error.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut payload = Self::default();
        let mut reader = Reader::new(bytes);
        while let Some((field, wire)) = reader.key()? {
            match field {
                PAYLOAD_TIMESTAMP => payload.timestamp = Some(reader.varint_for(field, wire)?),
                PAYLOAD_METRICS => {
                    let body = reader.bytes_for(field, wire)?;
                    payload.metrics.push(Metric::decode(body)?);
                }
                PAYLOAD_SEQ => payload.seq = Some(reader.varint_for(field, wire)?),
                _ => reader.skip(field, wire)?,
            }
        }
        Ok(payload)
    }
}

impl Metric {
    /// Whether this is the metric with `name` and `alias` (None for a
    /// metric with no alias, such as `bdSeq`). The one rule every reader in
    /// this crate uses: a metric that gives a name is known by it, and if it
    /// gives an alias as well, the alias must be that name's; one that gives
    /// only an alias is known by the alias. A name and an alias that
    /// disagree make it no metric at all, rather than whichever one a
    /// reader happens to look at first.
    pub fn refers_to(&self, name: &str, alias: Option<u64>) -> bool {
        match (&self.name, self.alias) {
            (Some(text), given) => text == name && (given.is_none() || given == alias),
            (None, Some(given)) => Some(given) == alias,
            (None, None) => false,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(name) = &self.name {
            put_bytes_field(&mut out, METRIC_NAME, name.as_bytes());
        }
        if let Some(alias) = self.alias {
            put_varint_field(&mut out, METRIC_ALIAS, alias);
        }
        if let Some(timestamp) = self.timestamp {
            put_varint_field(&mut out, METRIC_TIMESTAMP, timestamp);
        }
        if let Some(datatype) = self.datatype {
            put_varint_field(&mut out, METRIC_DATATYPE, u64::from(datatype));
        }
        if self.is_historical {
            put_varint_field(&mut out, METRIC_IS_HISTORICAL, 1);
        }
        if self.is_null {
            put_varint_field(&mut out, METRIC_IS_NULL, 1);
        }
        match &self.value {
            Some(Value::Int(value)) => {
                put_varint_field(&mut out, METRIC_INT_VALUE, u64::from(*value));
            }
            Some(Value::Long(value)) => put_varint_field(&mut out, METRIC_LONG_VALUE, *value),
            Some(Value::Boolean(value)) => {
                put_varint_field(&mut out, METRIC_BOOLEAN_VALUE, u64::from(*value));
            }
            Some(Value::String(value)) => {
                put_bytes_field(&mut out, METRIC_STRING_VALUE, value.as_bytes());
            }
            None => {}
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut metric = Self::default();
        let mut reader = Reader::new(bytes);
        while let Some((field, wire)) = reader.key()? {
            match field {
                METRIC_NAME => metric.name = Some(string(reader.bytes_for(field, wire)?)?),
                METRIC_ALIAS => metric.alias = Some(reader.varint_for(field, wire)?),
                METRIC_TIMESTAMP => metric.timestamp = Some(reader.varint_for(field, wire)?),
                // uint32 fields: protobuf keeps the low 32 bits of a wider
                // varint.
                METRIC_DATATYPE => metric.datatype = Some(reader.varint_for(field, wire)? as u32),
                METRIC_IS_HISTORICAL => metric.is_historical = reader.varint_for(field, wire)? != 0,
                METRIC_IS_NULL => metric.is_null = reader.varint_for(field, wire)? != 0,
                METRIC_INT_VALUE => {
                    metric.value = Some(Value::Int(reader.varint_for(field, wire)? as u32));
                }
                METRIC_LONG_VALUE => {
                    metric.value = Some(Value::Long(reader.varint_for(field, wire)?));
                }
                METRIC_BOOLEAN_VALUE => {
                    metric.value = Some(Value::Boolean(reader.varint_for(field, wire)? != 0));
                }
                METRIC_STRING_VALUE => {
                    metric.value = Some(Value::String(string(reader.bytes_for(field, wire)?)?));
                }
                // The value fields this crate doesn't use are one oneof with
                // the ones it does, so one of them replaces a value read
                // before it, as protobuf's last-one-wins rule says.
                12 | 13 | 16..=19 => {
                    reader.skip(field, wire)?;
                    metric.value = None;
                }
                _ => reader.skip(field, wire)?,
            }
        }
        Ok(metric)
    }
}

fn string(bytes: &[u8]) -> Result<String, DecodeError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::NotUtf8)
}

fn put_key(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, (u64::from(field) << 3) | u64::from(wire));
}

fn put_varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    put_key(out, field, VARINT);
    put_varint(out, value);
}

fn put_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    put_key(out, field, LEN);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Appends `value` as a protobuf varint: seven bits a byte, low bits first,
/// the top bit set on every byte but the last.
pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7F) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn varint(&mut self) -> Result<u64, DecodeError> {
        let mut value = 0u64;
        for i in 0..10 {
            let (&byte, rest) = self.bytes.split_first().ok_or(DecodeError::Truncated)?;
            self.bytes = rest;
            // The tenth byte holds bit 63 only.
            if i == 9 && byte > 1 {
                return Err(DecodeError::VarintTooLong);
            }
            value |= u64::from(byte & 0x7F) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(DecodeError::VarintTooLong)
    }

    /// The next field's number and wire type, or None at the end.
    fn key(&mut self) -> Result<Option<(u32, u8)>, DecodeError> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        let key = self.varint()?;
        let field = key >> 3;
        if field == 0 || field > (1 << 29) - 1 {
            return Err(DecodeError::BadFieldNumber);
        }
        let wire = (key & 7) as u8;
        if wire > I32 {
            return Err(DecodeError::BadWireType);
        }
        Ok(Some((field as u32, wire)))
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        if len > self.bytes.len() {
            return Err(DecodeError::Truncated);
        }
        let (taken, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Ok(taken)
    }

    fn length_delimited(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = self.varint()?;
        if len > self.bytes.len() as u64 {
            return Err(DecodeError::LengthPastEnd);
        }
        self.take(len as usize)
    }

    fn varint_for(&mut self, field: u32, wire: u8) -> Result<u64, DecodeError> {
        if wire != VARINT {
            return Err(DecodeError::WrongWireType { field });
        }
        self.varint()
    }

    fn bytes_for(&mut self, field: u32, wire: u8) -> Result<&'a [u8], DecodeError> {
        if wire != LEN {
            return Err(DecodeError::WrongWireType { field });
        }
        self.length_delimited()
    }

    /// Skips one field this crate doesn't read, whatever its wire type.
    fn skip(&mut self, field: u32, wire: u8) -> Result<(), DecodeError> {
        match wire {
            VARINT => self.varint().map(drop),
            I64 => self.take(8).map(drop),
            LEN => self.length_delimited().map(drop),
            I32 => self.take(4).map(drop),
            START_GROUP => self.skip_group(field),
            // An end with no start: a group's own end is read by
            // skip_group.
            _ => Err(DecodeError::BadGroup),
        }
    }

    /// Skips a group's fields through the end that matches its start,
    /// keeping a stack of open groups rather than recursing.
    fn skip_group(&mut self, field: u32) -> Result<(), DecodeError> {
        let mut open = vec![field];
        while let Some(&innermost) = open.last() {
            let (field, wire) = self.key()?.ok_or(DecodeError::BadGroup)?;
            match wire {
                START_GROUP => {
                    if open.len() as u32 >= MAX_GROUP_DEPTH {
                        return Err(DecodeError::BadGroup);
                    }
                    open.push(field);
                }
                END_GROUP => {
                    if field != innermost {
                        return Err(DecodeError::BadGroup);
                    }
                    open.pop();
                }
                _ => self.skip(field, wire)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(&mut out, value);
        out
    }

    fn key(field: u32, wire: u8) -> Vec<u8> {
        varint((u64::from(field) << 3) | u64::from(wire))
    }

    fn metric(name: &str, value: Value) -> Metric {
        Metric {
            name: Some(name.into()),
            value: Some(value),
            ..Metric::default()
        }
    }

    #[test]
    fn a_metric_is_known_by_its_name_or_its_alias_never_by_a_pair_that_disagree() {
        let given = |name: Option<&str>, alias: Option<u64>| Metric {
            name: name.map(Into::into),
            alias,
            ..Metric::default()
        };
        // By name alone, by alias alone, and by both when they agree.
        assert!(given(Some("Telemetry/Ack"), None).refers_to("Telemetry/Ack", Some(2)));
        assert!(given(None, Some(2)).refers_to("Telemetry/Ack", Some(2)));
        assert!(given(Some("Telemetry/Ack"), Some(2)).refers_to("Telemetry/Ack", Some(2)));
        // A metric with no alias goes by name alone.
        assert!(given(Some("bdSeq"), None).refers_to("bdSeq", None));
        assert!(!given(None, Some(2)).refers_to("bdSeq", None));
        // Not by another name, or another alias.
        assert!(!given(Some("Telemetry/Ack"), None).refers_to("Telemetry/Ac", Some(2)));
        assert!(!given(None, Some(3)).refers_to("Telemetry/Ack", Some(2)));
        // A name and an alias that disagree are neither metric.
        let disagreeing = given(Some("Telemetry/Ack"), Some(3));
        assert!(!disagreeing.refers_to("Telemetry/Ack", Some(2)));
        assert!(!disagreeing.refers_to("Site/boot_nonce", Some(3)));
        assert!(!given(Some("bdSeq"), Some(3)).refers_to("bdSeq", None));
        // And a metric that gives neither is no metric.
        assert!(!given(None, None).refers_to("bdSeq", None));
        assert!(!given(None, None).refers_to("Telemetry/Ack", Some(2)));
    }

    #[test]
    fn a_varint_is_seven_bits_a_byte_low_bits_first() {
        assert_eq!(varint(0), [0x00]);
        assert_eq!(varint(1), [0x01]);
        assert_eq!(varint(127), [0x7F]);
        assert_eq!(varint(128), [0x80, 0x01]);
        assert_eq!(varint(300), [0xAC, 0x02]);
        assert_eq!(
            varint(u64::MAX),
            [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]
        );
        for value in [0, 1, 127, 128, 300, 1 << 35, u64::MAX - 1, u64::MAX] {
            assert_eq!(Reader::new(&varint(value)).varint(), Ok(value));
        }
    }

    #[test]
    fn an_empty_payload_is_no_bytes_and_reads_back() {
        assert_eq!(Payload::default().encode(), b"");
        assert_eq!(Payload::decode(b""), Ok(Payload::default()));
    }

    #[test]
    fn a_payloads_fields_go_in_number_order() {
        let payload = Payload {
            timestamp: Some(1),
            metrics: vec![metric("a", Value::Boolean(true))],
            seq: Some(2),
        };
        // timestamp (1), metrics (2), seq (3).
        let expected = [
            0x08, 0x01, 0x12, 0x05, 0x0A, 0x01, b'a', 0x70, 0x01, 0x18, 0x02,
        ];
        assert_eq!(payload.encode(), expected);
        assert_eq!(Payload::decode(&expected), Ok(payload));
    }

    #[test]
    fn each_value_goes_in_its_own_field() {
        for (value, field) in [
            (Value::Int(7), METRIC_INT_VALUE),
            (Value::Long(7), METRIC_LONG_VALUE),
            (Value::Boolean(true), METRIC_BOOLEAN_VALUE),
        ] {
            let m = Metric {
                value: Some(value),
                ..Metric::default()
            };
            let mut expected = key(field, VARINT);
            expected.push(if field == METRIC_BOOLEAN_VALUE { 1 } else { 7 });
            assert_eq!(m.encode(), expected);
        }
        let m = metric("n", Value::String("hi".into()));
        let mut expected = vec![0x0A, 0x01, b'n'];
        expected.extend(key(METRIC_STRING_VALUE, LEN));
        expected.extend([2, b'h', b'i']);
        assert_eq!(m.encode(), expected);
    }

    #[test]
    fn a_negative_int32_travels_as_its_32_bits_in_five_bytes() {
        let m = Metric {
            value: Some(Value::Int(-1i32 as u32)),
            ..Metric::default()
        };
        assert_eq!(m.encode(), [0x50, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F]);
        // A writer that sign-extends to 64 bits, as protobuf does for int32,
        // still reads back as the same 32 bits.
        let mut wide = key(METRIC_INT_VALUE, VARINT);
        wide.extend(varint(u64::MAX));
        assert_eq!(
            Metric::decode(&wide).unwrap().value,
            Some(Value::Int(u32::MAX))
        );
    }

    #[test]
    fn flags_are_written_only_when_true() {
        let mut m = Metric::default();
        assert_eq!(m.encode(), b"");
        m.is_historical = true;
        m.is_null = true;
        assert_eq!(m.encode(), [0x28, 0x01, 0x38, 0x01]);
        assert_eq!(Metric::decode(&[0x28, 0x01, 0x38, 0x01]), Ok(m));
        // A false flag that is written anyway reads back as false.
        assert_eq!(Metric::decode(&[0x28, 0x00]), Ok(Metric::default()));
    }

    #[test]
    fn fields_this_crate_doesnt_use_are_skipped_whatever_their_wire_type() {
        let mut bytes = Vec::new();
        bytes.extend(key(4, LEN)); // the payload's uuid
        bytes.extend([3, b'a', b'b', b'c']);
        bytes.extend(key(99, VARINT));
        bytes.extend(varint(u64::MAX));
        bytes.extend(key(100, I64));
        bytes.extend([0; 8]);
        bytes.extend(key(101, I32));
        bytes.extend([0; 4]);
        bytes.extend(key(102, START_GROUP));
        bytes.extend(key(1, VARINT));
        bytes.push(5);
        bytes.extend(key(7, START_GROUP));
        bytes.extend(key(7, END_GROUP));
        bytes.extend(key(102, END_GROUP));
        bytes.extend([0x18, 0x09]); // seq 9
        assert_eq!(
            Payload::decode(&bytes),
            Ok(Payload {
                seq: Some(9),
                ..Payload::default()
            })
        );
    }

    #[test]
    fn a_value_this_crate_doesnt_use_replaces_one_read_before_it() {
        // Every other member of the value oneof in Tahu's sparkplug_b.proto:
        // float (12), double (13), bytes (16), dataset (17), template (18)
        // and extension (19), each in its own wire format.
        let unused: [(u32, u8, &[u8]); 6] = [
            (12, I32, &[0; 4]),
            (13, I64, &[0; 8]),
            (16, LEN, &[1, 0xFF]),
            (17, LEN, &[2, 0x08, 0x01]),
            (18, LEN, &[0]),
            (19, LEN, &[0]),
        ];
        for (field, wire, body) in unused {
            let mut bytes = key(METRIC_INT_VALUE, VARINT);
            bytes.push(3);
            bytes.extend(key(field, wire));
            bytes.extend(body);
            assert_eq!(Metric::decode(&bytes).unwrap().value, None, "field {field}");
            bytes.extend(key(METRIC_LONG_VALUE, VARINT));
            bytes.push(4);
            assert_eq!(
                Metric::decode(&bytes).unwrap().value,
                Some(Value::Long(4)),
                "field {field}"
            );
        }
    }

    #[test]
    fn the_field_numbers_are_the_published_schemas() {
        // Eclipse Tahu's sparkplug_b.proto: Payload and Metric.
        assert_eq!((PAYLOAD_TIMESTAMP, PAYLOAD_METRICS, PAYLOAD_SEQ), (1, 2, 3));
        assert_eq!(
            [
                METRIC_NAME,
                METRIC_ALIAS,
                METRIC_TIMESTAMP,
                METRIC_DATATYPE,
                METRIC_IS_HISTORICAL,
                METRIC_IS_NULL,
                METRIC_INT_VALUE,
                METRIC_LONG_VALUE,
                METRIC_BOOLEAN_VALUE,
                METRIC_STRING_VALUE,
            ],
            [1, 2, 3, 4, 5, 7, 10, 11, 14, 15]
        );
    }

    #[test]
    fn a_field_that_comes_twice_keeps_the_last() {
        let bytes = [0x08, 0x01, 0x08, 0x02, 0x18, 0x05, 0x18, 0x06];
        let payload = Payload::decode(&bytes).unwrap();
        assert_eq!((payload.timestamp, payload.seq), (Some(2), Some(6)));
    }

    #[test]
    fn input_that_isnt_protobuf_is_an_error() {
        use DecodeError::*;
        let cases: &[(&[u8], DecodeError)] = &[
            (&[0x08], Truncated),
            (&[0x08, 0x80], Truncated),
            (
                &[
                    0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x02,
                ],
                VarintTooLong,
            ),
            (
                &[
                    0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x81, 0x00,
                ],
                VarintTooLong,
            ),
            (&[0x00, 0x00], BadFieldNumber),
            (&[0x0E], BadWireType),
            (&[0x0F], BadWireType),
            (&[0x0A, 0x00], WrongWireType { field: 1 }),
            (&[0x10, 0x00], WrongWireType { field: 2 }),
            (&[0x12, 0x05, 0x08], LengthPastEnd),
            (&[0x22, 0x05, 0x08], LengthPastEnd),
            (&[0x12, 0x03, 0x0A, 0x01, 0xFF], NotUtf8),
            (&[0x12, 0x02, 0x50, 0x80], Truncated),
            (&[0x12, 0x01, 0x0E], BadWireType),
            (&[0x12, 0x01, 0x52], WrongWireType { field: 10 }),
            (&[0x24], BadGroup),
            (&[0x23], BadGroup),
            (&[0x23, 0x2C], BadGroup),
            (&[0x31, 0x00, 0x00], Truncated),
            (&[0x35, 0x00], Truncated),
        ];
        for (bytes, error) in cases {
            assert_eq!(Payload::decode(bytes), Err(*error), "{bytes:02x?}");
        }
    }

    #[test]
    fn field_numbers_run_from_1_to_2_pow_29_minus_1_and_no_further() {
        let largest = (1u32 << 29) - 1;
        let mut unknown = key(largest, VARINT);
        unknown.push(0x00);
        assert_eq!(Payload::decode(&unknown), Ok(Payload::default()));
        for field in [1u64 << 29, (1 << 29) + 1, 1 << 32] {
            let mut bytes = varint(field << 3);
            bytes.push(0x00);
            assert_eq!(
                Payload::decode(&bytes),
                Err(DecodeError::BadFieldNumber),
                "field {field}"
            );
        }
    }

    #[test]
    fn groups_nested_past_the_limit_are_an_error_not_a_stack_overflow() {
        let mut bytes = Vec::new();
        for _ in 0..MAX_GROUP_DEPTH {
            bytes.extend(key(9, START_GROUP));
        }
        let mut closed = bytes.clone();
        for _ in 0..MAX_GROUP_DEPTH {
            closed.extend(key(9, END_GROUP));
        }
        assert_eq!(Payload::decode(&closed), Ok(Payload::default()));
        bytes.extend(key(9, START_GROUP));
        assert_eq!(Payload::decode(&bytes), Err(DecodeError::BadGroup));
        let deep = key(9, START_GROUP).repeat(100_000);
        assert_eq!(Payload::decode(&deep), Err(DecodeError::BadGroup));
    }

    #[test]
    fn errors_say_what_was_wrong() {
        assert_eq!(
            DecodeError::WrongWireType { field: 4 }.to_string(),
            "field 4 with the wrong wire type"
        );
        assert_eq!(
            DecodeError::NotUtf8.to_string(),
            "a string that isn't UTF-8"
        );
    }
}
