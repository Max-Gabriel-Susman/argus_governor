//! The NVM, one 16-bit word at a time through EERD, and what's in its first
//! 64 words: the MAC address in words 0 to 2, and a checksum word that makes
//! words 0 to 0x3F add up to 0xBABA (both datasheets, and QEMU's model).
//!
//! The I210's firmware shares the NVM, so its reads are bracketed by the
//! software-firmware semaphore: take SWSM's SMBI bit (reading it sets it),
//! then SWESMBI, then software's NVM bit in SW_FW_SYNC while firmware's is
//! clear, and give them back the other way round.

use crate::regs::{self, eerd, sw_fw_sync, swsm};
use crate::steps::{Clock, Registers, Timeout, poll};
use core::fmt;

/// The words the checksum covers, and what they add up to.
pub const CHECKSUM_WORDS: u16 = 0x40;
pub const CHECKSUM_SUM: u16 = 0xBABA;

/// How long one word's read may take.
pub const READ_WITHIN_US: u64 = 10_000;
/// How long the semaphore may take.
pub const SEMAPHORE_WITHIN_US: u64 = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// A read or the semaphore never finished.
    Timeout(Timeout),
    /// Firmware held the NVM for longer than the semaphore's deadline.
    FirmwareHolds,
    /// Words 0 to 0x3F added up to this, not 0xBABA.
    Checksum(u16),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Timeout(t) => write!(f, "the NVM: {t}"),
            Problem::FirmwareHolds => write!(f, "the NVM: its firmware never let it go"),
            Problem::Checksum(sum) => write!(
                f,
                "the NVM's first 64 words add up to {sum:#06x}, not {CHECKSUM_SUM:#06x}"
            ),
        }
    }
}

impl From<Timeout> for Problem {
    fn from(t: Timeout) -> Self {
        Problem::Timeout(t)
    }
}

/// Reads one word.
pub fn read_word(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    address: u16,
) -> Result<u16, Problem> {
    registers.write(
        regs::EERD,
        (u32::from(address) << eerd::ADDR_SHIFT) | eerd::START,
    );
    let value = poll(
        registers,
        clock,
        regs::EERD,
        eerd::DONE,
        eerd::DONE,
        READ_WITHIN_US,
        "an NVM word's read",
    )?;
    Ok((value >> eerd::DATA_SHIFT) as u16)
}

/// What the driver takes from the NVM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contents {
    pub mac: [u8; 6],
}

/// Reads and checks the first 64 words, with the semaphore when `semaphore`.
pub fn read(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    semaphore: bool,
) -> Result<Contents, Problem> {
    if semaphore {
        acquire(registers, clock)?;
    }
    let result = read_unlocked(registers, clock);
    if semaphore {
        release(registers);
    }
    result
}

fn read_unlocked(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
) -> Result<Contents, Problem> {
    let mut sum = 0u16;
    let mut mac = [0u8; 6];
    for address in 0..CHECKSUM_WORDS {
        let word = read_word(registers, clock, address)?;
        sum = sum.wrapping_add(word);
        if address < 3 {
            // Little-endian: the first byte in the low half.
            let [low, high] = word.to_le_bytes();
            mac[2 * address as usize] = low;
            mac[2 * address as usize + 1] = high;
        }
    }
    if sum != CHECKSUM_SUM {
        return Err(Problem::Checksum(sum));
    }
    Ok(Contents { mac })
}

/// Takes the NVM from the part's firmware.
pub fn acquire(registers: &mut impl Registers, clock: &mut impl Clock) -> Result<(), Problem> {
    // SMBI: reading it sets it; it reads 0 to whoever got it.
    poll(
        registers,
        clock,
        regs::SWSM,
        swsm::SMBI,
        0,
        SEMAPHORE_WITHIN_US,
        "the NVM semaphore's first bit (SWSM.SMBI)",
    )?;
    let start = clock.now_us();
    loop {
        registers.set(regs::SWSM, swsm::SWESMBI);
        if registers.read(regs::SWSM) & swsm::SWESMBI != 0 {
            break;
        }
        if clock.now_us().saturating_sub(start) >= SEMAPHORE_WITHIN_US {
            registers.clear(regs::SWSM, swsm::SMBI);
            return Err(Problem::Timeout(Timeout {
                what: "the NVM semaphore's second bit (SWSM.SWESMBI)",
                offset: regs::SWSM,
                last: registers.read(regs::SWSM),
            }));
        }
        clock.pause_us(50);
    }
    let start = clock.now_us();
    loop {
        let sync = registers.read(regs::SW_FW_SYNC);
        if sync & (sw_fw_sync::SW_EEP | sw_fw_sync::FW_EEP) == 0 {
            registers.write(regs::SW_FW_SYNC, sync | sw_fw_sync::SW_EEP);
            registers.clear(regs::SWSM, swsm::SMBI | swsm::SWESMBI);
            return Ok(());
        }
        if clock.now_us().saturating_sub(start) >= SEMAPHORE_WITHIN_US {
            registers.clear(regs::SWSM, swsm::SMBI | swsm::SWESMBI);
            return Err(Problem::FirmwareHolds);
        }
        // Let firmware finish with the semaphore down, then take it again.
        registers.clear(regs::SWSM, swsm::SMBI | swsm::SWESMBI);
        clock.pause_us(5_000);
        poll(
            registers,
            clock,
            regs::SWSM,
            swsm::SMBI,
            0,
            SEMAPHORE_WITHIN_US,
            "the NVM semaphore's first bit (SWSM.SMBI)",
        )?;
        registers.set(regs::SWSM, swsm::SWESMBI);
    }
}

/// Gives the NVM back.
pub fn release(registers: &mut impl Registers) {
    // The semaphore guards SW_FW_SYNC itself; a short spin is enough here,
    // as the bit was ours a moment ago.
    for _ in 0..1000 {
        if registers.read(regs::SWSM) & swsm::SMBI == 0 {
            break;
        }
    }
    registers.set(regs::SWSM, swsm::SWESMBI);
    registers.clear(regs::SW_FW_SYNC, sw_fw_sync::SW_EEP);
    registers.clear(regs::SWSM, swsm::SMBI | swsm::SWESMBI);
}

/// The checksum word that makes `words` (all but the last of 0 to 0x3F)
/// add up to 0xBABA: for building an NVM image in a test.
pub fn checksum_for(words: &[u16]) -> u16 {
    let sum = words.iter().fold(0u16, |s, w| s.wrapping_add(*w));
    CHECKSUM_SUM.wrapping_sub(sum)
}
