//! The PHY's registers through MDIC (IEEE 802.3 clause 22): a read or write
//! is one write to MDIC, then a poll for its ready bit.

use crate::regs::{self, mdic};
use crate::steps::{Clock, Registers, Timeout, poll};
use core::fmt;

/// Clause 22's registers this driver uses.
pub const BMCR: u8 = 0;
pub const BMSR: u8 = 1;
pub const PHYID1: u8 = 2;
pub const PHYID2: u8 = 3;

pub mod bmcr {
    pub const RESTART_AUTONEG: u16 = 1 << 9;
    pub const AUTONEG_ENABLE: u16 = 1 << 12;
}

pub mod bmsr {
    pub const LINK: u16 = 1 << 2;
    pub const AUTONEG_COMPLETE: u16 = 1 << 5;
}

pub const WITHIN_US: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    Timeout(Timeout),
    /// MDIC's error bit: nothing answered at that address, or the register
    /// isn't there.
    NoAnswer {
        phy: u8,
        register: u8,
    },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Timeout(t) => write!(f, "the PHY: {t}"),
            Problem::NoAnswer { phy, register } => write!(
                f,
                "the PHY at MDIO address {phy} didn't answer for register {register}"
            ),
        }
    }
}

fn command(phy: u8, register: u8) -> u32 {
    (u32::from(phy & 0x1F) << mdic::PHY_SHIFT) | (u32::from(register & 0x1F) << mdic::REG_SHIFT)
}

pub fn read(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    phy: u8,
    register: u8,
) -> Result<u16, Problem> {
    registers.write(regs::MDIC, command(phy, register) | mdic::OP_READ);
    let value = finish(registers, clock, phy, register)?;
    Ok((value & mdic::DATA_MASK) as u16)
}

pub fn write(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    phy: u8,
    register: u8,
    data: u16,
) -> Result<(), Problem> {
    registers.write(
        regs::MDIC,
        command(phy, register) | mdic::OP_WRITE | u32::from(data),
    );
    finish(registers, clock, phy, register).map(|_| ())
}

fn finish(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    phy: u8,
    register: u8,
) -> Result<u32, Problem> {
    let value = poll(
        registers,
        clock,
        regs::MDIC,
        mdic::READY,
        mdic::READY,
        WITHIN_US,
        "an MDIO access",
    )
    .map_err(Problem::Timeout)?;
    if value & mdic::ERROR != 0 {
        return Err(Problem::NoAnswer { phy, register });
    }
    Ok(value)
}

/// The PHY's identifier, registers 2 and 3 as one word.
pub fn phy_id(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    phy: u8,
) -> Result<u32, Problem> {
    let high = read(registers, clock, phy, PHYID1)?;
    let low = read(registers, clock, phy, PHYID2)?;
    Ok((u32::from(high) << 16) | u32::from(low))
}
