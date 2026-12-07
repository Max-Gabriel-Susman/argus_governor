//! The firmware's watchdog, as its Watchdog Action Table (WDAT) describes it.
//!
//! The WDAT is an ACPI table that says how to drive a watchdog without
//! knowing which chip it is: a list of instructions, each a read or a write
//! of one register, grouped by the action they make up (reset the count,
//! set the countdown, start, stop, read and clear the status). The node
//! runs them as written. From Microsoft's Watchdog Action Table
//! specification, with the field layout and the action and instruction
//! numbers as ACPICA's `actbl3.h` gives them:
//!
//! - after the 36-byte header: the watchdog header's length (u32), the PCI
//!   segment, bus, device and function of the watchdog (u16, u8, u8, u8; not
//!   used here), 3 reserved bytes, the period of one count in milliseconds,
//!   the largest and smallest counts (u32 each), the flags (u8; bit 0, the
//!   watchdog is enabled; bit 7, it stops in sleep states), 3 reserved bytes
//!   and the number of instruction entries (u32), so the entries start at
//!   byte 68;
//! - each entry is 24 bytes: the action (u8), the instruction (u8: 0 read a
//!   value, 1 read the countdown, 2 write a value, 3 write the countdown,
//!   with 0x80 to keep the register's other bits), 2 reserved bytes, the
//!   register as a Generic Address Structure (12 bytes: the address space, 0
//!   memory or 1 I/O; the bit width; the bit offset; the access size, 1 to 3
//!   for 8, 16 or 32 bits; and the 64-bit address), the value (u32) and the
//!   mask (u32).
//!
//! An instruction reads the register, shifts it right by the bit offset and
//! masks it: a read of a value gives 1 if that equals the entry's value and
//! 0 if not, a read of the countdown gives the field itself. A write shifts
//! the value (or the countdown) masked left by the bit offset, and with 0x80
//! first reads the register and keeps every bit outside the field. An action
//! runs its entries in the table's order, as Linux's `wdat_wdt` does.
//!
//! The parsing and the instructions are plain code over [`Registers`], so
//! the host's tests run them against a model of the device a table drives.

use core::fmt;
use core::time::Duration;

use crate::acpi::{self, Bytes};

/// The actions, as ACPICA numbers them.
pub mod action {
    pub const RESET: u8 = 1;
    pub const GET_CURRENT_COUNTDOWN: u8 = 4;
    pub const GET_COUNTDOWN: u8 = 5;
    pub const SET_COUNTDOWN: u8 = 6;
    pub const GET_RUNNING_STATE: u8 = 8;
    pub const SET_RUNNING_STATE: u8 = 9;
    pub const GET_STOPPED_STATE: u8 = 10;
    pub const SET_STOPPED_STATE: u8 = 11;
    pub const GET_REBOOT: u8 = 16;
    pub const SET_REBOOT: u8 = 17;
    pub const GET_SHUTDOWN: u8 = 18;
    pub const SET_SHUTDOWN: u8 = 19;
    pub const GET_STATUS: u8 = 32;
    pub const SET_STATUS: u8 = 33;
}

/// The instruction byte's flag that keeps the register's other bits.
const PRESERVE_REGISTER: u8 = 0x80;
/// Bit 0 of the flags: the firmware says the watchdog may be used.
const ENABLED: u8 = 1;

/// Where the entries start, and each one's length.
const ENTRIES_AT: usize = 68;
const ENTRY_LEN: usize = 24;

/// How many entries are kept. A table drives one device with a handful of
/// actions, each a few instructions; a longer one is refused rather than cut.
pub const MAX_ENTRIES: usize = 32;

/// Which address space a register is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    Memory,
    Io,
}

/// How wide each access to a register is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    Byte,
    Word,
    Dword,
}

impl Width {
    pub fn bits(self) -> u32 {
        match self {
            Self::Byte => 8,
            Self::Word => 16,
            Self::Dword => 32,
        }
    }

    fn ones(self) -> u64 {
        (1u64 << self.bits()) - 1
    }
}

/// One register an instruction reads or writes, with the bit its field
/// starts at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Register {
    pub space: Space,
    pub address: u64,
    pub width: Width,
    pub bit_offset: u8,
}

impl fmt::Display for Register {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let space = match self.space {
            Space::Memory => "memory",
            Space::Io => "I/O",
        };
        write!(
            f,
            "{space} {:#x} ({} bits)",
            self.address,
            self.width.bits()
        )
    }
}

/// What an entry does to its register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instruction {
    ReadValue,
    ReadCountdown,
    WriteValue,
    WriteCountdown,
}

/// One instruction of an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub action: u8,
    pub instruction: Instruction,
    pub preserve: bool,
    pub register: Register,
    pub value: u32,
    pub mask: u32,
}

/// Why a table can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Shorter than its header, or than its entries say.
    Short,
    BadChecksum,
    /// More entries than [`MAX_ENTRIES`].
    TooMany(u32),
    /// A period of 0 ms, or counts that can't be: none, or the smallest
    /// above the largest.
    Counts,
    /// The firmware says not to use it (flag bit 0 clear).
    Disabled,
    /// An entry's instruction isn't one of the four.
    Instruction(u8),
    /// An entry's register is in an address space the node doesn't reach.
    Space(u8),
    /// An access size other than 8, 16 or 32 bits.
    AccessSize(u8),
    /// An I/O register past 0xFFFF.
    IoAddress(u64),
    /// A memory register not aligned to its access width.
    Unaligned(u64),
    /// An entry's field doesn't fit its register: the mask shifted by the
    /// bit offset goes past the access width.
    Field {
        action: u8,
    },
    /// An action the node needs isn't in the table.
    Missing(u8),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short => f.write_str("the table is too short"),
            Self::BadChecksum => f.write_str("the table's checksum is wrong"),
            Self::TooMany(n) => write!(f, "{n} entries, more than {MAX_ENTRIES}"),
            Self::Counts => f.write_str("its period or counts can't be"),
            Self::Disabled => f.write_str("the firmware marks it disabled"),
            Self::Instruction(i) => write!(f, "an entry has instruction {i:#x}"),
            Self::Space(s) => write!(f, "an entry is in address space {s}"),
            Self::AccessSize(a) => write!(f, "an entry has access size {a}"),
            Self::IoAddress(a) => write!(f, "an entry has I/O address {a:#x}"),
            Self::Unaligned(a) => write!(f, "an entry's memory address {a:#x} isn't aligned"),
            Self::Field { action } => {
                write!(f, "an entry of action {action} doesn't fit its register")
            }
            Self::Missing(a) => write!(f, "it has no action {a}"),
        }
    }
}

/// A WDAT, read and checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wdat {
    /// One count, in milliseconds.
    pub period_ms: u32,
    pub min_count: u32,
    pub max_count: u32,
    entries: [Option<Entry>; MAX_ENTRIES],
    len: usize,
}

fn read<const N: usize>(bytes: &(impl Bytes + ?Sized), at: usize) -> Result<[u8; N], Problem> {
    let mut out = [0; N];
    if bytes.get(at, &mut out) {
        Ok(out)
    } else {
        Err(Problem::Short)
    }
}

fn u32_at(bytes: &(impl Bytes + ?Sized), at: usize) -> Result<u32, Problem> {
    read(bytes, at).map(u32::from_le_bytes)
}

impl Wdat {
    /// Reads `table`, which must be a WDAT: its header, every entry, and
    /// the actions the node needs, RESET and SET_COUNTDOWN.
    pub fn parse(table: &(impl Bytes + ?Sized)) -> Result<Self, Problem> {
        let len = acpi::length(table).ok_or(Problem::Short)?;
        if len < ENTRIES_AT || len > table.len() {
            return Err(Problem::Short);
        }
        if acpi::checksum_ok(table, len) != Some(true) {
            return Err(Problem::BadChecksum);
        }
        let period_ms = u32_at(table, 48)?;
        let max_count = u32_at(table, 52)?;
        let min_count = u32_at(table, 56)?;
        let [flags] = read::<1>(table, 60)?;
        let count = u32_at(table, 64)?;
        if count as usize > MAX_ENTRIES {
            return Err(Problem::TooMany(count));
        }
        let count = count as usize;
        if ENTRIES_AT + count * ENTRY_LEN > len {
            return Err(Problem::Short);
        }
        if period_ms == 0 || max_count == 0 || min_count > max_count {
            return Err(Problem::Counts);
        }
        if flags & ENABLED == 0 {
            return Err(Problem::Disabled);
        }
        let mut wdat = Self {
            period_ms,
            min_count,
            max_count,
            entries: [None; MAX_ENTRIES],
            len: count,
        };
        for (i, slot) in wdat.entries.iter_mut().take(count).enumerate() {
            let raw: [u8; ENTRY_LEN] = read(table, ENTRIES_AT + i * ENTRY_LEN)?;
            *slot = Some(decode_entry(&raw)?);
        }
        for needed in [action::RESET, action::SET_COUNTDOWN] {
            if !wdat.has(needed) {
                return Err(Problem::Missing(needed));
            }
        }
        Ok(wdat)
    }

    /// The entries, in the table's order.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries[..self.len].iter().flatten()
    }

    /// Whether the table has `action`.
    pub fn has(&self, action: u8) -> bool {
        self.entries().any(|e| e.action == action)
    }

    /// The registers' address spaces: whether any is in memory, which the
    /// page tables have to map, and the memory registers themselves.
    pub fn memory_registers(&self) -> impl Iterator<Item = &Register> {
        self.entries()
            .map(|e| &e.register)
            .filter(|r| r.space == Space::Memory)
    }

    /// The count for a countdown of `timeout`: whole periods, rounded down,
    /// as Linux's driver does. None outside the table's range.
    pub fn counts_for(&self, timeout: Duration) -> Option<u32> {
        let periods = timeout.as_millis() / u128::from(self.period_ms);
        let periods = u32::try_from(periods).ok()?;
        (self.min_count..=self.max_count)
            .contains(&periods)
            .then_some(periods)
    }

    /// The shortest and longest countdowns the table allows.
    pub fn range(&self) -> (Duration, Duration) {
        let ms = |count: u32| Duration::from_millis(u64::from(count) * u64::from(self.period_ms));
        (ms(self.min_count), ms(self.max_count))
    }

    /// Runs every entry of `action` in order, with `countdown` for the
    /// countdown instructions. Gives the last read's result, or 0 if the
    /// action reads nothing.
    pub fn run(
        &self,
        action: u8,
        countdown: u32,
        registers: &mut impl Registers,
    ) -> Result<u32, Fault> {
        if !self.has(action) {
            return Err(Fault::Missing(action));
        }
        let mut result = 0;
        for entry in self.entries().filter(|e| e.action == action) {
            let reg = entry.register;
            let field = u64::from(entry.mask) << reg.bit_offset;
            match entry.instruction {
                Instruction::ReadValue | Instruction::ReadCountdown => {
                    let raw = registers.read(&reg).ok_or(Fault::Read(reg))?;
                    let x = (raw >> reg.bit_offset) & entry.mask;
                    result = match entry.instruction {
                        Instruction::ReadValue => u32::from(x == entry.value),
                        _ => x,
                    };
                }
                Instruction::WriteValue | Instruction::WriteCountdown => {
                    let source = match entry.instruction {
                        Instruction::WriteValue => entry.value,
                        _ => countdown,
                    };
                    let mut x = (u64::from(source & entry.mask)) << reg.bit_offset;
                    if entry.preserve {
                        let kept = registers.read(&reg).ok_or(Fault::Read(reg))?;
                        x |= u64::from(kept) & !field;
                    }
                    // parse() checked that the field fits the access width,
                    // which is at most 32 bits.
                    let x = (x & reg.width.ones()) as u32;
                    if !registers.write(&reg, x) {
                        return Err(Fault::Write(reg));
                    }
                }
            }
        }
        Ok(result)
    }

    /// Arms the watchdog for `counts`: told to reset the machine when it
    /// fires (where the table makes that a setting, as Linux's wdat_wdt also
    /// does), the countdown set, a status left by an earlier firing cleared
    /// (where the table can), the watchdog started (where the table has a
    /// start) and its count reset.
    pub fn arm(&self, counts: u32, registers: &mut impl Registers) -> Result<(), Fault> {
        if self.has(action::SET_REBOOT) {
            self.run(action::SET_REBOOT, counts, registers)?;
        }
        self.run(action::SET_COUNTDOWN, counts, registers)?;
        if self.has(action::SET_STATUS) {
            self.run(action::SET_STATUS, counts, registers)?;
        }
        if self.has(action::SET_RUNNING_STATE) {
            self.run(action::SET_RUNNING_STATE, counts, registers)?;
        }
        self.feed(counts, registers)
    }

    /// Resets the count: the watchdog starts its countdown again.
    pub fn feed(&self, counts: u32, registers: &mut impl Registers) -> Result<(), Fault> {
        self.run(action::RESET, counts, registers).map(|_| ())
    }

    /// Stops the watchdog, where the table can.
    pub fn stop(&self, registers: &mut impl Registers) -> Result<(), Fault> {
        self.run(action::SET_STOPPED_STATE, 0, registers)
            .map(|_| ())
    }

    /// Whether the watchdog's status says it fired before this boot; None
    /// where the table can't say.
    pub fn fired(&self, registers: &mut impl Registers) -> Option<Result<bool, Fault>> {
        self.has(action::GET_STATUS)
            .then(|| self.run(action::GET_STATUS, 0, registers).map(|x| x != 0))
    }
}

fn decode_entry(raw: &[u8; ENTRY_LEN]) -> Result<Entry, Problem> {
    let action = raw[0];
    let preserve = raw[1] & PRESERVE_REGISTER != 0;
    let instruction = match raw[1] & !PRESERVE_REGISTER {
        0 => Instruction::ReadValue,
        1 => Instruction::ReadCountdown,
        2 => Instruction::WriteValue,
        3 => Instruction::WriteCountdown,
        other => return Err(Problem::Instruction(other)),
    };
    // The Generic Address Structure, from byte 4.
    let space = match raw[4] {
        0 => Space::Memory,
        1 => Space::Io,
        other => return Err(Problem::Space(other)),
    };
    let bit_offset = raw[6];
    let width = match raw[7] {
        1 => Width::Byte,
        2 => Width::Word,
        3 => Width::Dword,
        other => return Err(Problem::AccessSize(other)),
    };
    let mut address = [0; 8];
    address.copy_from_slice(&raw[8..16]);
    let address = u64::from_le_bytes(address);
    if space == Space::Io && address > 0xFFFF {
        return Err(Problem::IoAddress(address));
    }
    if space == Space::Memory && address % u64::from(width.bits() / 8) != 0 {
        return Err(Problem::Unaligned(address));
    }
    let mut value = [0; 4];
    value.copy_from_slice(&raw[16..20]);
    let mut mask = [0; 4];
    mask.copy_from_slice(&raw[20..24]);
    let mask = u32::from_le_bytes(mask);
    let field = u64::from(mask)
        .checked_shl(u32::from(bit_offset))
        .unwrap_or(u64::MAX);
    if u32::from(bit_offset) >= width.bits() || field & !width.ones() != 0 {
        return Err(Problem::Field { action });
    }
    Ok(Entry {
        action,
        instruction,
        preserve,
        register: Register {
            space,
            address,
            width,
            bit_offset,
        },
        value: u32::from_le_bytes(value),
        mask,
    })
}

/// How the instructions reach the registers.
pub trait Registers {
    /// The register's whole value, at its access width; None if it can't be
    /// read.
    fn read(&mut self, register: &Register) -> Option<u32>;
    /// Writes the register's whole value; false if it can't be written.
    fn write(&mut self, register: &Register, value: u32) -> bool;
}

/// The registers themselves: I/O ports, and memory read and written where
/// the address points, which the page tables must map one to one and
/// uncached ([`crate::devices::Devices::ranges`] lists them).
pub struct Direct(());

impl Direct {
    /// # Safety
    ///
    /// The registers are the firmware's watchdog's, as its WDAT gives them:
    /// nothing else may drive them, and its memory registers must be mapped
    /// one to one.
    pub const unsafe fn new() -> Self {
        Self(())
    }
}

impl Registers for Direct {
    fn read(&mut self, register: &Register) -> Option<u32> {
        // SAFETY: the registers are the watchdog's, which `new`'s caller
        // gave us to drive, mapped as it promised.
        unsafe {
            match register.space {
                Space::Io => {
                    let at = u16::try_from(register.address).ok()?;
                    Some(match register.width {
                        Width::Byte => u32::from(crate::port::inb(at)),
                        Width::Word => u32::from(crate::port::inw(at)),
                        Width::Dword => crate::port::inl(at),
                    })
                }
                Space::Memory => {
                    let at = register.address as usize;
                    Some(match register.width {
                        Width::Byte => u32::from(core::ptr::read_volatile(at as *const u8)),
                        Width::Word => u32::from(core::ptr::read_volatile(at as *const u16)),
                        Width::Dword => core::ptr::read_volatile(at as *const u32),
                    })
                }
            }
        }
    }

    fn write(&mut self, register: &Register, value: u32) -> bool {
        // SAFETY: as for read.
        unsafe {
            match register.space {
                Space::Io => {
                    let Ok(at) = u16::try_from(register.address) else {
                        return false;
                    };
                    match register.width {
                        Width::Byte => crate::port::outb(at, value as u8),
                        Width::Word => crate::port::outw(at, value as u16),
                        Width::Dword => crate::port::outl(at, value),
                    }
                }
                Space::Memory => {
                    let at = register.address as usize;
                    match register.width {
                        Width::Byte => core::ptr::write_volatile(at as *mut u8, value as u8),
                        Width::Word => core::ptr::write_volatile(at as *mut u16, value as u16),
                        Width::Dword => core::ptr::write_volatile(at as *mut u32, value),
                    }
                }
            }
        }
        true
    }
}

/// Why an action couldn't run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Missing(u8),
    Read(Register),
    Write(Register),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(a) => write!(f, "the table has no action {a}"),
            Self::Read(r) => write!(f, "couldn't read {r}"),
            Self::Write(r) => write!(f, "couldn't write {r}"),
        }
    }
}

/// The table's one-line summary, for the inventory and the boot log:
/// `600 ms a count, 2 to 1023 counts (1.2 s to 613.8 s), 9 instructions in I/O space`.
pub struct Summary<'a>(pub &'a Wdat);

impl fmt::Display for Summary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let w = self.0;
        let (shortest, longest) = w.range();
        let memory = w.memory_registers().count();
        let spaces = match (memory, w.len - memory) {
            (0, _) => "I/O space",
            (_, 0) => "memory",
            _ => "memory and I/O space",
        };
        write!(
            f,
            "{} ms a count, {} to {} counts ({:.1} s to {:.1} s), {} instructions in {spaces}",
            w.period_ms,
            w.min_count,
            w.max_count,
            shortest.as_secs_f64(),
            longest.as_secs_f64(),
            w.len,
        )
    }
}

#[cfg(test)]
pub mod build {
    //! WDATs built in memory, for the tests here and the inventory's.

    use super::*;

    /// One entry's 24 bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn entry(
        action: u8,
        instruction: u8,
        space: u8,
        width: u8,
        address: u64,
        bit_offset: u8,
        value: u32,
        mask: u32,
    ) -> [u8; ENTRY_LEN] {
        let mut e = [0u8; ENTRY_LEN];
        e[0] = action;
        e[1] = instruction;
        e[4] = space;
        e[5] = 8 << (width - 1);
        e[6] = bit_offset;
        e[7] = width;
        e[8..16].copy_from_slice(&address.to_le_bytes());
        e[16..20].copy_from_slice(&value.to_le_bytes());
        e[20..24].copy_from_slice(&mask.to_le_bytes());
        e
    }

    /// A WDAT with the given counts, flags and entries.
    pub fn wdat(
        period_ms: u32,
        min: u32,
        max: u32,
        flags: u8,
        entries: &[[u8; ENTRY_LEN]],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&32u32.to_le_bytes());
        body.extend_from_slice(&[0; 2 + 1 + 1 + 1 + 3]);
        body.extend_from_slice(&period_ms.to_le_bytes());
        body.extend_from_slice(&max.to_le_bytes());
        body.extend_from_slice(&min.to_le_bytes());
        body.push(flags);
        body.extend_from_slice(&[0; 3]);
        body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for e in entries {
            body.extend_from_slice(e);
        }
        crate::acpi::build::table(b"WDAT", 1, &body)
    }

    /// The registers of QEMU's ICH9 TCO watchdog, at `base` (the PM block
    /// plus 0x60), as offsets from it.
    pub const TCO_RLD: u64 = 0x00;
    pub const TCO2_STS: u64 = 0x06;
    pub const TCO1_CNT: u64 = 0x08;
    pub const TCO_TMR: u64 = 0x12;

    /// ICH9's General Control and Status register, in the root complex
    /// block OVMF maps at 0xfed1c000, whose bit 5 (NO_REBOOT) keeps the
    /// TCO's second timeout from resetting the machine.
    pub const GCS: u64 = 0xfed1_c000 + 0x3410;

    /// A WDAT for QEMU's ICH9 TCO watchdog at `base`, as
    /// `scripts/watchdog-check.sh` hands QEMU: 600 ms a count, 2 to 1023
    /// counts; reset by writing the reload register; the countdown in
    /// TCO_TMR's 10 bits; started and stopped by TCO1_CNT's halt bit (11);
    /// the status in TCO2_STS's second-timeout bit (1); and reboots allowed
    /// by clearing GCS's NO_REBOOT bit.
    pub fn qemu_tco(base: u64) -> Vec<u8> {
        use super::action::*;
        const MEMORY: u8 = 0;
        const IO: u8 = 1;
        const WORD: u8 = 2;
        const DWORD: u8 = 3;
        const KEEP: u8 = PRESERVE_REGISTER;
        wdat(
            600,
            2,
            0x3ff,
            ENABLED,
            &[
                entry(RESET, 2, IO, WORD, base + TCO_RLD, 0, 1, 0x3ff),
                entry(
                    GET_CURRENT_COUNTDOWN,
                    1,
                    IO,
                    WORD,
                    base + TCO_RLD,
                    0,
                    0,
                    0x3ff,
                ),
                entry(GET_COUNTDOWN, 1, IO, WORD, base + TCO_TMR, 0, 0, 0x3ff),
                entry(
                    SET_COUNTDOWN,
                    3 | KEEP,
                    IO,
                    WORD,
                    base + TCO_TMR,
                    0,
                    0,
                    0x3ff,
                ),
                entry(GET_RUNNING_STATE, 0, IO, WORD, base + TCO1_CNT, 11, 0, 1),
                entry(
                    SET_RUNNING_STATE,
                    2 | KEEP,
                    IO,
                    WORD,
                    base + TCO1_CNT,
                    11,
                    0,
                    1,
                ),
                entry(
                    SET_STOPPED_STATE,
                    2 | KEEP,
                    IO,
                    WORD,
                    base + TCO1_CNT,
                    11,
                    1,
                    1,
                ),
                entry(GET_STATUS, 0, IO, WORD, base + TCO2_STS, 1, 1, 1),
                entry(SET_STATUS, 2 | KEEP, IO, WORD, base + TCO2_STS, 1, 0, 1),
                entry(SET_REBOOT, 2 | KEEP, MEMORY, DWORD, GCS, 5, 0, 1),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;
    use proptest::prelude::*;

    const BASE: u64 = 0x660;

    /// A model of QEMU's TCO watchdog's registers, as `hw/acpi/tco.c`
    /// behaves: a write to the reload register reloads the count from
    /// TCO_TMR while the halt bit is clear, TCO_TMR keeps 10 bits, and the
    /// status registers take what's written.
    #[derive(Default)]
    struct Tco {
        tmr: u16,
        cnt1: u16,
        sts2: u16,
        gcs: u32,
        count: u16,
        reloads: u32,
        writes: Vec<(u64, u32)>,
    }

    impl Tco {
        fn halted(&self) -> bool {
            self.cnt1 & (1 << 11) != 0
        }
    }

    impl Registers for Tco {
        fn read(&mut self, r: &Register) -> Option<u32> {
            if r.address == GCS {
                assert_eq!((r.space, r.width), (Space::Memory, Width::Dword));
                return Some(self.gcs);
            }
            assert_eq!((r.space, r.width), (Space::Io, Width::Word));
            Some(u32::from(match r.address - BASE {
                TCO_RLD => self.count,
                TCO2_STS => self.sts2,
                TCO1_CNT => self.cnt1,
                TCO_TMR => self.tmr,
                other => panic!("no register at offset {other:#x}"),
            }))
        }

        fn write(&mut self, r: &Register, value: u32) -> bool {
            self.writes.push((r.address, value));
            if r.address == GCS {
                self.gcs = value;
                return true;
            }
            let value = value as u16;
            match r.address - BASE {
                TCO_RLD => {
                    if !self.halted() {
                        self.count = self.tmr;
                        self.reloads += 1;
                    }
                }
                TCO2_STS => self.sts2 = value,
                TCO1_CNT => self.cnt1 = value,
                TCO_TMR => self.tmr = value & 0x3ff,
                other => panic!("no register at offset {other:#x}"),
            }
            true
        }
    }

    #[test]
    fn qemu_s_tco_table_reads_back() {
        let w = Wdat::parse(&qemu_tco(BASE)[..]).unwrap();
        assert_eq!((w.period_ms, w.min_count, w.max_count), (600, 2, 1023));
        assert_eq!(w.entries().count(), 10);
        assert!(w.has(action::RESET) && w.has(action::SET_COUNTDOWN));
        assert!(w.has(action::SET_REBOOT) && !w.has(action::GET_REBOOT));
        assert_eq!(
            w.memory_registers().map(|r| r.address).collect::<Vec<_>>(),
            vec![GCS]
        );
        assert_eq!(
            Summary(&w).to_string(),
            "600 ms a count, 2 to 1023 counts (1.2 s to 613.8 s), 10 instructions in memory and I/O space"
        );
    }

    #[test]
    fn arming_allows_reboots_sets_the_countdown_clears_the_status_starts_and_reloads() {
        let w = Wdat::parse(&qemu_tco(BASE)[..]).unwrap();
        let mut tco = Tco {
            cnt1: (1 << 11) | 0x0004, // halted, with another bit set
            sts2: 0b110,              // fired before, and the boot status
            gcs: 0x21,                // NO_REBOOT, as ICH9 resets, and another bit
            ..Tco::default()
        };
        assert_eq!(w.fired(&mut tco), Some(Ok(true)));
        let counts = w.counts_for(Duration::from_secs(8)).unwrap();
        assert_eq!(counts, 13);
        w.arm(counts, &mut tco).unwrap();
        assert_eq!(tco.tmr, 13);
        assert_eq!(tco.cnt1, 0x0004, "the halt bit cleared, the other kept");
        assert_eq!(
            tco.sts2, 0b100,
            "the second-timeout bit cleared, the other kept"
        );
        assert_eq!(tco.gcs, 0x01, "reboots allowed, the other bit kept");
        assert_eq!((tco.count, tco.reloads), (13, 1));
        assert_eq!(w.fired(&mut tco), Some(Ok(false)));
        assert_eq!(w.run(action::GET_RUNNING_STATE, 0, &mut tco), Ok(1));

        tco.count = 3;
        w.feed(counts, &mut tco).unwrap();
        assert_eq!((tco.count, tco.reloads), (13, 2));
        assert_eq!(w.run(action::GET_CURRENT_COUNTDOWN, 0, &mut tco), Ok(13));

        w.stop(&mut tco).unwrap();
        assert!(tco.halted());
        assert_eq!(w.run(action::GET_RUNNING_STATE, 0, &mut tco), Ok(0));
        w.feed(counts, &mut tco).unwrap();
        assert_eq!(tco.reloads, 2, "a halted TCO doesn't reload");
    }

    #[test]
    fn counts_round_down_and_stay_in_range() {
        let w = Wdat::parse(&qemu_tco(BASE)[..]).unwrap();
        assert_eq!(
            w.counts_for(Duration::from_millis(1199)),
            None,
            "1 count, below 2"
        );
        assert_eq!(w.counts_for(Duration::from_millis(1200)), Some(2));
        assert_eq!(w.counts_for(Duration::from_millis(1799)), Some(2));
        assert_eq!(w.counts_for(Duration::from_millis(613_800)), Some(1023));
        assert_eq!(w.counts_for(Duration::from_millis(614_400)), None);
        assert_eq!(w.counts_for(Duration::from_secs(u64::MAX)), None);
    }

    #[test]
    fn an_action_runs_every_entry_in_order_and_gives_the_last_read() {
        use action::*;
        let t = wdat(
            1000,
            1,
            255,
            1,
            &[
                entry(RESET, 2, 1, 2, BASE + TCO_TMR, 0, 7, 0x3ff),
                entry(SET_COUNTDOWN, 3, 1, 2, BASE + TCO_TMR, 0, 0, 0xff),
                entry(RESET, 2, 1, 2, BASE + TCO_RLD, 0, 1, 1),
                entry(GET_STATUS, 0, 1, 2, BASE + TCO2_STS, 0, 5, 0xf),
                entry(GET_STATUS, 0, 1, 2, BASE + TCO2_STS, 0, 6, 0xf),
            ],
        );
        let w = Wdat::parse(&t[..]).unwrap();
        let mut tco = Tco {
            sts2: 5,
            ..Tco::default()
        };
        w.feed(0, &mut tco).unwrap();
        assert_eq!(tco.writes, vec![(BASE + TCO_TMR, 7), (BASE + TCO_RLD, 1)]);
        assert_eq!(tco.count, 7);
        assert_eq!(
            w.run(GET_STATUS, 0, &mut tco),
            Ok(0),
            "the second read, not the first"
        );
        // A countdown wider than its mask is cut to the mask.
        w.run(SET_COUNTDOWN, 0x1234, &mut tco).unwrap();
        assert_eq!(tco.tmr, 0x34);
    }

    #[test]
    fn a_missing_action_or_a_failed_access_is_a_fault() {
        struct Dead;
        impl Registers for Dead {
            fn read(&mut self, _: &Register) -> Option<u32> {
                None
            }
            fn write(&mut self, _: &Register, _: u32) -> bool {
                false
            }
        }
        let w = Wdat::parse(&qemu_tco(BASE)[..]).unwrap();
        assert_eq!(
            w.run(action::GET_REBOOT, 0, &mut Tco::default()),
            Err(Fault::Missing(16))
        );
        assert!(matches!(w.feed(1, &mut Dead), Err(Fault::Write(_))));
        // Its countdown keeps TCO_TMR's other bits, so it reads first.
        assert!(matches!(w.arm(2, &mut Dead), Err(Fault::Read(_))));
        assert!(matches!(w.fired(&mut Dead), Some(Err(Fault::Read(_)))));
    }

    #[test]
    fn bad_tables_are_refused_with_their_reason() {
        use action::*;
        let good = [
            entry(RESET, 2, 1, 2, 0x660, 0, 1, 0x3ff),
            entry(SET_COUNTDOWN, 3, 1, 2, 0x672, 0, 0, 0x3ff),
        ];
        assert!(Wdat::parse(&wdat(600, 2, 1023, 1, &good)[..]).is_ok());
        let refused = |t: Vec<u8>| Wdat::parse(&t[..]).unwrap_err();
        assert_eq!(refused(wdat(600, 2, 1023, 0, &good)), Problem::Disabled);
        assert_eq!(refused(wdat(0, 2, 1023, 1, &good)), Problem::Counts);
        assert_eq!(refused(wdat(600, 9, 8, 1, &good)), Problem::Counts);
        assert_eq!(refused(wdat(600, 0, 0, 1, &good)), Problem::Counts);
        assert_eq!(
            refused(wdat(600, 2, 9, 1, &good[..1])),
            Problem::Missing(SET_COUNTDOWN)
        );
        assert_eq!(
            refused(wdat(600, 2, 9, 1, &good[1..])),
            Problem::Missing(RESET)
        );
        let one = |e| refused(wdat(600, 2, 9, 1, &[good[0], good[1], e]));
        assert_eq!(
            one(entry(RESET, 4, 1, 2, 0x660, 0, 1, 1)),
            Problem::Instruction(4)
        );
        assert_eq!(
            one(entry(RESET, 0x84, 1, 2, 0x660, 0, 1, 1)),
            Problem::Instruction(4)
        );
        assert_eq!(
            one(entry(RESET, 2, 2, 2, 0x660, 0, 1, 1)),
            Problem::Space(2)
        );
        let mut wide = entry(RESET, 2, 1, 2, 0x660, 0, 1, 1);
        wide[7] = 4;
        assert_eq!(one(wide), Problem::AccessSize(4));
        assert_eq!(
            one(entry(RESET, 2, 1, 2, 0x1_0000, 0, 1, 1)),
            Problem::IoAddress(0x1_0000)
        );
        assert_eq!(
            one(entry(RESET, 2, 0, 3, 0xfed0_0002, 0, 1, 1)),
            Problem::Unaligned(0xfed0_0002)
        );
        assert!(
            Wdat::parse(
                &wdat(
                    600,
                    2,
                    9,
                    1,
                    &[
                        good[0],
                        good[1],
                        entry(RESET, 2, 0, 2, 0x1_0000_0002, 0, 1, 1)
                    ]
                )[..]
            )
            .is_ok()
        );
        assert_eq!(
            one(entry(RESET, 2, 1, 1, 0x660, 4, 1, 0x1f)),
            Problem::Field { action: RESET }
        );
        assert_eq!(
            one(entry(RESET, 2, 1, 1, 0x660, 8, 1, 1)),
            Problem::Field { action: RESET }
        );
        assert_eq!(
            one(entry(RESET, 2, 1, 3, 0x660, 1, 1, u32::MAX)),
            Problem::Field { action: RESET }
        );

        let mut t = wdat(600, 2, 1023, 1, &good);
        t[20] ^= 1;
        assert_eq!(refused(t), Problem::BadChecksum);
        let mut t = wdat(600, 2, 1023, 1, &good);
        t[64] = 3; // three entries, two there
        crate::acpi::build::fix_checksum(&mut t, 9);
        assert_eq!(refused(t), Problem::Short);
        let many = vec![good[0]; MAX_ENTRIES + 1];
        assert_eq!(refused(wdat(600, 2, 9, 1, &many)), Problem::TooMany(33));
        assert_eq!(refused(qemu_tco(BASE)[..60].to_vec()), Problem::Short);
    }

    proptest! {
        /// Whatever the bytes, parsing gives a table or a reason, and a
        /// table it gives has every field it promises.
        #[test]
        fn parsing_never_panics(mut bytes in proptest::collection::vec(any::<u8>(), 0..400), fix in any::<bool>()) {
            if bytes.len() >= 36 && fix {
                let len = bytes.len() as u32;
                bytes[4..8].copy_from_slice(&len.to_le_bytes());
                crate::acpi::build::fix_checksum(&mut bytes, 9);
            }
            if let Ok(w) = Wdat::parse(&bytes[..]) {
                prop_assert!(w.has(action::RESET) && w.has(action::SET_COUNTDOWN));
                prop_assert!(w.period_ms > 0 && w.min_count <= w.max_count);
                for e in w.entries() {
                    prop_assert!(u32::from(e.register.bit_offset) < e.register.width.bits());
                }
            }
        }

        /// A preserving write with any field either parses and changes no
        /// bit of the register outside its field, or is refused because the
        /// field doesn't fit the register.
        #[test]
        fn a_preserving_write_changes_only_its_field(offset in 0u8..16, mask in 1u32..=0xffff, value in any::<u32>(), before in any::<u16>()) {
            let t = wdat(600, 1, 9, 1, &[
                entry(action::RESET, 2 | 0x80, 1, 2, BASE + TCO1_CNT, offset, value, mask),
                entry(action::SET_COUNTDOWN, 3, 1, 2, BASE + TCO_TMR, 0, 0, 0x3ff),
            ]);
            match Wdat::parse(&t[..]) {
                Ok(w) => {
                    let mut tco = Tco { cnt1: before, ..Tco::default() };
                    w.feed(0, &mut tco).unwrap();
                    let field = (u64::from(mask) << offset) as u16;
                    prop_assert_eq!(tco.cnt1 & !field, before & !field);
                    prop_assert_eq!(u64::from(tco.cnt1 & field), (u64::from(value & mask) << offset) & 0xffff);
                }
                Err(e) => prop_assert_eq!(e, Problem::Field { action: action::RESET }),
            }
        }
    }
}
