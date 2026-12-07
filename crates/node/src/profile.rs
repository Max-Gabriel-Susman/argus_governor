//! A battery's register map, from a device profile in `profiles/`: where each
//! point the site needs lives, how it's encoded and how it's scaled. The
//! battery simulator serves the same files (`sim/battery/regmap.py` describes
//! the format), so one controller drives SunSpec's map and a deliberately
//! awkward vendor map alike. `docs/register-map.md` describes both.
//!
//! No I/O. A `Profile` says which scale-factor registers to read from the
//! device; with their values it becomes a `Map`, which turns what the control
//! loop asks for into register writes and the registers read back into
//! watts, vars and a state of charge. The scale factors are read from the
//! device, never taken from the profile's copy of them, since the device's
//! registers are what count.
//!
//! A profile comes two ways: as the JSON file itself, for the gateway (the
//! `json` feature, [`json::parse`]), and in a short binary form for the
//! node, which has no allocator ([`Profile::encode`], [`Profile::decode`]).
//! The gateway, or the tool that builds the node's configuration, parses
//! the JSON and encodes it; the node decodes it and checks it again, so a
//! profile the JSON side would refuse can't reach the node in binary.
//!
//! The points the site uses:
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

use core::fmt;

use governor_core::units::Soc;

use crate::List;

#[cfg(feature = "json")]
pub mod json;

#[cfg(all(test, feature = "json"))]
mod tests;

/// Which register holds the high word of a 32-bit value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "json", derive(serde::Deserialize))]
#[cfg_attr(feature = "json", serde(rename_all = "snake_case"))]
pub enum WordOrder {
    /// The high word in the lower address, as SunSpec has it.
    HighFirst,
    LowFirst,
}

/// The register types the site reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Int16,
    Uint16,
    Int32,
    Uint32,
}

impl Kind {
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

    fn code(self) -> u8 {
        match self {
            Self::Int16 => 0,
            Self::Uint16 => 1,
            Self::Int32 => 2,
            Self::Uint32 => 3,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Int16,
            1 => Self::Uint16,
            2 => Self::Int32,
            3 => Self::Uint32,
            _ => return None,
        })
    }
}

/// How a point is scaled: the power of ten its raw value is multiplied by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scale {
    Fixed(i8),
    /// Read from a scale-factor register (SunSpec's `sunssf`).
    Register(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    address: u16,
    kind: Kind,
    scale: Scale,
}

/// The points by name, for saying which one a profile gets wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointName {
    W,
    Var,
    Soc,
    Wset,
    Varset,
    Heartbeat,
    Enable,
    WsetEna,
    WsetMod,
    VarsetEna,
    VarsetMod,
    /// The point the `write_enable` rule writes, whatever the file calls it.
    WriteEnable,
}

impl PointName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::W => "w",
            Self::Var => "var",
            Self::Soc => "soc",
            Self::Wset => "wset",
            Self::Varset => "varset",
            Self::Heartbeat => "heartbeat",
            Self::Enable => "enable",
            Self::WsetEna => "wset_ena",
            Self::WsetMod => "wset_mod",
            Self::VarsetEna => "varset_ena",
            Self::VarsetMod => "varset_mod",
            Self::WriteEnable => "write_enable",
        }
    }

    /// The quantities that are scaled. The rest are plain integers.
    fn scaled(self) -> bool {
        matches!(
            self,
            Self::W | Self::Var | Self::Soc | Self::Wset | Self::Varset
        )
    }

    /// The quantities that go either way, which an unsigned register would
    /// hold at 0 for every charge or absorb.
    fn signed(self) -> bool {
        matches!(self, Self::W | Self::Var | Self::Wset | Self::Varset)
    }
}

impl fmt::Display for PointName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The gates the site opens if the map has them, and the values that open
/// them: WSetEna on, WSetMod in watts, VarSetEna on, VarSetMod in vars.
const GATES: [(PointName, u16); 4] = [
    (PointName::WsetEna, 1),
    (PointName::WsetMod, 1),
    (PointName::VarsetEna, 1),
    (PointName::VarsetMod, 4),
];

/// A checked profile, before its scale factors are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    pub unit_id: u8,
    word_order: WordOrder,
    w: Point,
    var: Point,
    soc: Point,
    wset: Point,
    varset: Point,
    heartbeat: Point,
    enable: Point,
    /// SunSpec 704's gates the map has, in the order of `GATES`.
    gates: [Option<Point>; 4],
    /// The write enable, and the value that unlocks the setpoints.
    unlock: Option<(Point, u16)>,
}

/// Why a profile in binary, or one put together from parts, can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Fewer bytes than the form needs.
    Truncated,
    /// Bytes after the end of the profile.
    Trailing,
    /// Not a profile: the first four bytes aren't `GPRF`.
    Magic,
    /// A version of the form this build doesn't read.
    Version(u8),
    WordOrder(u8),
    /// A register type that isn't one of the four.
    Kind(u8),
    /// A scale that's neither fixed nor read from a register.
    ScaleTag(u8),
    /// Flags for points the form doesn't have.
    Flags(u8),
    /// A point that goes either way in an unsigned register.
    Unsigned(PointName),
    /// A scale factor on a point that takes none.
    Unscaled(PointName),
    /// A fixed scale factor outside -3 to 6.
    Scale {
        point: PointName,
        sf: i16,
    },
    /// A 32-bit point at register 65535.
    PastTheEnd(PointName),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "the profile ends early"),
            Self::Trailing => write!(f, "bytes follow the end of the profile"),
            Self::Magic => write!(f, "not a device profile"),
            Self::Version(v) => write!(f, "a device profile of version {v}, not 1"),
            Self::WordOrder(o) => write!(f, "word order {o} is neither high first nor low first"),
            Self::Kind(k) => write!(f, "register type {k} isn't one the site reads"),
            Self::ScaleTag(t) => write!(f, "scale {t} is neither fixed nor read"),
            Self::Flags(flags) => {
                write!(f, "flags {flags:#04x} name points the profile can't have")
            }
            Self::Unsigned(p) => write!(f, "point {p} goes either way and needs a signed type"),
            Self::Unscaled(p) => write!(f, "point {p} takes no scale factor"),
            Self::Scale { point, sf } => {
                write!(f, "scale factor {sf} for point {point} is outside -3 to 6")
            }
            Self::PastTheEnd(p) => write!(f, "point {p} runs past register 65535"),
        }
    }
}

/// The binary form's first bytes, and its version.
const MAGIC: [u8; 4] = *b"GPRF";
const VERSION: u8 = 1;
/// A point in binary: its address, its type, how it's scaled (0 fixed, 1
/// read) and the scale factor or its register.
const POINT_LEN: usize = 6;
/// The flag for the write enable, above the four gates'.
const UNLOCK: u8 = 1 << 4;

/// The longest a profile is in binary: the header, seven points, four gates
/// and the write enable with its value.
pub const MAX_ENCODED: usize = 8 + 12 * POINT_LEN + 2;

impl Profile {
    fn named(&self) -> [(PointName, Point); 7] {
        [
            (PointName::W, self.w),
            (PointName::Var, self.var),
            (PointName::Soc, self.soc),
            (PointName::Wset, self.wset),
            (PointName::Varset, self.varset),
            (PointName::Heartbeat, self.heartbeat),
            (PointName::Enable, self.enable),
        ]
    }

    /// Every point the profile has, by name.
    fn points(&self) -> impl Iterator<Item = (PointName, Point)> + '_ {
        let gates = GATES
            .iter()
            .zip(self.gates)
            .filter_map(|(&(name, _), p)| Some((name, p?)));
        let unlock = self.unlock.map(|(p, _)| (PointName::WriteEnable, p));
        self.named().into_iter().chain(gates).chain(unlock)
    }

    /// The rules every profile meets, however it arrived: points that go
    /// either way in signed registers, scale factors only on the scaled
    /// points and from -3 to 6, and no point past the last register.
    fn check(&self) -> Result<(), Invalid> {
        for (name, p) in self.points() {
            if name.signed() && !p.kind.signed() {
                return Err(Invalid::Unsigned(name));
            }
            if !name.scaled() && p.scale != Scale::Fixed(0) {
                return Err(Invalid::Unscaled(name));
            }
            if let Scale::Fixed(sf) = p.scale
                && !SCALE_FACTORS.contains(&sf)
            {
                return Err(Invalid::Scale {
                    point: name,
                    sf: i16::from(sf),
                });
            }
            if p.address.checked_add(p.kind.size() - 1).is_none() {
                return Err(Invalid::PastTheEnd(name));
            }
        }
        Ok(())
    }

    fn scaled(&self) -> [Point; 5] {
        [self.w, self.var, self.soc, self.wset, self.varset]
    }

    /// The most registers any one write to the device carries, and any one
    /// read takes, for timing the field bus: a scale factor is one
    /// register.
    pub(crate) fn widest(&self) -> (u16, u16) {
        let gates = self.gates.iter().flatten();
        let unlock = self.unlock.iter().map(|(p, _)| p);
        let writes = [&self.wset, &self.varset, &self.heartbeat, &self.enable]
            .into_iter()
            .chain(gates)
            .chain(unlock)
            .map(|p| p.kind.size())
            .max()
            .unwrap_or(1);
        let reads = [&self.w, &self.var, &self.soc]
            .into_iter()
            .map(|p| p.kind.size())
            .max()
            .unwrap_or(1);
        (writes, reads)
    }

    /// The scale-factor registers to read from the device, each once, in
    /// order.
    pub fn scale_registers(&self) -> List<u16, 5> {
        let mut addresses: [Option<u16>; 5] = self.scaled().map(|p| match p.scale {
            Scale::Register(address) => Some(address),
            Scale::Fixed(_) => None,
        });
        addresses.sort_unstable();
        let mut list = List::new();
        for address in addresses.into_iter().flatten() {
            if list.last() != Some(&address) {
                list.push(address);
            }
        }
        list
    }

    /// The map, given the scale-factor registers as the device holds them:
    /// `(address, register)` for each of `scale_registers`.
    pub fn resolve(&self, scales: &[(u16, u16)]) -> Result<Map, ResolveError> {
        let resolve = |p: Point| -> Result<Scaled, ResolveError> {
            let sf = match p.scale {
                Scale::Fixed(sf) => sf,
                Scale::Register(address) => {
                    let (_, raw) = scales
                        .iter()
                        .find(|(a, _)| *a == address)
                        .ok_or(ResolveError::NotRead(address))?;
                    if *raw == 0x8000 {
                        return Err(ResolveError::NotImplemented(address));
                    }
                    let sf = *raw as i16;
                    let out_of_range = ResolveError::OutOfRange { address, sf };
                    let sf = i8::try_from(sf).map_err(|_| out_of_range)?;
                    if !SCALE_FACTORS.contains(&sf) {
                        return Err(out_of_range);
                    }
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
            gates: self.gates,
            unlock: self.unlock,
        })
    }

    /// The profile in binary, into `out`: how many bytes it took, or None if
    /// `out` is shorter than that. [`MAX_ENCODED`] bytes always do.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let mut flags = 0;
        for (i, gate) in self.gates.iter().enumerate() {
            if gate.is_some() {
                flags |= 1 << i;
            }
        }
        if self.unlock.is_some() {
            flags |= UNLOCK;
        }
        let order = match self.word_order {
            WordOrder::HighFirst => 0,
            WordOrder::LowFirst => 1,
        };
        let mut w = Out { out, at: 0 };
        w.bytes(&MAGIC)?;
        w.bytes(&[VERSION, self.unit_id, order, flags])?;
        for (_, p) in self.points() {
            let (tag, scale) = match p.scale {
                Scale::Fixed(sf) => (0, i16::from(sf) as u16),
                Scale::Register(address) => (1, address),
            };
            w.bytes(&p.address.to_be_bytes())?;
            w.bytes(&[p.kind.code(), tag])?;
            w.bytes(&scale.to_be_bytes())?;
        }
        if let Some((_, value)) = self.unlock {
            w.bytes(&value.to_be_bytes())?;
        }
        Some(w.at)
    }

    /// A profile from its binary form, checked as the JSON form is.
    pub fn decode(bytes: &[u8]) -> Result<Self, Invalid> {
        let mut r = In { bytes };
        if r.take(4)? != MAGIC {
            return Err(Invalid::Magic);
        }
        let [version, unit_id, order, flags] = r.array()?;
        if version != VERSION {
            return Err(Invalid::Version(version));
        }
        let word_order = match order {
            0 => WordOrder::HighFirst,
            1 => WordOrder::LowFirst,
            _ => return Err(Invalid::WordOrder(order)),
        };
        if flags & !(UNLOCK | 0x0F) != 0 {
            return Err(Invalid::Flags(flags));
        }
        let mut point = |name: PointName| -> Result<Point, Invalid> {
            let [a0, a1, kind, tag, s0, s1] = r.array()?;
            let kind = Kind::from_code(kind).ok_or(Invalid::Kind(kind))?;
            let raw = u16::from_be_bytes([s0, s1]);
            let scale = match tag {
                0 => {
                    let sf = raw as i16;
                    Scale::Fixed(i8::try_from(sf).map_err(|_| Invalid::Scale { point: name, sf })?)
                }
                1 => Scale::Register(raw),
                _ => return Err(Invalid::ScaleTag(tag)),
            };
            Ok(Point {
                address: u16::from_be_bytes([a0, a1]),
                kind,
                scale,
            })
        };
        let w = point(PointName::W)?;
        let var = point(PointName::Var)?;
        let soc = point(PointName::Soc)?;
        let wset = point(PointName::Wset)?;
        let varset = point(PointName::Varset)?;
        let heartbeat = point(PointName::Heartbeat)?;
        let enable = point(PointName::Enable)?;
        let mut gates = [None; 4];
        for (i, (gate, &(name, _))) in gates.iter_mut().zip(&GATES).enumerate() {
            if flags & (1 << i) != 0 {
                *gate = Some(point(name)?);
            }
        }
        let unlock = if flags & UNLOCK != 0 {
            let p = point(PointName::WriteEnable)?;
            Some((p, u16::from_be_bytes(r.array()?)))
        } else {
            None
        };
        if !r.bytes.is_empty() {
            return Err(Invalid::Trailing);
        }
        let profile = Self {
            unit_id,
            word_order,
            w,
            var,
            soc,
            wset,
            varset,
            heartbeat,
            enable,
            gates,
            unlock,
        };
        profile.check()?;
        Ok(profile)
    }
}

/// Scale factors from -3 (thousandths, the finest the site keeps) to 6.
const SCALE_FACTORS: core::ops::RangeInclusive<i8> = -3..=6;

struct Out<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl Out<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.at.checked_add(bytes.len())?;
        self.out.get_mut(self.at..end)?.copy_from_slice(bytes);
        self.at = end;
        Some(())
    }
}

struct In<'a> {
    bytes: &'a [u8],
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Invalid> {
        if self.bytes.len() < n {
            return Err(Invalid::Truncated);
        }
        let (taken, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Invalid> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
}

/// Why the scale factors read from a device can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// The profile reads a scale factor from this register, and none was
    /// given for it.
    NotRead(u16),
    /// The register holds SunSpec's "not implemented" pattern.
    NotImplemented(u16),
    /// The register holds a scale factor outside -3 to 6.
    OutOfRange { address: u16, sf: i16 },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRead(address) => write!(f, "no scale factor read from {address}"),
            Self::NotImplemented(address) => {
                write!(f, "the scale factor at {address} isn't implemented")
            }
            Self::OutOfRange { address, sf } => {
                write!(f, "scale factor {sf} at {address} is outside -3 to 6")
            }
        }
    }
}

/// A scaled point, with the size of one raw step in thousandths of its unit
/// (milliwatts, millivars, thousandths of a percent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scaled {
    point: Point,
    step: i64,
}

/// A write of whole points, one or two registers from `address`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Write {
    pub address: u16,
    words: [u16; 2],
    len: u8,
}

impl Write {
    /// A write of one or two registers.
    pub fn new(address: u16, words: &[u16]) -> Self {
        let mut write = Self {
            address,
            ..Self::default()
        };
        write.words[..words.len()].copy_from_slice(words);
        write.len = words.len() as u8;
        write
    }

    pub fn words(&self) -> &[u16] {
        &self.words[..usize::from(self.len)]
    }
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Map {
    word_order: WordOrder,
    w: Scaled,
    var: Scaled,
    soc: Scaled,
    wset: Scaled,
    varset: Scaled,
    heartbeat: Point,
    enable: Point,
    gates: [Option<Point>; 4],
    unlock: Option<(Point, u16)>,
}

impl Map {
    /// What to write once a connection is open, in order: the enable, the
    /// gates, and the write enable last, so the next write may be a
    /// setpoint.
    pub fn setup(&self) -> List<Write, 6> {
        let mut writes = List::new();
        writes.push(self.plain(self.enable, 1));
        for (gate, &(_, open)) in self.gates.iter().zip(&GATES) {
            if let Some(p) = *gate {
                writes.push(self.plain(p, open));
            }
        }
        if let Some((p, value)) = self.unlock {
            writes.push(self.plain(p, value));
        }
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
        encode(p.address, p.kind, i64::from(value), self.word_order)
    }

    fn scaled_write(&self, s: Scaled, thousandths: i64) -> Write {
        let (low, high) = s.point.kind.range();
        encode(
            s.point.address,
            s.point.kind,
            round_div(thousandths, s.step).clamp(low, high),
            self.word_order,
        )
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

/// A raw value as a write of its registers, in the map's word order. The
/// value must fit the type.
fn encode(address: u16, kind: Kind, raw: i64, order: WordOrder) -> Write {
    match kind.size() {
        1 => Write::new(address, &[raw as u16]),
        _ => {
            let bits = raw as u32;
            let (high, low) = ((bits >> 16) as u16, bits as u16);
            match order {
                WordOrder::HighFirst => Write::new(address, &[high, low]),
                WordOrder::LowFirst => Write::new(address, &[low, high]),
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
