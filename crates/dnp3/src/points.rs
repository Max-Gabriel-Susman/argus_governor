//! The outstation's points and how they go on the wire.
//!
//! Three kinds of point, each with the one variation this outstation sends
//! for its current value and for its events:
//!
//! | Kind | Current value (class 0) | Event |
//! | --- | --- | --- |
//! | Binary input | group 1 variation 2, the flags with the state in bit 7 | group 2 variation 2, the same with a time |
//! | Analog input | group 30 variation 5, the flags and a 32-bit float | group 32 variation 7, the same with a time |
//! | Counter | group 20 variation 1, the flags and a 32-bit count | group 22 variation 5, the same with a time |
//!
//! A time is milliseconds since 1970-01-01 UTC in six octets, low byte
//! first. Floats are IEEE 754 single precision, low byte first.

/// The flag bits every point has. Bits 5 and 6 differ by kind and aren't
/// used here; bit 7 is a binary input's state.
pub mod flags {
    pub const ONLINE: u8 = 0x01;
    pub const RESTART: u8 = 0x02;
    pub const COMM_LOST: u8 = 0x04;
    pub const REMOTE_FORCED: u8 = 0x08;
    pub const LOCAL_FORCED: u8 = 0x10;
    /// A binary input's state, in its flags octet.
    pub const STATE: u8 = 0x80;
}

/// The event classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    One,
    Two,
    Three,
}

impl Class {
    pub const ALL: [Class; 3] = [Class::One, Class::Two, Class::Three];

    /// 0, 1 or 2, to index per-class settings.
    pub fn index(self) -> usize {
        match self {
            Class::One => 0,
            Class::Two => 1,
            Class::Three => 2,
        }
    }

    /// The variation of group 60 that names the class: 2, 3 or 4.
    pub fn variation(self) -> u8 {
        self.index() as u8 + 2
    }

    pub fn from_variation(variation: u8) -> Option<Class> {
        match variation {
            2 => Some(Class::One),
            3 => Some(Class::Two),
            4 => Some(Class::Three),
            _ => None,
        }
    }
}

/// A point's value, which also says its kind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Binary(bool),
    Analog(f32),
    Counter(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Binary,
    Analog,
    Counter,
}

impl Value {
    pub fn kind(self) -> Kind {
        match self {
            Value::Binary(_) => Kind::Binary,
            Value::Analog(_) => Kind::Analog,
            Value::Counter(_) => Kind::Counter,
        }
    }
}

impl Kind {
    /// The group and variation of a current value.
    pub fn static_object(self) -> (u8, u8) {
        match self {
            Kind::Binary => (1, 2),
            Kind::Analog => (30, 5),
            Kind::Counter => (20, 1),
        }
    }

    /// The group and variation of an event.
    pub fn event_object(self) -> (u8, u8) {
        match self {
            Kind::Binary => (2, 2),
            Kind::Analog => (32, 7),
            Kind::Counter => (22, 5),
        }
    }

    /// The kind whose current values a group holds.
    pub fn from_static_group(group: u8) -> Option<Kind> {
        match group {
            1 => Some(Kind::Binary),
            30 => Some(Kind::Analog),
            20 => Some(Kind::Counter),
            _ => None,
        }
    }

    /// The octets of one current value.
    pub fn static_size(self) -> usize {
        match self {
            Kind::Binary => 1,
            Kind::Analog | Kind::Counter => 5,
        }
    }

    /// The octets of one event, its time included, its index not.
    pub fn event_size(self) -> usize {
        self.static_size() + 6
    }
}

/// A point's current value and flags.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub value: Value,
    pub flags: u8,
}

impl Point {
    /// A point that has had no value since the start: zero, with the
    /// RESTART flag and without ONLINE.
    pub fn initial(kind: Kind) -> Self {
        let value = match kind {
            Kind::Binary => Value::Binary(false),
            Kind::Analog => Value::Analog(0.0),
            Kind::Counter => Value::Counter(0),
        };
        Self {
            value,
            flags: flags::RESTART,
        }
    }

    /// Writes the current value's octets into `out`, returning how many.
    pub fn write_static(&self, out: &mut [u8; 5]) -> usize {
        match self.value {
            Value::Binary(state) => {
                out[0] = binary_flags(self.flags, state);
                1
            }
            Value::Analog(v) => {
                out[0] = self.flags & !flags::STATE;
                out[1..5].copy_from_slice(&v.to_le_bytes());
                5
            }
            Value::Counter(v) => {
                out[0] = self.flags & !flags::STATE;
                out[1..5].copy_from_slice(&v.to_le_bytes());
                5
            }
        }
    }

    /// Writes the value's octets as an event at `time_ms`, returning how
    /// many.
    pub fn write_event(&self, time_ms: u64, out: &mut [u8; 11]) -> usize {
        let mut value = [0u8; 5];
        let n = self.write_static(&mut value);
        out[..n].copy_from_slice(&value[..n]);
        out[n..n + 6].copy_from_slice(&time48(time_ms));
        n + 6
    }
}

fn binary_flags(flags: u8, state: bool) -> u8 {
    (flags & !flags::STATE) | if state { flags::STATE } else { 0 }
}

/// A time as six octets of milliseconds, low byte first. Times past the
/// 48 bits (some 8900 years from 1970) keep their low bits.
pub fn time48(ms: u64) -> [u8; 6] {
    let b = ms.to_le_bytes();
    [b[0], b[1], b[2], b[3], b[4], b[5]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binary_input_carries_its_state_in_bit_7() {
        let mut out = [0u8; 5];
        let on = Point {
            value: Value::Binary(true),
            flags: flags::ONLINE,
        };
        assert_eq!(on.write_static(&mut out), 1);
        assert_eq!(out[0], 0x81);
        // A STATE flag set by mistake doesn't override the value.
        let off = Point {
            value: Value::Binary(false),
            flags: flags::ONLINE | flags::STATE,
        };
        off.write_static(&mut out);
        assert_eq!(out[0], 0x01);
    }

    #[test]
    fn an_analog_input_is_its_flags_and_a_float() {
        let mut out = [0u8; 5];
        let p = Point {
            value: Value::Analog(1.5),
            flags: flags::ONLINE,
        };
        assert_eq!(p.write_static(&mut out), 5);
        assert_eq!(out, [0x01, 0x00, 0x00, 0xC0, 0x3F]);
    }

    #[test]
    fn a_counter_event_carries_a_six_octet_time() {
        let mut out = [0u8; 11];
        let p = Point {
            value: Value::Counter(0x0102_0304),
            flags: flags::ONLINE,
        };
        let n = p.write_event(0x0000_0A0B_0C0D_0E0F, &mut out);
        assert_eq!(n, 11);
        assert_eq!(
            out,
            [
                0x01, 0x04, 0x03, 0x02, 0x01, 0x0F, 0x0E, 0x0D, 0x0C, 0x0B, 0x0A
            ]
        );
    }

    #[test]
    fn sizes_match_the_objects() {
        assert_eq!(Kind::Binary.event_size(), 7);
        assert_eq!(Kind::Analog.event_size(), 11);
        assert_eq!(Kind::Counter.event_size(), 11);
        assert_eq!(Kind::Analog.event_object(), (32, 7));
    }

    #[test]
    fn a_point_starts_with_restart_and_not_online() {
        let p = Point::initial(Kind::Analog);
        assert_eq!(p.flags, flags::RESTART);
        assert_eq!(p.value, Value::Analog(0.0));
    }
}
