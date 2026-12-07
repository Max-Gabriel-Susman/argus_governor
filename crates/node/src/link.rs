//! The link between the gateway and the node, over COM3: Modbus RTU, with
//! the node as the slave and the gateway as the master. The gateway keeps
//! the uplink, the store and the host's session; it relays the host's
//! leases to the node and reads back what the node reports. It never issues
//! a lease, and nothing it writes changes the node's limits.
//!
//! Two blocks of holding registers, apart so a write to one can't touch the
//! other (docs/register-map.md has the table):
//!
//! - **The lease**, holding 0 to 12, written whole with one function code
//!   16 request. The node offers it to its controller only when the whole
//!   frame has arrived with a good CRC (the line's receiver drops anything
//!   else before it gets here), so a lease is applied whole or not at all.
//!   A lease the controller turns down is answered with exception 3
//!   (illegal data value), and the reason is in the telemetry; a write of
//!   part of the block, or anywhere else, with exception 2 (illegal data
//!   address).
//! - **The telemetry**, holding 100 to 135, read with function code 03:
//!   the boot nonce, where the lease stands, the output, the battery's and
//!   the PLC's last readings, and the node's own timings and counts.
//!
//! The lease's duration counts from when the lease came off the wire at the
//! node: the frame's last byte, not when the silence after it ended the
//! frame. The gateway relays the lease with the time it held it taken off
//! the duration ([`relayed`]), so the relay never stretches a lease.

use core::time::Duration;

use governor_core::lease::{BootNonce, IssuerId, Lease, LeaseStatus, Rejected};
use governor_core::time::Instant;
use governor_core::units::{Soc, Vars, Watts};
use governor_modbus::rtu::{self, MAX_ADU};
use governor_modbus::{Exception, ExceptionCode, Registers, Request, Response};

use crate::Odd;
use crate::plc::{self, Status};

pub mod master;
#[cfg(test)]
mod tests;

/// The node's unit ID on COM3. The link has one slave, so any would do;
/// this is the one both ends use.
pub const UNIT: u8 = 1;

/// The lease block: the issuer, the boot nonce (high word first), the
/// sequence, the real and reactive setpoints, and the duration in ms.
pub const LEASE: u16 = 0;
pub const LEASE_LEN: usize = 13;

/// The telemetry block.
pub const TELEMETRY: u16 = 100;
pub const TELEMETRY_LEN: usize = 36;

/// The telemetry block's version, its first register. A gateway that finds
/// another refuses the node rather than misread it.
pub const VERSION: u16 = 1;

/// Two registers, high word first, as every 32-bit value on the link is.
fn split(value: u32) -> [u16; 2] {
    [(value >> 16) as u16, value as u16]
}

fn join(high: u16, low: u16) -> u32 {
    u32::from(high) << 16 | u32::from(low)
}

/// Milliseconds as a u32, held at u32::MAX (49.7 days) for anything longer.
fn millis(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

/// The lease's registers.
pub fn encode_lease(lease: &Lease) -> [u16; LEASE_LEN] {
    let nonce = lease.boot_nonce.0;
    let [s0, s1] = split(lease.sequence);
    let [w0, w1] = split(lease.setpoint.0 as u32);
    let [v0, v1] = split(lease.reactive.0 as u32);
    let [d0, d1] = split(millis(lease.duration));
    [
        lease.issuer.0,
        (nonce >> 48) as u16,
        (nonce >> 32) as u16,
        (nonce >> 16) as u16,
        nonce as u16,
        s0,
        s1,
        w0,
        w1,
        v0,
        v1,
        d0,
        d1,
    ]
}

/// The lease the block's registers carry, or None if there aren't exactly
/// 13. Any 13 registers are a lease; whether it's one the node accepts is
/// the controller's to say.
pub fn decode_lease(words: &[u16]) -> Option<Lease> {
    let &[issuer, n0, n1, n2, n3, s0, s1, w0, w1, v0, v1, d0, d1] = words else {
        return None;
    };
    let nonce = [n0, n1, n2, n3]
        .iter()
        .fold(0_u64, |acc, &w| acc << 16 | u64::from(w));
    Some(Lease {
        issuer: IssuerId(issuer),
        boot_nonce: BootNonce(nonce),
        sequence: join(s0, s1),
        setpoint: Watts(join(w0, w1) as i32),
        reactive: Vars(join(v0, v1) as i32),
        duration: Duration::from_millis(u64::from(join(d0, d1))),
    })
}

/// The lease to relay, `held` after the gateway received it: the same
/// lease with `held` taken off its duration, whole milliseconds rounded
/// down, so the node never holds it past when the gateway would have. None
/// once nothing of it is left.
pub fn relayed(lease: &Lease, held: Duration) -> Option<Lease> {
    let left = lease.duration.checked_sub(held)?;
    let left = Duration::from_millis(u64::from(millis(left)));
    if left.is_zero() {
        return None;
    }
    Some(Lease {
        duration: left,
        ..*lease
    })
}

/// What the node reports of the battery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Battery {
    /// The node drives a simulated battery of its own, with nothing to
    /// report beyond the output it's given.
    Simulated,
    /// A fresh reading over the field bus, in W and var.
    Fresh { output_w: i32, output_var: i32 },
    /// No fresh reading.
    Silent,
}

/// What the node reports of the PLC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plc {
    /// No PLC on the node's field bus.
    Absent,
    /// A fresh reading of the trip's state block.
    Fresh(Status),
    /// No fresh reading.
    Silent,
}

/// The telemetry block, as the node reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Telemetry {
    /// This start's nonce, for the host to quote in its leases.
    pub boot_nonce: BootNonce,
    pub lease: LeaseStatus,
    /// The last sequence the controller accepted, for the birth.
    pub last_sequence: Option<u32>,
    /// What came of the last lease offered: None before the first.
    pub last_offer: Option<Result<(), Rejected>>,
    /// The output, in whole W and var, rounded halves away from zero.
    pub output_w: i32,
    pub output_var: i32,
    /// The state of charge the controller steps with: None when unknown.
    pub soc: Option<Soc>,
    pub battery: Battery,
    pub plc: Plc,
    /// The widest gap between two control steps over the last second, in ms.
    pub widest_step_ms: u16,
    /// How long the last full poll of the field bus took, in ms.
    pub cycle_ms: u16,
    /// Requests on the field bus that got no answer in time, since the
    /// node started, counted modulo 65536.
    pub field_timeouts: u16,
    /// Frames dropped on COM3 and on COM2 (a gap, a line error, a bad
    /// CRC), since the node started, counted modulo 65536.
    pub link_dropped: u16,
    pub field_dropped: u16,
}

/// Milliwatts as whole watts, halves away from zero, held to an i32.
pub fn whole(milli: i64) -> i32 {
    let milli = i128::from(milli);
    let rounded = (milli + 500 * milli.signum()) / 1000;
    rounded.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
}

fn rejected_code(why: Rejected) -> u16 {
    match why {
        Rejected::WrongIssuer => 2,
        Rejected::WrongBootNonce => 3,
        Rejected::StaleSequence => 4,
        Rejected::ZeroDuration => 5,
    }
}

impl Telemetry {
    /// The block's registers, from holding 100.
    pub fn encode(&self) -> [u16; TELEMETRY_LEN] {
        let mut w = [0; TELEMETRY_LEN];
        let nonce = self.boot_nonce.0;
        w[0] = VERSION;
        w[1..5].copy_from_slice(&[
            (nonce >> 48) as u16,
            (nonce >> 32) as u16,
            (nonce >> 16) as u16,
            nonce as u16,
        ]);
        let (state, time, setpoint, reactive) = match self.lease {
            LeaseStatus::NeverHeld => (0, 0, 0, 0),
            LeaseStatus::Valid {
                setpoint,
                reactive,
                remaining,
            } => (1, millis(remaining), setpoint.0, reactive.0),
            LeaseStatus::Lapsed { since } => (2, millis(since), 0, 0),
        };
        w[5] = state;
        w[6..8].copy_from_slice(&split(time));
        w[8..10].copy_from_slice(&split(setpoint as u32));
        w[10..12].copy_from_slice(&split(reactive as u32));
        w[12] = u16::from(self.last_sequence.is_some());
        w[13..15].copy_from_slice(&split(self.last_sequence.unwrap_or(0)));
        w[15] = match self.last_offer {
            None => 0,
            Some(Ok(())) => 1,
            Some(Err(why)) => rejected_code(why),
        };
        w[16..18].copy_from_slice(&split(self.output_w as u32));
        w[18..20].copy_from_slice(&split(self.output_var as u32));
        w[20] = self.soc.map_or(0xFFFF, Soc::permille);
        let (battery, bw, bvar) = match self.battery {
            Battery::Simulated => (0, 0, 0),
            Battery::Fresh {
                output_w,
                output_var,
            } => (1, output_w, output_var),
            Battery::Silent => (2, 0, 0),
        };
        w[21] = battery;
        w[22..24].copy_from_slice(&split(bw as u32));
        w[24..26].copy_from_slice(&split(bvar as u32));
        let (plc, block) = match self.plc {
            Plc::Absent => (0, [0; 4]),
            Plc::Fresh(status) => (1, status.words()),
            Plc::Silent => (2, [0; 4]),
        };
        w[26] = plc;
        w[27..31].copy_from_slice(&block);
        w[31] = self.widest_step_ms;
        w[32] = self.cycle_ms;
        w[33] = self.field_timeouts;
        w[34] = self.link_dropped;
        w[35] = self.field_dropped;
        w
    }

    /// The telemetry the block's registers carry. Anything the block can't
    /// mean (another version, a state or a flag out of range) is refused
    /// with the register that holds it, rather than read as a guess.
    pub fn decode(w: &[u16]) -> Result<Self, Odd> {
        let odd = |offset: usize, value: u16| Odd {
            address: TELEMETRY + offset as u16,
            value,
        };
        if w.len() != TELEMETRY_LEN {
            return Err(odd(0, w.len() as u16));
        }
        if w[0] != VERSION {
            return Err(odd(0, w[0]));
        }
        let nonce = w[1..5]
            .iter()
            .fold(0_u64, |acc, &x| acc << 16 | u64::from(x));
        let pair = |at: usize| join(w[at], w[at + 1]);
        let time = Duration::from_millis(u64::from(pair(6)));
        let lease = match w[5] {
            0 => LeaseStatus::NeverHeld,
            1 => LeaseStatus::Valid {
                setpoint: Watts(pair(8) as i32),
                reactive: Vars(pair(10) as i32),
                remaining: time,
            },
            2 => LeaseStatus::Lapsed { since: time },
            other => return Err(odd(5, other)),
        };
        let last_sequence = match w[12] {
            0 => None,
            1 => Some(pair(13)),
            other => return Err(odd(12, other)),
        };
        let last_offer = match w[15] {
            0 => None,
            1 => Some(Ok(())),
            2 => Some(Err(Rejected::WrongIssuer)),
            3 => Some(Err(Rejected::WrongBootNonce)),
            4 => Some(Err(Rejected::StaleSequence)),
            5 => Some(Err(Rejected::ZeroDuration)),
            other => return Err(odd(15, other)),
        };
        let soc = match w[20] {
            0xFFFF => None,
            permille @ 0..=1000 => Some(Soc::from_permille(permille)),
            other => return Err(odd(20, other)),
        };
        let battery = match w[21] {
            0 => Battery::Simulated,
            1 => Battery::Fresh {
                output_w: pair(22) as i32,
                output_var: pair(24) as i32,
            },
            2 => Battery::Silent,
            other => return Err(odd(21, other)),
        };
        let plc = match w[26] {
            0 => Plc::Absent,
            1 => Plc::Fresh(plc::decode(&w[27..31], TELEMETRY + 27)?),
            2 => Plc::Silent,
            other => return Err(odd(26, other)),
        };
        Ok(Self {
            boot_nonce: BootNonce(nonce),
            lease,
            last_sequence,
            last_offer,
            output_w: pair(16) as i32,
            output_var: pair(18) as i32,
            soc,
            battery,
            plc,
            widest_step_ms: w[31],
            cycle_ms: w[32],
            field_timeouts: w[33],
            link_dropped: w[34],
            field_dropped: w[35],
        })
    }
}

/// What the slave acts on: the node's controller and what it reports.
pub trait Node {
    /// Offers a lease that came off the wire at `at`.
    fn offer(&mut self, lease: &Lease, at: Instant) -> Result<Instant, Rejected>;
    /// The telemetry block as it stands at `now`.
    fn telemetry(&self, now: Instant) -> Telemetry;
}

/// The node's side of the link: requests in, replies out, with no I/O.
#[derive(Clone, Copy, Debug)]
pub struct Slave {
    pub unit: u8,
}

impl Slave {
    pub const fn new(unit: u8) -> Self {
        Self { unit }
    }

    /// Handles a frame that arrived whole with a good CRC, its last byte at
    /// `at`: the reply frame, written into `out`, and its length, or None
    /// when there's nothing to send. Frames for other units and broadcasts
    /// get no reply and change nothing: a lease applies only when it's
    /// addressed to the node, so the gateway hears whether it took.
    pub fn handle(
        &self,
        node: &mut impl Node,
        address: u8,
        pdu: &[u8],
        at: Instant,
        out: &mut [u8; MAX_ADU],
    ) -> Option<usize> {
        if address != self.unit {
            return None;
        }
        let exception =
            |function: u8, code: ExceptionCode| Response::Exception(Exception { function, code });
        let telemetry;
        let response = match Request::decode(pdu) {
            Err(e) => {
                // Nothing to answer a frame so broken there's no function
                // code (an empty PDU).
                let &function = pdu.first()?;
                exception(function & 0x7F, e.exception()?)
            }
            Ok(Request::WriteMultipleRegisters { address, values }) => {
                if address != LEASE || values.len() != LEASE_LEN {
                    // Part of the lease block, or another register.
                    exception(
                        governor_modbus::WRITE_MULTIPLE_REGISTERS,
                        ExceptionCode::IllegalDataAddress,
                    )
                } else {
                    let mut words = [0; LEASE_LEN];
                    let lease = values.copy_to(&mut words).ok().and_then(decode_lease)?;
                    match node.offer(&lease, at) {
                        Ok(_) => Response::WriteMultipleRegisters {
                            address,
                            quantity: LEASE_LEN as u16,
                        },
                        Err(_) => exception(
                            governor_modbus::WRITE_MULTIPLE_REGISTERS,
                            ExceptionCode::IllegalDataValue,
                        ),
                    }
                }
            }
            Ok(Request::ReadHoldingRegisters { address, quantity }) => {
                let start = usize::from(address).checked_sub(usize::from(TELEMETRY));
                match start.map(|start| (start, start + usize::from(quantity))) {
                    Some((start, end)) if end <= TELEMETRY_LEN => {
                        telemetry = node.telemetry(at).encode();
                        Response::ReadHoldingRegisters {
                            values: Registers::Words(&telemetry[start..end]),
                        }
                    }
                    // Below the block, or past its end.
                    _ => exception(
                        governor_modbus::READ_HOLDING_REGISTERS,
                        ExceptionCode::IllegalDataAddress,
                    ),
                }
            }
            // Nothing on the node is written one register at a time.
            Ok(Request::WriteSingleRegister { .. }) => exception(
                governor_modbus::WRITE_SINGLE_REGISTER,
                ExceptionCode::IllegalFunction,
            ),
        };
        rtu::encode(out, self.unit, &response).ok()
    }
}
