//! How the node is wired: the serial line to the gateway, what carries the
//! field (the RS-485 bus or the field network) and what's on it, and where
//! its battery is. The node reads it in a binary form, from QEMU's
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
//! | 1 | the field: 0 none, 1 the RS-485 bus on COM2, 2 the field network on the second Ethernet port |
//! | 17 | on the bus: its line as above (7), the cycle's period, the slave timeout and the turnaround allowance in ms (2 each), the retries (1), the heartbeat timeout in ms (2), the PLC's unit ID (1, 0 for none), and 1 spare byte, 0 |
//! | 28 | on the network: the node's IPv4 address (4) and prefix length (1), the timings as on the bus (9), the PLC's unit ID (1, 0 for none), the PLC's IPv4 address (4) and TCP port (2), the battery controller's IPv4 address (4) and TCP port (2), and 1 spare byte, 0. An address and port with nothing there are 0 |
//! | 1 | the battery: 0 simulated in the node, 1 on the field bus |
//! | 3 + n | a battery on the field bus: its unit ID (1), its profile's length (2), the profile in its own binary form (n) |
//! | 2 | the CRC-16 of everything before it, Modbus's, low byte first as on the wire |
//!
//! The field network has no router and no name service: the PLC and the
//! battery's controller are on the node's own subnet, by address. Field 2
//! came after the rest, in the same version, as the bytes of a
//! configuration without it didn't change; a node from before it refuses
//! one with it, as a byte that can only be 0 or 1.

use core::fmt;
use core::time::Duration;

use governor_modbus::rtu::{self, line::Format, line::Parity};

use crate::field::{self, MAX_UNIT};
use crate::profile::{self, Profile};

const MAGIC: [u8; 4] = *b"GNOD";
const VERSION: u8 = 1;

/// The longest configuration in binary.
pub const MAX_ENCODED: usize = 4 + 1 + 7 + 1 + 28 + 1 + 3 + profile::MAX_ENCODED + 2;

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

/// The field, with the node as its master.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    pub carrier: Carrier,
    /// Its timings. `bus.wire` follows `carrier`.
    pub bus: field::Config,
    /// The PLC's unit ID, if there's a PLC on the field.
    pub plc: Option<u8>,
}

/// What carries the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carrier {
    /// The RS-485 bus on COM2.
    Serial(Serial),
    /// The field network on the second Ethernet port.
    Network(Network),
}

/// The node on the field network, and where its slaves listen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    /// The node's own IPv4 address.
    pub address: [u8; 4],
    /// The subnet's prefix length, 8 to 30.
    pub prefix: u8,
    /// The PLC, with a PLC.
    pub plc: Option<Endpoint>,
    /// The battery's controller, with the battery on the field.
    pub battery: Option<Endpoint>,
}

/// An IPv4 address and TCP port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: [u8; 4],
    pub port: u16,
}

impl Network {
    /// Whether `address` is a host on the node's subnet: not the subnet's
    /// own address or its broadcast.
    pub fn on_link(&self, address: [u8; 4]) -> bool {
        let host_bits = 32_u32.saturating_sub(u32::from(self.prefix));
        let mask = u32::MAX.checked_shl(host_bits).unwrap_or(0);
        let ours = u32::from_be_bytes(self.address);
        let theirs = u32::from_be_bytes(address);
        theirs & mask == ours & mask && theirs & !mask != 0 && theirs & !mask != !mask
    }
}

impl Field {
    /// The serial line, on the RS-485 bus.
    pub fn serial(&self) -> Option<&Serial> {
        match &self.carrier {
            Carrier::Serial(serial) => Some(serial),
            Carrier::Network(_) => None,
        }
    }

    /// The network, on the field network.
    pub fn network(&self) -> Option<&Network> {
        match &self.carrier {
            Carrier::Network(network) => Some(network),
            Carrier::Serial(_) => None,
        }
    }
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
    /// The field, if the node has one.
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
    /// The node's address or prefix on the field network won't do.
    Address,
    /// A slave's address or port on the field network won't do: off the
    /// node's subnet, the node's own, or port 0.
    Endpoint,
    /// A slave on the field network with no address, or an address with no
    /// slave.
    Endpoints,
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
            Self::Address => f.write_str(
                "the node's address on the field network isn't a host address, or its prefix isn't 8 to 30",
            ),
            Self::Endpoint => f.write_str(
                "a slave's address on the field network is off the node's subnet or the node's own, or its port is 0",
            ),
            Self::Endpoints => f.write_str(
                "the field network's slaves and their addresses don't match: each needs one, and only they",
            ),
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
                match &field.carrier {
                    Carrier::Serial(serial) => {
                        w.bytes(&[1])?;
                        w.serial(serial)?;
                    }
                    Carrier::Network(network) => {
                        w.bytes(&[2])?;
                        w.bytes(&network.address)?;
                        w.bytes(&[network.prefix])?;
                    }
                }
                let bus = &field.bus;
                w.bytes(&millis(bus.period).to_be_bytes())?;
                w.bytes(&millis(bus.timeout).to_be_bytes())?;
                w.bytes(&millis(bus.turnaround).to_be_bytes())?;
                w.bytes(&[bus.retries])?;
                w.bytes(&millis(bus.heartbeat_timeout).to_be_bytes())?;
                w.bytes(&[field.plc.unwrap_or(0)])?;
                if let Carrier::Network(network) = &field.carrier {
                    w.endpoint(network.plc)?;
                    w.endpoint(network.battery)?;
                }
                w.bytes(&[0])?;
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
        let field = match r.array()? {
            [0] => None,
            [kind @ (1 | 2)] => {
                let (carrier, wire) = if kind == 1 {
                    let serial = r.serial()?;
                    (Carrier::Serial(serial), field::Wire::Rtu(serial.format))
                } else {
                    let address = r.array()?;
                    let [prefix] = r.array()?;
                    let network = Network {
                        address,
                        prefix,
                        plc: None,
                        battery: None,
                    };
                    (Carrier::Network(network), field::Wire::Tcp)
                };
                let period = r.millis()?;
                let timeout = r.millis()?;
                let turnaround = r.millis()?;
                let [retries] = r.array()?;
                let heartbeat_timeout = r.millis()?;
                let [plc] = r.array()?;
                let carrier = match carrier {
                    Carrier::Network(mut network) => {
                        network.plc = r.endpoint()?;
                        network.battery = r.endpoint()?;
                        Carrier::Network(network)
                    }
                    serial => serial,
                };
                let [spare] = r.array()?;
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
                    carrier,
                    bus: field::Config {
                        wire,
                        period,
                        timeout,
                        retries,
                        turnaround,
                        heartbeat_timeout,
                    },
                    plc,
                })
            }
            [other] => return Err(Invalid::Flag(other)),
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
        if let Some(network) = field.as_ref().and_then(Field::network) {
            check_network(
                network,
                field.as_ref().is_some_and(|f| f.plc.is_some()),
                matches!(battery, Battery::Field { .. }),
            )?;
        }
        Ok(Self {
            link,
            field,
            battery,
        })
    }
}

/// The node's address and its slaves', as [`Invalid::Address`],
/// [`Invalid::Endpoint`] and [`Invalid::Endpoints`] say.
fn check_network(network: &Network, plc: bool, battery: bool) -> Result<(), Invalid> {
    if !(8..=30).contains(&network.prefix) || !network.on_link(network.address) {
        return Err(Invalid::Address);
    }
    let [first, ..] = network.address;
    // Loopback, multicast and the reserved block above it aren't host
    // addresses on a wire.
    if first == 127 || first >= 224 {
        return Err(Invalid::Address);
    }
    if network.plc.is_some() != plc || network.battery.is_some() != battery {
        return Err(Invalid::Endpoints);
    }
    // A port of 0 was refused as it was read.
    for end in network.plc.iter().chain(network.battery.iter()) {
        if end.address == network.address || !network.on_link(end.address) {
            return Err(Invalid::Endpoint);
        }
    }
    Ok(())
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

    fn endpoint(&mut self, end: Option<Endpoint>) -> Option<()> {
        let end = end.unwrap_or(Endpoint {
            address: [0; 4],
            port: 0,
        });
        self.bytes(&end.address)?;
        self.bytes(&end.port.to_be_bytes())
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

    /// An address and port, or None for all zeros. A zero address with a
    /// port, or a port of 0 with an address, is one that won't do.
    fn endpoint(&mut self) -> Result<Option<Endpoint>, Invalid> {
        let address: [u8; 4] = self.array()?;
        let port = u16::from_be_bytes(self.array()?);
        match (address == [0; 4], port == 0) {
            (true, true) => Ok(None),
            (false, false) => Ok(Some(Endpoint { address, port })),
            _ => Err(Invalid::Endpoint),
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
