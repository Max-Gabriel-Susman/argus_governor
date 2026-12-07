//! How the node is wired: its two serial lines, what's on the field bus, and
//! where its battery is. The node reads it in a binary form, from QEMU's
//! fw_cfg or from the image it was built into, and `node-config` (the json
//! feature) writes that form from the command line.
//!
//! What it holds is wiring and nothing more. The battery's limits, the host
//! whose leases count and the longest lease come with the build
//! ([`crate::site`]), so no configuration, however it arrives, can loosen
//! them.
//!
//! The binary form, every number high byte first:
//!
//! | Bytes | What |
//! |---|---|
//! | 4 | `GNOD` |
//! | 1 | the version, 1 |
//! | 7 | COM3, the link: the baud rate (4), the parity (0 none, 1 odd, 2 even), the stop bits (1 or 2), the direction control (0 automatic, 1 RTS) |
//! | 1 | 1 when there's a field bus on COM2, else 0 |
//! | 17 | with a field bus: its line as above (7), the cycle's period, the slave timeout and the turnaround allowance in ms (2 each), the retries (1), the heartbeat timeout in ms (2), the PLC's unit ID (1, 0 for none), and 1 spare byte, 0 |
//! | 1 | the battery: 0 simulated in the node, 1 on the field bus |
//! | 3 + n | a battery on the field bus: its unit ID (1), its profile's length (2), the profile in its own binary form (n) |
//! | 2 | the CRC-16 of everything before it, Modbus's, low byte first as on the wire |

use core::fmt;
use core::time::Duration;

use governor_modbus::rtu::{self, line::Format, line::Parity};

use crate::field::{self, MAX_UNIT};
use crate::profile::{self, Profile};

const MAGIC: [u8; 4] = *b"GNOD";
const VERSION: u8 = 1;

/// The longest configuration in binary.
pub const MAX_ENCODED: usize = 4 + 1 + 7 + 1 + 17 + 1 + 3 + profile::MAX_ENCODED + 2;

/// The fastest line the node takes: a 16550 at its base clock's divisor 1.
pub const MAX_BAUD: u32 = 115_200;

/// Who turns an RS-485 line around between sending and receiving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The hardware, by itself.
    Auto,
    /// The node, with RTS, releasing the bus once the transmitter is empty.
    Rts,
}

/// A serial line: its character and who turns it around.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Serial {
    pub format: Format,
    pub direction: Direction,
}

impl Serial {
    /// RTU's default at `baud`: 8E1, turned around by the hardware.
    pub const fn rtu(baud: u32) -> Self {
        Self {
            format: Format::rtu(baud),
            direction: Direction::Auto,
        }
    }
}

/// The field bus on COM2, with the node as its master.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    pub serial: Serial,
    pub bus: field::Config,
    /// The PLC's unit ID, if there's a PLC on the bus.
    pub plc: Option<u8>,
}

/// Where the node's battery is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Battery {
    /// A simulated battery the node runs itself.
    Simulated,
    /// A battery on the field bus, at this unit ID, read and written as its
    /// profile says (the profile's own unit ID is left aside).
    Field { unit: u8, profile: Profile },
}

/// The node's wiring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// COM3, to the gateway.
    pub link: Serial,
    /// COM2, if the node has a field bus.
    pub field: Option<Field>,
    pub battery: Battery,
}

/// Why a configuration in binary can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    Truncated,
    Magic,
    Version(u8),
    /// The CRC doesn't match the bytes: the configuration was damaged.
    Crc,
    /// Bytes between the battery and the CRC.
    Trailing,
    Baud(u32),
    Parity(u8),
    StopBits(u8),
    Direction(u8),
    /// A byte that can only be 0 or 1, or a spare byte that isn't 0.
    Flag(u8),
    BatteryKind(u8),
    Unit(u8),
    /// A duration of 0, or a timeout too short to hold a character.
    Timing,
    /// The battery is on the field bus, and there's no field bus.
    NoFieldBus,
    Profile(profile::Invalid),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("the node's configuration is cut short"),
            Self::Magic => f.write_str("the node's configuration doesn't start with GNOD"),
            Self::Version(v) => write!(f, "the node's configuration is version {v}, not {VERSION}"),
            Self::Crc => f.write_str("the node's configuration fails its CRC"),
            Self::Trailing => f.write_str("the node's configuration has bytes it doesn't use"),
            Self::Baud(b) => write!(f, "a serial line at {b} baud, outside 1 to {MAX_BAUD}"),
            Self::Parity(p) => write!(f, "parity code {p}, not 0, 1 or 2"),
            Self::StopBits(s) => write!(f, "{s} stop bits, not 1 or 2"),
            Self::Direction(d) => write!(f, "direction control code {d}, not 0 or 1"),
            Self::Flag(b) => write!(f, "{b} where only 0 or 1 fits"),
            Self::BatteryKind(k) => write!(f, "battery code {k}, not 0 or 1"),
            Self::Unit(u) => write!(f, "unit ID {u}, outside 1 to {MAX_UNIT}"),
            Self::Timing => f.write_str("a field bus timing of 0"),
            Self::NoFieldBus => f.write_str("the battery is on a field bus the node doesn't have"),
            Self::Profile(problem) => write!(f, "the battery's profile: {problem}"),
        }
    }
}

impl From<profile::Invalid> for Invalid {
    fn from(problem: profile::Invalid) -> Self {
        Self::Profile(problem)
    }
}

fn millis(duration: Duration) -> u16 {
    u16::try_from(duration.as_millis()).unwrap_or(u16::MAX)
}

impl Config {
    /// The configuration in binary, into `out`: how many bytes it took, or
    /// None if `out` is too short. [`MAX_ENCODED`] bytes always do. Values
    /// past what a field holds (a timing over 65 s) are held to its most.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let mut w = Out { out, at: 0 };
        w.bytes(&MAGIC)?;
        w.bytes(&[VERSION])?;
        w.serial(&self.link)?;
        match &self.field {
            None => w.bytes(&[0])?,
            Some(field) => {
                w.bytes(&[1])?;
                w.serial(&field.serial)?;
                let bus = &field.bus;
                w.bytes(&millis(bus.period).to_be_bytes())?;
                w.bytes(&millis(bus.timeout).to_be_bytes())?;
                w.bytes(&millis(bus.turnaround).to_be_bytes())?;
                w.bytes(&[bus.retries])?;
                w.bytes(&millis(bus.heartbeat_timeout).to_be_bytes())?;
                w.bytes(&[field.plc.unwrap_or(0), 0])?;
            }
        }
        match &self.battery {
            Battery::Simulated => w.bytes(&[0])?,
            Battery::Field { unit, profile } => {
                let mut blob = [0; profile::MAX_ENCODED];
                let n = profile.encode(&mut blob)?;
                w.bytes(&[1, *unit])?;
                w.bytes(&(n as u16).to_be_bytes())?;
                w.bytes(&blob[..n])?;
            }
        }
        let crc = rtu::crc(&w.out[..w.at]);
        w.bytes(&crc.to_le_bytes())?;
        Some(w.at)
    }

    /// A configuration from its binary form, checked: the CRC first, over
    /// all but the last two bytes, so a damaged configuration is reported
    /// as damaged rather than as whatever its damage happens to look like.
    pub fn decode(bytes: &[u8]) -> Result<Self, Invalid> {
        let Some(split) = bytes.len().checked_sub(2) else {
            return Err(Invalid::Truncated);
        };
        let (body, crc) = bytes.split_at(split);
        if u16::from_le_bytes([crc[0], crc[1]]) != rtu::crc(body) {
            return Err(Invalid::Crc);
        }
        let mut r = In { bytes: body };
        if r.take(4)? != MAGIC {
            return Err(Invalid::Magic);
        }
        let [version] = r.array()?;
        if version != VERSION {
            return Err(Invalid::Version(version));
        }
        let link = r.serial()?;
        let field = match r.flag()? {
            false => None,
            true => {
                let serial = r.serial()?;
                let period = r.millis()?;
                let timeout = r.millis()?;
                let turnaround = r.millis()?;
                let [retries] = r.array()?;
                let heartbeat_timeout = r.millis()?;
                let [plc, spare] = r.array()?;
                if spare != 0 {
                    return Err(Invalid::Flag(spare));
                }
                if [period, timeout, heartbeat_timeout].contains(&Duration::ZERO) {
                    return Err(Invalid::Timing);
                }
                let plc = match plc {
                    0 => None,
                    unit => Some(unit_id(unit)?),
                };
                Some(Field {
                    serial,
                    bus: field::Config {
                        format: serial.format,
                        period,
                        timeout,
                        retries,
                        turnaround,
                        heartbeat_timeout,
                    },
                    plc,
                })
            }
        };
        let battery = match r.array()? {
            [0] => Battery::Simulated,
            [1] => {
                let [unit] = r.array()?;
                let unit = unit_id(unit)?;
                let n = u16::from_be_bytes(r.array()?);
                let profile = Profile::decode(r.take(usize::from(n))?)?;
                if field.is_none() {
                    return Err(Invalid::NoFieldBus);
                }
                Battery::Field { unit, profile }
            }
            [kind] => return Err(Invalid::BatteryKind(kind)),
        };
        if !r.bytes.is_empty() {
            return Err(Invalid::Trailing);
        }
        Ok(Self {
            link,
            field,
            battery,
        })
    }
}

fn unit_id(unit: u8) -> Result<u8, Invalid> {
    if (1..=MAX_UNIT).contains(&unit) {
        Ok(unit)
    } else {
        Err(Invalid::Unit(unit))
    }
}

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

    fn serial(&mut self, serial: &Serial) -> Option<()> {
        let format = &serial.format;
        let parity = match format.parity {
            Parity::None => 0,
            Parity::Odd => 1,
            Parity::Even => 2,
        };
        let direction = match serial.direction {
            Direction::Auto => 0,
            Direction::Rts => 1,
        };
        self.bytes(&format.baud.to_be_bytes())?;
        self.bytes(&[parity, format.stop_bits, direction])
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

    fn flag(&mut self) -> Result<bool, Invalid> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            [other] => Err(Invalid::Flag(other)),
        }
    }

    fn millis(&mut self) -> Result<Duration, Invalid> {
        Ok(Duration::from_millis(u64::from(u16::from_be_bytes(
            self.array()?,
        ))))
    }

    fn serial(&mut self) -> Result<Serial, Invalid> {
        let baud = u32::from_be_bytes(self.array()?);
        let [parity, stop_bits, direction] = self.array()?;
        if !(1..=MAX_BAUD).contains(&baud) {
            return Err(Invalid::Baud(baud));
        }
        let parity = match parity {
            0 => Parity::None,
            1 => Parity::Odd,
            2 => Parity::Even,
            other => return Err(Invalid::Parity(other)),
        };
        if !matches!(stop_bits, 1 | 2) {
            return Err(Invalid::StopBits(stop_bits));
        }
        let direction = match direction {
            0 => Direction::Auto,
            1 => Direction::Rts,
            other => return Err(Invalid::Direction(other)),
        };
        Ok(Serial {
            format: Format {
                baud,
                parity,
                stop_bits,
            },
            direction,
        })
    }
}

#[cfg(test)]
mod tests;
