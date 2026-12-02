//! A battery's register map, from a device profile in `profiles/`: where each
//! point the gateway needs lives, how it's encoded and how it's scaled. The
//! battery simulator serves the same files (`sim/battery/regmap.py` describes
//! the format), so one gateway drives SunSpec's map and a deliberately
//! awkward vendor map alike. `docs/register-map.md` describes both.
//!
//! No I/O. A `Profile` says which scale-factor registers to read from the
//! device; with their values it becomes a `Map`, which turns what the control
//! loop asks for into register writes and the registers read back into
//! watts, vars and a state of charge. The scale factors are read from the
//! device, never taken from the profile's copy of them, since the device's
//! registers are what count.
//!
//! The points the gateway uses:
//!
//! | Point | Access | What |
//! | --- | --- | --- |
//! | `w`, `var` | read | the measured output: positive discharges, positive injects |
//! | `soc` | read | the state of charge, in percent |
//! | `wset`, `varset` | write | the setpoints, in W and var |
//! | `heartbeat` | write | any change counts as a beat |
//! | `enable` | write | 1 runs |
//! | `wset_ena`, `wset_mod`, `varset_ena`, `varset_mod` | write, if the map has them | SunSpec 704's gates: 1, 1 (watts), 1, 4 (vars) |
//!
//! and the profile's `write_enable` rule, if it has one: that value goes to
//! that point before any setpoint.

use std::fmt;

use governor_core::units::Soc;
use serde::Deserialize;

/// A profile, or why it can't be used.
pub fn parse(json: &str) -> Result<Profile, ProfileError> {
    let file: File =
        serde_json::from_str(json).map_err(|e| ProfileError(format!("malformed profile: {e}")))?;
    Profile::from_file(file)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProfileError(pub String);

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProfileError {}

/// The profile file, as much of it as the gateway reads. Constants and
/// ranges are for the simulator.
#[derive(Deserialize)]
struct File {
    name: String,
    unit_id: u8,
    word_order: WordOrder,
    points: Vec<PointFile>,
    #[serde(default)]
    write_enable: Option<WriteEnableFile>,
}

#[derive(Deserialize)]
struct PointFile {
    point: String,
    address: u16,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    sf: Option<ScaleFile>,
    #[serde(default)]
    access: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ScaleFile {
    Fixed(i8),
    Register { address: u16 },
}

#[derive(Deserialize)]
struct WriteEnableFile {
    point: String,
    value: u16,
}

/// Which register holds the high word of a 32-bit value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WordOrder {
    /// The high word in the lower address, as SunSpec has it.
    HighFirst,
    LowFirst,
}

/// The register types the gateway reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Int16,
    Uint16,
    Int32,
    Uint32,
}

impl Kind {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "int16" => Self::Int16,
            "uint16" | "enum16" => Self::Uint16,
            "int32" => Self::Int32,
            "uint32" => Self::Uint32,
            _ => return None,
        })
    }

    fn signed(self) -> bool {
        matches!(self, Self::Int16 | Self::Int32)
    }

    fn size(self) -> u16 {
        match self {
            Self::Int16 | Self::Uint16 => 1,
            Self::Int32 | Self::Uint32 => 2,
        }
    }

    /// The raw values a register of this type can carry as a value: its
    /// range, short of SunSpec's "not implemented" pattern (the lowest value
    /// of a signed type, the highest of an unsigned one).
    fn range(self) -> (i64, i64) {
        match self {
            Self::Int16 => (-0x7FFF, 0x7FFF),
            Self::Uint16 => (0, 0xFFFE),
            Self::Int32 => (-0x7FFF_FFFF, 0x7FFF_FFFF),
            Self::Uint32 => (0, 0xFFFF_FFFE),
        }
    }
}

/// How a point is scaled: the power of ten its raw value is multiplied by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scale {
    Fixed(i8),
    /// Read from a scale-factor register (SunSpec's `sunssf`).
    Register(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Point {
    address: u16,
    kind: Kind,
    scale: Scale,
}

/// A checked profile, before its scale factors are known.
#[derive(Clone, Debug)]
pub struct Profile {
    pub name: String,
    pub unit_id: u8,
    word_order: WordOrder,
    w: Point,
    var: Point,
    soc: Point,
    wset: Point,
    varset: Point,
    heartbeat: Point,
    enable: Point,
    /// SunSpec 704's gates the map has, each with the value that lets the
    /// setpoints through in watts and vars.
    gates: Vec<(Point, u16)>,
    /// The write enable, and the value that unlocks the setpoints.
    unlock: Option<(Point, u16)>,
}

/// The quantities that are scaled. The rest are plain integers.
const SCALED: [&str; 5] = ["w", "var", "soc", "wset", "varset"];

/// The quantities that go either way, which an unsigned register would
/// hold at 0 for every charge or absorb.
const SIGNED: [&str; 4] = ["w", "var", "wset", "varset"];

/// The gates the gateway opens if the map has them, and the values that
/// open them: WSetEna on, WSetMod in watts, VarSetEna on, VarSetMod in vars.
const GATES: [(&str, u16); 4] = [
    ("wset_ena", 1),
    ("wset_mod", 1),
    ("varset_ena", 1),
    ("varset_mod", 4),
];

impl Profile {
    fn from_file(file: File) -> Result<Self, ProfileError> {
        let point = |name: &str, writable: bool| -> Result<Option<Point>, ProfileError> {
            // A read-only point may sit at more than one address, with the
            // same value at each: the first one will do.
            let Some(p) = file.points.iter().find(|p| p.point == name) else {
                return Ok(None);
            };
            let kind = Kind::parse(&p.kind).ok_or_else(|| {
                ProfileError(format!(
                    "point {name} has a type the gateway can't read: {}",
                    p.kind
                ))
            })?;
            if SIGNED.contains(&name) && !kind.signed() {
                return Err(ProfileError(format!(
                    "point {name} goes either way and needs a signed type, not {}",
                    p.kind
                )));
            }
            if writable && p.access.as_deref() != Some("rw") {
                return Err(ProfileError(format!("point {name} isn't writable")));
            }
            let scale = match p.sf {
                None => Scale::Fixed(0),
                Some(ScaleFile::Fixed(sf)) => Scale::Fixed(sf),
                Some(ScaleFile::Register { address }) => Scale::Register(address),
            };
            if !SCALED.contains(&name) && scale != Scale::Fixed(0) {
                return Err(ProfileError(format!("point {name} takes no scale factor")));
            }
            if let Scale::Fixed(sf) = scale {
                check_scale(name, sf)?;
            }
            if p.address.checked_add(kind.size() - 1).is_none() {
                return Err(ProfileError(format!(
                    "point {name} runs past register 65535"
                )));
            }
            Ok(Some(Point {
                address: p.address,
                kind,
                scale,
            }))
        };
        let needed = |name: &str, writable: bool| {
            point(name, writable)?
                .ok_or_else(|| ProfileError(format!("the profile has no {name} point")))
        };
        let mut gates = Vec::new();
        for (name, open) in GATES {
            if let Some(p) = point(name, true)? {
                gates.push((p, open));
            }
        }
        let unlock = match &file.write_enable {
            None => None,
            Some(rule) => Some((needed(&rule.point, true)?, rule.value)),
        };
        Ok(Self {
            w: needed("w", false)?,
            var: needed("var", false)?,
            soc: needed("soc", false)?,
            wset: needed("wset", true)?,
            varset: needed("varset", true)?,
            heartbeat: needed("heartbeat", true)?,
            enable: needed("enable", true)?,
            gates,
            unlock,
            name: file.name,
            unit_id: file.unit_id,
            word_order: file.word_order,
        })
    }

    fn scaled(&self) -> [Point; 5] {
        [self.w, self.var, self.soc, self.wset, self.varset]
    }

    /// The scale-factor registers to read from the device, each once.
    pub fn scale_registers(&self) -> Vec<u16> {
        let mut addresses: Vec<u16> = self
            .scaled()
            .iter()
            .filter_map(|p| match p.scale {
                Scale::Register(address) => Some(address),
                Scale::Fixed(_) => None,
            })
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    /// The map, given the scale-factor registers as the device holds them:
    /// `(address, register)` for each of `scale_registers`.
    pub fn resolve(&self, scales: &[(u16, u16)]) -> Result<Map, ProfileError> {
        let resolve = |p: Point| -> Result<Scaled, ProfileError> {
            let sf = match p.scale {
                Scale::Fixed(sf) => sf,
                Scale::Register(address) => {
                    let (_, raw) = scales.iter().find(|(a, _)| *a == address).ok_or_else(|| {
                        ProfileError(format!("no scale factor read from {address}"))
                    })?;
                    if *raw == 0x8000 {
                        return Err(ProfileError(format!(
                            "the scale factor at {address} isn't implemented"
                        )));
                    }
                    let sf = *raw as i16;
                    let sf = i8::try_from(sf).map_err(|_| {
                        ProfileError(format!("scale factor {sf} at {address} is outside -3 to 6"))
                    })?;
                    check_scale(&format!("at {address}"), sf)?;
                    sf
                }
            };
            Ok(Scaled {
                point: p,
                // sf is -3 to 6, so a raw step is 10^0 to 10^9 thousandths.
                step: 10_i64.pow((i32::from(sf) + 3) as u32),
            })
        };
        Ok(Map {
            word_order: self.word_order,
            w: resolve(self.w)?,
            var: resolve(self.var)?,
            soc: resolve(self.soc)?,
            wset: resolve(self.wset)?,
            varset: resolve(self.varset)?,
            heartbeat: self.heartbeat,
            enable: self.enable,
            gates: self.gates.clone(),
            unlock: self.unlock,
        })
    }
}

/// Scale factors from -3 (thousandths, the finest the gateway keeps) to 6.
fn check_scale(what: &str, sf: i8) -> Result<(), ProfileError> {
    if (-3..=6).contains(&sf) {
        Ok(())
    } else {
        Err(ProfileError(format!(
            "scale factor {sf} {what} is outside -3 to 6"
        )))
    }
}

/// A scaled point, with the size of one raw step in thousandths of its unit
/// (milliwatts, millivars, thousandths of a percent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scaled {
    point: Point,
    step: i64,
}

/// A write of whole points, one or more registers from `address`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
    pub address: u16,
    pub words: Vec<u16>,
}

/// A read of one point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    pub address: u16,
    pub count: u16,
}

/// What the battery reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measured {
    pub output_mw: i64,
    pub output_mvar: i64,
    pub soc: Soc,
}

/// A register read back that can't be taken as a value: SunSpec's "not
/// implemented" pattern, or the wrong number of registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unreadable {
    pub address: u16,
}

/// The register map, with its scale factors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    word_order: WordOrder,
    w: Scaled,
    var: Scaled,
    soc: Scaled,
    wset: Scaled,
    varset: Scaled,
    heartbeat: Point,
    enable: Point,
    gates: Vec<(Point, u16)>,
    unlock: Option<(Point, u16)>,
}

impl Map {
    /// What to write once a connection is open, in order: the enable, the
    /// gates, and the write enable last, so the next write may be a
    /// setpoint.
    pub fn setup(&self) -> Vec<Write> {
        let mut writes = vec![self.plain(self.enable, 1)];
        writes.extend(self.gates.iter().map(|&(p, open)| self.plain(p, open)));
        writes.extend(self.unlock.map(|(p, value)| self.plain(p, value)));
        writes
    }

    /// What to write each period: the setpoints, then the heartbeat, so a
    /// battery that lost the heartbeat (and cleared its setpoints) is
    /// revived on the current setpoint rather than on 0 for a period.
    /// Values past what a register can carry are held at its limit.
    pub fn period(&self, beat: u16, output_mw: i64, output_mvar: i64) -> [Write; 3] {
        [
            self.scaled_write(self.wset, output_mw),
            self.scaled_write(self.varset, output_mvar),
            self.plain(self.heartbeat, beat),
        ]
    }

    /// What to read each period: the output, the reactive output and the
    /// state of charge, in the order `measured` takes them.
    pub fn reads(&self) -> [Read; 3] {
        [self.w, self.var, self.soc].map(|s| Read {
            address: s.point.address,
            count: s.point.kind.size(),
        })
    }

    /// The registers read for `reads`, as what the battery reports.
    pub fn measured(&self, w: &[u16], var: &[u16], soc: &[u16]) -> Result<Measured, Unreadable> {
        let output_mw = self.value(self.w, w)?;
        let output_mvar = self.value(self.var, var)?;
        // Thousandths of a percent, as tenths of a percent.
        let permille = self.value(self.soc, soc)? / 100;
        Ok(Measured {
            output_mw,
            output_mvar,
            soc: Soc::from_permille(permille.clamp(0, 1000) as u16),
        })
    }

    fn plain(&self, p: Point, value: u16) -> Write {
        Write {
            address: p.address,
            words: encode(p.kind, i64::from(value), self.word_order),
        }
    }

    fn scaled_write(&self, s: Scaled, thousandths: i64) -> Write {
        let (low, high) = s.point.kind.range();
        Write {
            address: s.point.address,
            words: encode(
                s.point.kind,
                round_div(thousandths, s.step).clamp(low, high),
                self.word_order,
            ),
        }
    }

    fn value(&self, s: Scaled, words: &[u16]) -> Result<i64, Unreadable> {
        let unreadable = Unreadable {
            address: s.point.address,
        };
        let raw = decode(s.point.kind, words, self.word_order).ok_or(unreadable)?;
        let (low, high) = s.point.kind.range();
        if !(low..=high).contains(&raw) {
            return Err(unreadable);
        }
        Ok(raw.saturating_mul(s.step))
    }
}

/// `value / step`, to the nearest whole number, halves away from zero, as
/// the simulator rounds.
fn round_div(value: i64, step: i64) -> i64 {
    let (q, r) = (value / step, value % step);
    if 2 * r.abs() >= step {
        q + value.signum()
    } else {
        q
    }
}

/// A raw value as registers, in the map's word order. The value must fit
/// the type.
fn encode(kind: Kind, raw: i64, order: WordOrder) -> Vec<u16> {
    match kind.size() {
        1 => vec![raw as u16],
        _ => {
            let bits = raw as u32;
            let (high, low) = ((bits >> 16) as u16, bits as u16);
            match order {
                WordOrder::HighFirst => vec![high, low],
                WordOrder::LowFirst => vec![low, high],
            }
        }
    }
}

/// Registers as a raw value, signed for the signed types, or None if there
/// aren't exactly as many as the type takes.
fn decode(kind: Kind, words: &[u16], order: WordOrder) -> Option<i64> {
    if words.len() != usize::from(kind.size()) {
        return None;
    }
    let bits = match (words, order) {
        ([one], _) => u32::from(*one),
        ([high, low], WordOrder::HighFirst) | ([low, high], WordOrder::LowFirst) => {
            u32::from(*high) << 16 | u32::from(*low)
        }
        _ => return None,
    };
    Some(match kind {
        Kind::Int16 => i64::from(bits as u16 as i16),
        Kind::Uint16 => i64::from(bits as u16),
        Kind::Int32 => i64::from(bits as i32),
        Kind::Uint32 => i64::from(bits),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const SUNSPEC: &str = include_str!("../../../profiles/sunspec.json");
    pub const AWKWARD: &str = include_str!("../../../profiles/vendor-awkward.json");

    /// The SunSpec map with the scale factors its profile gives the
    /// simulator: 0 for power and -1 for the state of charge.
    fn sunspec() -> Map {
        let profile = parse(SUNSPEC).unwrap();
        let scales: Vec<(u16, u16)> = profile
            .scale_registers()
            .into_iter()
            .map(|a| (a, if a == 40300 { (-1_i16) as u16 } else { 0 }))
            .collect();
        profile.resolve(&scales).unwrap()
    }

    fn awkward() -> Map {
        let profile = parse(AWKWARD).unwrap();
        assert!(profile.scale_registers().is_empty());
        profile.resolve(&[]).unwrap()
    }

    fn write(address: u16, words: &[u16]) -> Write {
        Write {
            address,
            words: words.to_vec(),
        }
    }

    #[test]
    fn both_profiles_in_the_repository_can_be_used() {
        let sunspec = parse(SUNSPEC).unwrap();
        assert_eq!((sunspec.name.as_str(), sunspec.unit_id), ("sunspec", 1));
        // WSet_SF, VarSet_SF, W_SF, Var_SF and Pct_SF.
        assert_eq!(
            sunspec.scale_registers(),
            [40186, 40189, 40280, 40282, 40300]
        );
        let awkward = parse(AWKWARD).unwrap();
        assert_eq!(
            (awkward.name.as_str(), awkward.unit_id),
            ("vendor-awkward", 7)
        );
    }

    #[test]
    fn the_sunspec_map_enables_and_opens_its_gates_on_connecting() {
        // Ena, then WSetEna, WSetMod (watts), VarSetEna, VarSetMod (vars).
        assert_eq!(
            sunspec().setup(),
            [
                write(40368, &[1]),
                write(40247, &[1]),
                write(40248, &[1]),
                write(40260, &[1]),
                write(40261, &[4]),
            ]
        );
    }

    #[test]
    fn the_awkward_map_is_unlocked_last_on_connecting() {
        assert_eq!(
            awkward().setup(),
            [write(1011, &[1]), write(1012, &[0x55AA])]
        );
    }

    #[test]
    fn each_period_writes_the_setpoints_then_the_heartbeat() {
        // SunSpec: int32 high word first, in whole watts and vars.
        assert_eq!(
            sunspec().period(7, 3_000_000, -1_500_000),
            [
                write(40249, &[0, 3000]),
                write(40263, &[0xFFFF, (-1500_i16) as u16]),
                write(40367, &[7]),
            ]
        );
        // Awkward: low word first, in tens of watts and vars.
        assert_eq!(
            awkward().period(65535, 3_000_000, -1_500_000),
            [
                write(1014, &[300, 0]),
                write(1016, &[(-150_i16) as u16, 0xFFFF]),
                write(1010, &[65535]),
            ]
        );
    }

    #[test]
    fn setpoints_round_to_the_nearest_step_halves_away_from_zero() {
        let map = awkward();
        let raw = |mw| {
            decode(
                Kind::Int32,
                &map.period(0, mw, 0)[0].words,
                WordOrder::LowFirst,
            )
        };
        // Steps of 10 W.
        assert_eq!(raw(4_999), Some(0));
        assert_eq!(raw(5_000), Some(1));
        assert_eq!(raw(14_999), Some(1));
        assert_eq!(raw(-5_000), Some(-1));
        assert_eq!(raw(-4_999), Some(0));
        assert_eq!(raw(-15_000), Some(-2));
    }

    #[test]
    fn a_setpoint_past_what_the_register_carries_is_held_at_its_limit() {
        let map = sunspec();
        let raw = |mw| {
            decode(
                Kind::Int32,
                &map.period(0, mw, 0)[0].words,
                WordOrder::HighFirst,
            )
        };
        assert_eq!(raw(i64::MAX), Some(0x7FFF_FFFF));
        // Never the "not implemented" pattern, 0x80000000.
        assert_eq!(raw(i64::MIN), Some(-0x7FFF_FFFF));
    }

    #[test]
    fn readings_come_back_in_watts_vars_and_tenths_of_a_percent() {
        // SunSpec: int16 in whole watts, the state of charge in tenths of a
        // percent (Pct_SF -1).
        let measured = sunspec()
            .measured(&[3000], &[(-1500_i16) as u16], &[497])
            .unwrap();
        assert_eq!(
            measured,
            Measured {
                output_mw: 3_000_000,
                output_mvar: -1_500_000,
                soc: Soc::from_permille(497),
            }
        );
        // Awkward: low word first in tens of watts, and hundredths of a
        // percent, of which a tenth of a percent is the finest kept.
        let measured = awkward()
            .measured(&[(-300_i16) as u16, 0xFFFF], &[150, 0], &[4979])
            .unwrap();
        assert_eq!(
            measured,
            Measured {
                output_mw: -3_000_000,
                output_mvar: 1_500_000,
                soc: Soc::from_permille(497),
            }
        );
    }

    #[test]
    fn a_reading_the_device_doesnt_implement_is_unreadable() {
        let map = sunspec();
        assert_eq!(
            map.measured(&[0x8000], &[0], &[500]),
            Err(Unreadable { address: 40080 })
        );
        assert_eq!(
            map.measured(&[0], &[0], &[0xFFFF]),
            Err(Unreadable { address: 40296 })
        );
        let map = awkward();
        assert_eq!(
            map.measured(&[0, 0], &[0, 0x8000], &[0]),
            Err(Unreadable { address: 1004 })
        );
    }

    #[test]
    fn a_reading_of_the_wrong_length_is_unreadable() {
        let map = sunspec();
        assert_eq!(
            map.measured(&[0, 0], &[0], &[0]),
            Err(Unreadable { address: 40080 })
        );
        assert_eq!(
            map.measured(&[0], &[], &[0]),
            Err(Unreadable { address: 40082 })
        );
    }

    #[test]
    fn the_state_of_charge_is_held_between_empty_and_full() {
        // Pct_SF -1: 1200 is 120.0 %.
        let map = sunspec();
        assert_eq!(map.measured(&[0], &[0], &[1200]).unwrap().soc, Soc::FULL);
    }

    #[test]
    fn the_scale_factors_come_from_the_device_not_the_profile() {
        let profile = parse(SUNSPEC).unwrap();
        // W_SF 1: the device counts in tens of watts.
        let scales: Vec<(u16, u16)> = profile
            .scale_registers()
            .into_iter()
            .map(|a| (a, if a == 40186 { 1 } else { 0 }))
            .collect();
        let map = profile.resolve(&scales).unwrap();
        assert_eq!(
            map.measured(&[300], &[0], &[50]).unwrap().output_mw,
            3_000_000
        );
    }

    #[test]
    fn scale_factors_that_cant_be_used_are_refused() {
        let profile = parse(SUNSPEC).unwrap();
        let with = |at: u16, raw: u16| {
            let scales: Vec<(u16, u16)> = profile
                .scale_registers()
                .into_iter()
                .map(|a| (a, if a == at { raw } else { 0 }))
                .collect();
            profile.resolve(&scales)
        };
        assert!(with(40280, 6).is_ok());
        assert!(with(40280, (-3_i16) as u16).is_ok());
        assert!(with(40280, 7).is_err());
        assert!(with(40280, (-4_i16) as u16).is_err());
        assert!(with(40280, 300).is_err());
        assert_eq!(
            with(40280, 0x8000),
            Err(ProfileError(
                "the scale factor at 40280 isn't implemented".into()
            ))
        );
        assert!(profile.resolve(&[]).is_err(), "none read");
    }

    #[test]
    fn profiles_the_gateway_cant_use_are_refused() {
        let points = r#"
            {"point": "w", "address": 0, "type": "int16"},
            {"point": "var", "address": 1, "type": "int16"},
            {"point": "soc", "address": 2, "type": "uint16"},
            {"point": "heartbeat", "address": 3, "type": "uint16", "access": "rw"},
            {"point": "enable", "address": 4, "type": "uint16", "access": "rw"},
            {"point": "wset", "address": 5, "type": "int32", "access": "rw"}"#;
        let profile = |extra: &str, rule: &str| {
            parse(&format!(
                r#"{{"name": "t", "unit_id": 1, "word_order": "high_first",
                    "points": [{points}, {extra}] {rule}}}"#
            ))
        };
        let varset = r#"{"point": "varset", "address": 7, "type": "int32", "access": "rw"}"#;
        assert!(profile(varset, "").is_ok());
        let refused = |extra: &str, rule: &str, why: &str| {
            let e = profile(extra, rule).unwrap_err();
            assert!(e.0.contains(why), "{e} should say {why}");
        };
        refused(
            r#"{"point": "other", "address": 7, "type": "int32"}"#,
            "",
            "no varset point",
        );
        refused(
            r#"{"point": "varset", "address": 7, "type": "int32"}"#,
            "",
            "varset isn't writable",
        );
        refused(
            r#"{"point": "varset", "address": 7, "type": "float32", "access": "rw"}"#,
            "",
            "can't read: float32",
        );
        for kind in ["uint16", "enum16", "uint32"] {
            refused(
                &format!(
                    r#"{{"point": "varset", "address": 7, "type": "{kind}", "access": "rw"}}"#
                ),
                "",
                &format!("varset goes either way and needs a signed type, not {kind}"),
            );
        }
        // The same for the measured output and the real power setpoint.
        for (name, signed) in [("w", "int16"), ("var", "int16"), ("wset", "int32")] {
            for kind in ["uint16", "enum16", "uint32"] {
                let changed: Vec<String> = points
                    .lines()
                    .map(|line| {
                        if line.contains(&format!(r#""point": "{name}","#)) {
                            line.replace(
                                &format!(r#""type": "{signed}""#),
                                &format!(r#""type": "{kind}""#),
                            )
                        } else {
                            line.to_string()
                        }
                    })
                    .collect();
                let e = parse(&format!(
                    r#"{{"name": "t", "unit_id": 1, "word_order": "high_first",
                        "points": [{}, {varset}]}}"#,
                    changed.join("\n")
                ))
                .unwrap_err();
                let why = format!("{name} goes either way and needs a signed type, not {kind}");
                assert!(e.0.contains(&why), "{e} should say {why}");
            }
        }
        refused(
            r#"{"point": "varset", "address": 7, "type": "int32", "access": "rw", "sf": 7}"#,
            "",
            "outside -3 to 6",
        );
        refused(
            &format!(
                r#"{varset}, {{"point": "wset_ena", "address": 9, "type": "uint16", "access": "rw", "sf": 1}}"#
            ),
            "",
            "wset_ena takes no scale factor",
        );
        refused(
            r#"{"point": "varset", "address": 65535, "type": "int32", "access": "rw"}"#,
            "",
            "past register 65535",
        );
        refused(
            varset,
            r#", "write_enable": {"point": "lock", "value": 1}"#,
            "no lock point",
        );
        refused(varset, r#", "word_order": "middle_first""#, "malformed");
    }

    #[test]
    fn plain_values_encode_and_decode_in_either_word_order() {
        for order in [WordOrder::HighFirst, WordOrder::LowFirst] {
            for kind in [Kind::Int16, Kind::Uint16, Kind::Int32, Kind::Uint32] {
                let (low, high) = kind.range();
                for raw in [low, -1, 0, 1, high] {
                    if raw < low {
                        continue;
                    }
                    let words = encode(kind, raw, order);
                    assert_eq!(
                        decode(kind, &words, order),
                        Some(raw),
                        "{kind:?} {order:?} {raw}"
                    );
                }
            }
        }
        assert_eq!(
            encode(Kind::Int32, 0x0001_0002, WordOrder::HighFirst),
            [1, 2]
        );
        assert_eq!(
            encode(Kind::Int32, 0x0001_0002, WordOrder::LowFirst),
            [2, 1]
        );
    }

    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;

    /// A map with every power point an int32 at a fixed scale factor, so
    /// the setpoint written can be read back as the output.
    fn fixed(order: WordOrder, sf: i8) -> Map {
        let order = match order {
            WordOrder::HighFirst => "high_first",
            WordOrder::LowFirst => "low_first",
        };
        parse(&format!(
            r#"{{"name": "t", "unit_id": 1, "word_order": "{order}", "points": [
                {{"point": "w", "address": 0, "type": "int32", "sf": {sf}}},
                {{"point": "var", "address": 2, "type": "int32", "sf": {sf}}},
                {{"point": "soc", "address": 4, "type": "uint16", "sf": -1}},
                {{"point": "heartbeat", "address": 5, "type": "uint16", "access": "rw"}},
                {{"point": "enable", "address": 6, "type": "uint16", "access": "rw"}},
                {{"point": "wset", "address": 7, "type": "int32", "sf": {sf}, "access": "rw"}},
                {{"point": "varset", "address": 9, "type": "int32", "sf": {sf}, "access": "rw"}}]}}"#
        ))
        .unwrap()
        .resolve(&[])
        .unwrap()
    }

    fn word_order() -> impl Strategy<Value = WordOrder> {
        prop_oneof![Just(WordOrder::HighFirst), Just(WordOrder::LowFirst)]
    }

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 2000,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    proptest! {
        #![proptest_config(config())]

        /// A setpoint written is the plain model's: the value over the
        /// step, rounded halves away from zero (as f64's `round` does, and
        /// exactly, since every value here is below 2^53), held to the
        /// register's range short of its "not implemented" pattern. Read
        /// back, it's that many steps.
        #[test]
        fn a_setpoint_is_written_as_the_model_rounds_it_and_reads_back(
            order in word_order(),
            sf in -3_i8..=6,
            mw in -(1_i64 << 52)..=(1_i64 << 52),
            half in any::<Option<bool>>(),
        ) {
            let map = fixed(order, sf);
            let step = 10_i64.pow((i32::from(sf) + 3) as u32);
            // Two times in three, exactly half way between two steps, on
            // one side of zero or the other, where rounding has to choose.
            let mw = match half {
                None => mw,
                Some(up) => (mw / step) * step + if up { step / 2 } else { -step / 2 },
            };
            let model = ((mw as f64 / step as f64).round() as i64).clamp(-0x7FFF_FFFF, 0x7FFF_FFFF);
            let [wset, varset, _] = map.period(0, mw, -mw);
            prop_assert_eq!(decode(Kind::Int32, &wset.words, order), Some(model));
            let model_var = ((-mw as f64 / step as f64).round() as i64).clamp(-0x7FFF_FFFF, 0x7FFF_FFFF);
            prop_assert_eq!(decode(Kind::Int32, &varset.words, order), Some(model_var));
            let measured = map.measured(&wset.words, &varset.words, &[500]).unwrap();
            prop_assert_eq!(measured.output_mw, model * step);
            prop_assert_eq!(measured.output_mvar, model_var * step);
            // Within half a step of what was asked, unless held at the limit.
            if model.abs() < 0x7FFF_FFFF {
                prop_assert!(2 * (measured.output_mw - mw).abs() <= step);
            }
        }

        /// Any register contents are read as a value or refused, never a
        /// panic, and only the "not implemented" pattern is refused.
        #[test]
        fn any_registers_read_as_a_value_or_unreadable(
            order in word_order(),
            sf in -3_i8..=6,
            // Random, or at the ends of the type, the "not implemented"
            // pattern in either word order among them.
            w in prop_oneof![
                any::<[u16; 2]>(),
                prop::sample::select(vec![
                    [0x8000, 0], [0, 0x8000], [0x8000, 1], [1, 0x8000],
                    [0x7FFF, 0xFFFF], [0xFFFF, 0x7FFF],
                ]),
            ],
            soc in prop_oneof![any::<u16>(), prop::sample::select(vec![0xFFFF, 0xFFFE, 0])],
        ) {
            let map = fixed(order, sf);
            let result = map.measured(&w, &[0, 0], &[soc]);
            let not_implemented = match order {
                WordOrder::HighFirst => [0x8000, 0],
                WordOrder::LowFirst => [0, 0x8000],
            };
            prop_assert_eq!(result.is_err(), w == not_implemented || soc == 0xFFFF);
            if let Ok(m) = result {
                prop_assert!(m.soc <= Soc::FULL);
            }
        }
    }
}
