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
//! - **The boot record**, holding 200 to 226, read with function code 03:
//!   the boot nonce, then which kernel the loader booted, whether as a
//!   fallback, its version and security version, and the security floor
//!   (docs/signed-boot.md). It doesn't change until the node starts again,
//!   and the nonce ties it to that start, so a record read across a
//!   restart isn't taken for the start before it.
//! - **The attestation**, holding 400 to 607, read with function code 03
//!   in two parts of 104 registers, 400 and 504, each starting with the
//!   block's version and the boot nonce: whether the loader had the TPM
//!   measure and quote this start, and if so the quote, its signature, the
//!   attestation key and PCRs 7 and 12 (docs/attestation.md). Like the boot
//!   record, it doesn't change until the node starts again.
//! - **The restart request**, holding 300 to 304, written whole with
//!   function code 16: the boot nonce of the start it's meant for, then a
//!   fixed word. The node answers and then resets the machine, but only if
//!   the nonce is its own, so a request delayed or repeated past one
//!   restart can't restart the next start; any other nonce or word is
//!   answered with exception 3, and a part of the block with exception 2.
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

pub mod mailbox;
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

/// The boot record's block.
pub const BOOT: u16 = 200;
pub const BOOT_LEN: usize = 27;

/// The boot record block's version, its first register.
pub const BOOT_VERSION: u16 = 1;

/// The attestation's block, read in [`ATTEST_PARTS`] parts of
/// [`ATTEST_PART`] registers: a read of all of it is longer than a Modbus
/// read can be (125 registers).
pub const ATTEST: u16 = 400;
pub const ATTEST_PART: usize = 104;
pub const ATTEST_PARTS: usize = 2;
pub const ATTEST_LEN: usize = ATTEST_PART * ATTEST_PARTS;

/// The attestation block's version, the first register of each part.
pub const ATTEST_VERSION: u16 = 1;

/// The registers of each part after its version and the boot nonce.
const ATTEST_PAYLOAD: usize = ATTEST_PART - 5;

/// The longest quote the block carries, in bytes.
pub const QUOTE_MAX: usize = 192;

/// The restart request's block: the boot nonce, high word first, then
/// [`RESTART_WORD`].
pub const RESTART: u16 = 300;
pub const RESTART_LEN: usize = 5;

/// The restart request's last register, "RS" in ASCII: a write of the
/// block with anything else there is refused, so a stray write of the
/// right length isn't a restart.
pub const RESTART_WORD: u16 = 0x5253;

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

/// Where the kernel the node runs came from, as the loader's handoff says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootSource {
    /// The kernel built into the loader.
    BuiltIn,
    SlotA,
    SlotB,
}

impl BootSource {
    /// From the handoff's code, the one the boot block carries too: 0, 1
    /// or 2.
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::BuiltIn),
            1 => Some(Self::SlotA),
            2 => Some(Self::SlotB),
            _ => None,
        }
    }

    pub fn code(self) -> u16 {
        match self {
            Self::BuiltIn => 0,
            Self::SlotA => 1,
            Self::SlotB => 2,
        }
    }

    /// The slot's name as the boot medium spells it, or None for the
    /// built-in kernel.
    pub fn slot(self) -> Option<&'static str> {
        match self {
            Self::BuiltIn => None,
            Self::SlotA => Some("a"),
            Self::SlotB => Some("b"),
        }
    }
}

impl core::fmt::Display for BootSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.slot() {
            Some(name) => write!(f, "slot {name}"),
            None => f.write_str("the built-in kernel"),
        }
    }
}

/// The boot record: which kernel this start runs (docs/signed-boot.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootRecord {
    pub source: BootSource,
    /// Not the first kernel the loader tried.
    pub fallback: bool,
    /// Its version as signed, padded with zero bytes.
    pub version: [u8; 32],
    pub security_version: u32,
    /// The security floor after this boot.
    pub floor: u32,
}

impl BootRecord {
    /// The record of a node with no loader in front of it: the one inside
    /// the gateway, and the tests'. Built in, version "simulated", at
    /// security version 0 with no floor.
    pub const SIMULATED: Self = {
        let mut version = [0; 32];
        let text = b"simulated";
        let mut i = 0;
        while i < text.len() {
            version[i] = text[i];
            i += 1;
        }
        Self {
            source: BootSource::BuiltIn,
            fallback: false,
            version,
            security_version: 0,
            floor: 0,
        }
    };

    /// The version as text: up to the first zero byte, and empty if that
    /// isn't UTF-8.
    pub fn version(&self) -> &str {
        let end = self.version.iter().position(|&b| b == 0).unwrap_or(32);
        core::str::from_utf8(&self.version[..end]).unwrap_or("")
    }

    /// The block's registers, from holding 200, for the start with
    /// `nonce`: the block's version, the nonce, the source, the fallback
    /// flag, the security version and the floor, then the kernel's version
    /// in 32 bytes, two to a register, the first in the high byte.
    pub fn encode(&self, nonce: BootNonce) -> [u16; BOOT_LEN] {
        let mut w = [0; BOOT_LEN];
        let n = nonce.0;
        w[0] = BOOT_VERSION;
        w[1..5].copy_from_slice(&[
            (n >> 48) as u16,
            (n >> 32) as u16,
            (n >> 16) as u16,
            n as u16,
        ]);
        w[5] = self.source.code();
        w[6] = u16::from(self.fallback);
        w[7..9].copy_from_slice(&split(self.security_version));
        w[9..11].copy_from_slice(&split(self.floor));
        for (word, pair) in w[11..].iter_mut().zip(self.version.as_chunks::<2>().0) {
            *word = u16::from_be_bytes(*pair);
        }
        w
    }

    /// The start's nonce and the record the block's registers carry,
    /// refusing what the block can't mean with the register that holds it.
    pub fn decode(w: &[u16]) -> Result<(BootNonce, Self), Odd> {
        let odd = |offset: usize, value: u16| Odd {
            address: BOOT + offset as u16,
            value,
        };
        if w.len() != BOOT_LEN {
            return Err(odd(0, w.len() as u16));
        }
        if w[0] != BOOT_VERSION {
            return Err(odd(0, w[0]));
        }
        let nonce = w[1..5]
            .iter()
            .fold(0_u64, |acc, &x| acc << 16 | u64::from(x));
        let source = BootSource::from_code(u32::from(w[5])).ok_or(odd(5, w[5]))?;
        let fallback = match w[6] {
            0 => false,
            1 => true,
            other => return Err(odd(6, other)),
        };
        let mut version = [0; 32];
        for (pair, word) in version.as_chunks_mut::<2>().0.iter_mut().zip(&w[11..]) {
            *pair = word.to_be_bytes();
        }
        let record = Self {
            source,
            fallback,
            version,
            security_version: join(w[7], w[8]),
            floor: join(w[9], w[10]),
        };
        Ok((BootNonce(nonce), record))
    }
}

/// What the loader's TPM did at this start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Measured into PCR 12 and quoted.
    Quoted,
    /// No TPM 2.0 through the firmware, or no loader that measures (the
    /// node inside the gateway): nothing measured.
    NoTpm,
    /// Measured, but the medium had no nonce from the gateway: no quote.
    NoNonce,
    /// A step failed, with its code (docs/attestation.md lists both).
    Failed { step: u16, code: u32 },
}

/// The attestation: what the TPM said of this start (docs/attestation.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attestation {
    pub outcome: Outcome,
    /// PCRs 7 and 12, SHA-256 bank, as the TPM read them: zero when
    /// nothing was read.
    pub pcr7: [u8; 32],
    pub pcr12: [u8; 32],
    /// The attestation key's public point, x then y.
    pub key: [u8; 64],
    /// The quote's ECDSA signature, r then s.
    pub signature: [u8; 64],
    /// The quote structure the TPM signed: `quote_len` bytes of it.
    pub quote: [u8; QUOTE_MAX],
    pub quote_len: u16,
}

impl Attestation {
    /// Nothing measured.
    pub const NONE: Self = Self {
        outcome: Outcome::NoTpm,
        pcr7: [0; 32],
        pcr12: [0; 32],
        key: [0; 64],
        signature: [0; 64],
        quote: [0; QUOTE_MAX],
        quote_len: 0,
    };

    /// The signed quote structure.
    pub fn quote(&self) -> &[u8] {
        &self.quote[..usize::from(self.quote_len).min(QUOTE_MAX)]
    }

    /// The payload: the outcome, the step and the code, the quote's
    /// length, then the PCRs, the key, the signature and the quote, two
    /// bytes to a register, the first in the high byte.
    fn payload(&self) -> [u16; ATTEST_PAYLOAD * ATTEST_PARTS] {
        let mut w = [0; ATTEST_PAYLOAD * ATTEST_PARTS];
        let (kind, step, code) = match self.outcome {
            Outcome::Quoted => (0, 0, 0),
            Outcome::NoTpm => (1, 0, 0),
            Outcome::NoNonce => (2, 0, 0),
            Outcome::Failed { step, code } => (3, step, code),
        };
        w[0] = kind;
        w[1] = step;
        w[2..4].copy_from_slice(&split(code));
        w[4] = self.quote_len;
        let mut at = 5;
        for field in [
            &self.pcr7[..],
            &self.pcr12[..],
            &self.key[..],
            &self.signature[..],
            &self.quote[..],
        ] {
            for pair in field.as_chunks::<2>().0 {
                w[at] = u16::from_be_bytes(*pair);
                at += 1;
            }
        }
        w
    }

    /// The block's registers, from holding 400, for the start with
    /// `nonce`: each part its version, the nonce, then its share of the
    /// payload.
    pub fn encode(&self, nonce: BootNonce) -> [u16; ATTEST_LEN] {
        let payload = self.payload();
        let mut w = [0; ATTEST_LEN];
        let n = nonce.0;
        for (part, share) in w
            .as_chunks_mut::<ATTEST_PART>()
            .0
            .iter_mut()
            .zip(payload.as_chunks::<ATTEST_PAYLOAD>().0)
        {
            part[0] = ATTEST_VERSION;
            part[1..5].copy_from_slice(&[
                (n >> 48) as u16,
                (n >> 32) as u16,
                (n >> 16) as u16,
                n as u16,
            ]);
            part[5..].copy_from_slice(share);
        }
        w
    }

    /// The start's nonce from one part's registers, checking its version.
    pub fn part_nonce(part: &[u16], index: usize) -> Result<BootNonce, Odd> {
        let base = ATTEST + (index * ATTEST_PART) as u16;
        if part.len() != ATTEST_PART {
            return Err(Odd {
                address: base,
                value: part.len() as u16,
            });
        }
        if part[0] != ATTEST_VERSION {
            return Err(Odd {
                address: base,
                value: part[0],
            });
        }
        Ok(BootNonce(
            part[1..5]
                .iter()
                .fold(0_u64, |acc, &x| acc << 16 | u64::from(x)),
        ))
    }

    /// The start's nonce and the attestation the whole block's registers
    /// carry, refusing parts of two starts, or what the block can't mean,
    /// with the register that holds it.
    pub fn decode(w: &[u16]) -> Result<(BootNonce, Self), Odd> {
        if w.len() != ATTEST_LEN {
            return Err(Odd {
                address: ATTEST,
                value: w.len() as u16,
            });
        }
        let nonce = Self::part_nonce(&w[..ATTEST_PART], 0)?;
        let second = Self::part_nonce(&w[ATTEST_PART..], 1)?;
        if second != nonce {
            return Err(Odd {
                address: ATTEST + ATTEST_PART as u16 + 4,
                value: w[ATTEST_PART + 4],
            });
        }
        let mut payload = [0_u16; ATTEST_PAYLOAD * ATTEST_PARTS];
        payload[..ATTEST_PAYLOAD].copy_from_slice(&w[5..ATTEST_PART]);
        payload[ATTEST_PAYLOAD..].copy_from_slice(&w[ATTEST_PART + 5..]);
        // The register at payload offset `i`.
        let odd = |i: usize| {
            let (part, offset) = (i / ATTEST_PAYLOAD, i % ATTEST_PAYLOAD);
            Odd {
                address: ATTEST + (part * ATTEST_PART + 5 + offset) as u16,
                value: payload[i],
            }
        };
        let code = join(payload[2], payload[3]);
        let outcome = match (payload[0], payload[1], code) {
            (0, 0, 0) => Outcome::Quoted,
            (1, 0, 0) => Outcome::NoTpm,
            (2, 0, 0) => Outcome::NoNonce,
            (3, step, code) => Outcome::Failed { step, code },
            (0..=2, 0, _) => return Err(odd(if payload[2] != 0 { 2 } else { 3 })),
            (0..=2, _, _) => return Err(odd(1)),
            _ => return Err(odd(0)),
        };
        let quote_len = payload[4];
        if usize::from(quote_len) > QUOTE_MAX || (outcome != Outcome::Quoted && quote_len != 0) {
            return Err(odd(4));
        }
        let mut a = Self {
            outcome,
            quote_len,
            ..Self::NONE
        };
        let mut at = 5;
        for field in [
            &mut a.pcr7[..],
            &mut a.pcr12[..],
            &mut a.key[..],
            &mut a.signature[..],
            &mut a.quote[..],
        ] {
            for pair in field.as_chunks_mut::<2>().0 {
                *pair = payload[at].to_be_bytes();
                at += 1;
            }
        }
        // The spare register, and the quote's bytes past its length, are
        // zero: anything else isn't this layout.
        if let Some(i) = (at..payload.len()).find(|&i| payload[i] != 0) {
            return Err(odd(i));
        }
        let quote_start = 5 + 16 + 16 + 32 + 32;
        if let Some(i) = (usize::from(quote_len)..QUOTE_MAX).find(|&i| a.quote[i] != 0) {
            return Err(odd(quote_start + i / 2));
        }
        Ok((nonce, a))
    }
}

/// The restart request's registers, for the start with `nonce`.
pub fn encode_restart(nonce: BootNonce) -> [u16; RESTART_LEN] {
    let n = nonce.0;
    [
        (n >> 48) as u16,
        (n >> 32) as u16,
        (n >> 16) as u16,
        n as u16,
        RESTART_WORD,
    ]
}

/// The nonce a restart request names, or None if its last word isn't
/// [`RESTART_WORD`] or there aren't exactly five registers.
pub fn decode_restart(words: &[u16]) -> Option<BootNonce> {
    let &[n0, n1, n2, n3, RESTART_WORD] = words else {
        return None;
    };
    Some(BootNonce(
        [n0, n1, n2, n3]
            .iter()
            .fold(0_u64, |acc, &w| acc << 16 | u64::from(w)),
    ))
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
    /// The boot record.
    fn boot(&self) -> BootRecord;
    /// The attestation: none unless the node's loader measured it.
    fn attestation(&self) -> Attestation {
        Attestation::NONE
    }
    /// A restart request for the start with `nonce`: true if that is this
    /// start, and the node will reset once the reply has gone.
    fn restart(&mut self, nonce: BootNonce) -> bool;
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
        let words: [u16; ATTEST_LEN];
        let response = match Request::decode(pdu) {
            Err(e) => {
                // Nothing to answer a frame so broken there's no function
                // code (an empty PDU).
                let &function = pdu.first()?;
                exception(function & 0x7F, e.exception()?)
            }
            Ok(Request::WriteMultipleRegisters { address, values })
                if address == RESTART && values.len() == RESTART_LEN =>
            {
                let mut words = [0; RESTART_LEN];
                values.copy_to(&mut words).ok()?;
                match decode_restart(&words) {
                    Some(nonce) if node.restart(nonce) => Response::WriteMultipleRegisters {
                        address,
                        quantity: RESTART_LEN as u16,
                    },
                    _ => exception(
                        governor_modbus::WRITE_MULTIPLE_REGISTERS,
                        ExceptionCode::IllegalDataValue,
                    ),
                }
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
                // The block the read starts in, and where in it; a read
                // stays inside one block.
                let (start, len) = if address >= ATTEST {
                    (usize::from(address - ATTEST), ATTEST_LEN)
                } else if address >= BOOT {
                    (usize::from(address - BOOT), BOOT_LEN)
                } else if address >= TELEMETRY {
                    (usize::from(address - TELEMETRY), TELEMETRY_LEN)
                } else {
                    (usize::MAX, 0)
                };
                let end = start.saturating_add(usize::from(quantity));
                if end <= len {
                    let mut all = [0; ATTEST_LEN];
                    let nonce = node.telemetry(at).boot_nonce;
                    match len {
                        ATTEST_LEN => all = node.attestation().encode(nonce),
                        BOOT_LEN => all[..BOOT_LEN].copy_from_slice(&node.boot().encode(nonce)),
                        _ => all[..TELEMETRY_LEN].copy_from_slice(&node.telemetry(at).encode()),
                    }
                    words = all;
                    Response::ReadHoldingRegisters {
                        values: Registers::Words(&words[start..end]),
                    }
                } else {
                    // Below the blocks, between them, or past one's end.
                    exception(
                        governor_modbus::READ_HOLDING_REGISTERS,
                        ExceptionCode::IllegalDataAddress,
                    )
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
