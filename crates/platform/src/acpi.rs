//! The firmware's ACPI tables: the few facts the inventory and the time base
//! need from them.
//!
//! The firmware leaves the tables in memory and gives the loader the RSDP's
//! address (UEFI's configuration table). The RSDP points to the XSDT, a list
//! of the other tables' addresses. This module checks the RSDP's and every
//! table's checksum, then decodes:
//!
//! - MADT (signature `APIC`): the local APIC's address and the CPUs' APIC
//!   IDs, the IOAPICs, and the interrupt source overrides that say where the
//!   ISA IRQs land;
//! - HPET: the timer block's address;
//! - MCFG: where PCI configuration space is memory mapped (ECAM);
//! - FADT (signature `FACP`): the ACPI PM timer's port and width, and the
//!   reset register;
//! - TPM2: the TPM's start method, which says which interface it speaks;
//! - WDAT: only whether it is there.
//!
//! Layouts are from the ACPI specification 6.5 (RSDP, XSDT, FADT, MADT),
//! the PCI Firmware Specification 3.3 (MCFG), the IA-PC HPET Specification
//! 1.0a, the TCG ACPI Specification 1.3 (TPM2) and Microsoft's Watchdog
//! Action Table specification; see docs/references.md.
//!
//! The decoding works on [`Bytes`], so it runs the same on tables in physical
//! memory and on tables in a test, or on the copies Linux exposes in
//! /sys/firmware/acpi/tables, which is how the report from Linux is checked
//! against it. Nothing here trusts a length or an address from the firmware:
//! a read past a table's end is a decoding failure, not a fault.

use core::fmt::{self, Write};

use crate::phys::Physical;

/// The bytes of one table, wherever they are.
pub trait Bytes {
    fn len(&self) -> usize;

    /// Copies `out.len()` bytes from `offset` on; false past the end.
    fn get(&self, offset: usize, out: &mut [u8]) -> bool;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Bytes for [u8] {
    fn len(&self) -> usize {
        <[u8]>::len(self)
    }

    fn get(&self, offset: usize, out: &mut [u8]) -> bool {
        match offset
            .checked_add(out.len())
            .and_then(|end| self.get(offset..end))
        {
            Some(bytes) => {
                out.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

fn read<const N: usize>(bytes: &(impl Bytes + ?Sized), offset: usize) -> Option<[u8; N]> {
    let mut out = [0; N];
    bytes.get(offset, &mut out).then_some(out)
}

fn u8_at(bytes: &(impl Bytes + ?Sized), offset: usize) -> Option<u8> {
    read::<1>(bytes, offset).map(|[b]| b)
}

fn u16_at(bytes: &(impl Bytes + ?Sized), offset: usize) -> Option<u16> {
    read(bytes, offset).map(u16::from_le_bytes)
}

fn u32_at(bytes: &(impl Bytes + ?Sized), offset: usize) -> Option<u32> {
    read(bytes, offset).map(u32::from_le_bytes)
}

fn u64_at(bytes: &(impl Bytes + ?Sized), offset: usize) -> Option<u64> {
    read(bytes, offset).map(u64::from_le_bytes)
}

/// Whether the first `len` bytes sum to zero, modulo 256, as every ACPI
/// checksum is defined. None if they can't all be read.
pub fn checksum_ok(bytes: &(impl Bytes + ?Sized), len: usize) -> Option<bool> {
    let mut sum = 0u8;
    let mut chunk = [0; 64];
    let mut at = 0;
    while at < len {
        let n = chunk.len().min(len - at);
        if !bytes.get(at, &mut chunk[..n]) {
            return None;
        }
        sum = chunk[..n].iter().fold(sum, |s, &b| s.wrapping_add(b));
        at += n;
    }
    Some(sum == 0)
}

/// Every table starts with this 36-byte header.
pub const HEADER_LEN: usize = 36;

/// No table the inventory reads comes near this. A length field above it is
/// treated as corrupt rather than followed.
pub const MAX_TABLE_LEN: usize = 1 << 20;

/// A table's signature, from its header.
pub fn signature(bytes: &(impl Bytes + ?Sized)) -> Option<[u8; 4]> {
    read(bytes, 0)
}

/// A table's length, from its header.
pub fn length(bytes: &(impl Bytes + ?Sized)) -> Option<usize> {
    u32_at(bytes, 4).map(|len| len as usize)
}

/// Bytes of a table in physical memory, `len` long from `address`.
pub struct PhysTable<'a, P: Physical> {
    memory: &'a P,
    address: u64,
    len: usize,
}

impl<P: Physical> Bytes for PhysTable<'_, P> {
    fn len(&self) -> usize {
        self.len
    }

    fn get(&self, offset: usize, out: &mut [u8]) -> bool {
        offset
            .checked_add(out.len())
            .is_some_and(|end| end <= self.len)
            && self.memory.read(self.address + offset as u64, out)
    }
}

/// The RSDP, the firmware's pointer to the other tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rsdp {
    /// 0 for ACPI 1.0, which has only the RSDT; 2 for ACPI 2.0 and later.
    pub revision: u8,
    pub rsdt: u32,
    /// The XSDT's address, from revision 2 on.
    pub xsdt: Option<u64>,
    /// Whether the checksum, and from revision 2 on the extended checksum,
    /// came out right.
    pub checksum_ok: bool,
}

/// Why the tables couldn't be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The RSDP's address can't be read.
    RsdpUnreadable(u64),
    /// No `RSD PTR ` signature there.
    NotAnRsdp(u64),
    /// The root table (XSDT or RSDT) can't be read, or its length is wrong.
    RootUnreadable(&'static str, u64),
    /// The root table has the wrong signature.
    NotARoot(&'static str, u64),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Problem::RsdpUnreadable(at) => write!(f, "can't read the RSDP at {at:#x}"),
            Problem::NotAnRsdp(at) => write!(f, "no RSDP signature at {at:#x}"),
            Problem::RootUnreadable(name, at) => write!(f, "can't read the {name} at {at:#x}"),
            Problem::NotARoot(name, at) => write!(f, "no {name} signature at {at:#x}"),
        }
    }
}

/// Reads and checks the RSDP at `address`.
pub fn read_rsdp(memory: &impl Physical, address: u64) -> Result<Rsdp, Problem> {
    let mut first = [0; 20];
    if !memory.read(address, &mut first) {
        return Err(Problem::RsdpUnreadable(address));
    }
    if &first[..8] != b"RSD PTR " {
        return Err(Problem::NotAnRsdp(address));
    }
    let revision = first[15];
    let rsdt = u32::from_le_bytes(first[16..20].try_into().unwrap());
    let mut ok = checksum_ok(&first[..], 20) == Some(true);
    let mut xsdt = None;
    if revision >= 2 {
        // ACPI 2.0's RSDP is 36 bytes, with its own length and an extended
        // checksum over all of it.
        let mut rest = [0; 36];
        if !memory.read(address, &mut rest) {
            return Err(Problem::RsdpUnreadable(address));
        }
        let length = u32::from_le_bytes(rest[20..24].try_into().unwrap()) as usize;
        ok &= length == 36 && checksum_ok(&rest[..], 36) == Some(true);
        xsdt = Some(u64::from_le_bytes(rest[24..32].try_into().unwrap())).filter(|&a| a != 0);
    }
    Ok(Rsdp {
        revision,
        rsdt,
        xsdt,
        checksum_ok: ok,
    })
}

/// The root table: the XSDT, or for ACPI 1.0 the RSDT, which lists 32-bit
/// addresses instead of 64-bit ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Root {
    pub name: &'static str,
    pub address: u64,
    entry_size: usize,
    pub entries: usize,
    pub checksum_ok: bool,
}

/// Reads and checks the root table the RSDP names.
pub fn read_root(memory: &impl Physical, rsdp: &Rsdp) -> Result<Root, Problem> {
    let (name, address, entry_size) = match rsdp.xsdt {
        Some(address) => ("XSDT", address, 8),
        None => ("RSDT", u64::from(rsdp.rsdt), 4),
    };
    let mut header = [0; HEADER_LEN];
    if !memory.read(address, &mut header) {
        return Err(Problem::RootUnreadable(name, address));
    }
    if &header[..4] != name.as_bytes() {
        return Err(Problem::NotARoot(name, address));
    }
    let len = length(&header[..]).unwrap_or(0);
    if !(HEADER_LEN..=MAX_TABLE_LEN).contains(&len) {
        return Err(Problem::RootUnreadable(name, address));
    }
    let table = PhysTable {
        memory,
        address,
        len,
    };
    let Some(checksum_ok) = checksum_ok(&table, len) else {
        return Err(Problem::RootUnreadable(name, address));
    };
    Ok(Root {
        name,
        address,
        entry_size,
        entries: (len - HEADER_LEN) / entry_size,
        checksum_ok,
    })
}

/// A list of tables, reached however they are: through the XSDT in physical
/// memory, or as files.
pub trait Tables {
    fn count(&self) -> usize;

    /// Calls `f` with table `i`'s bytes, as long as its header says. False,
    /// without calling `f`, if the table can't be read.
    fn with(&self, i: usize, f: &mut dyn FnMut(&dyn Bytes)) -> bool;

    /// Calls `f` with the DSDT, which the FADT points to rather than the
    /// root table. False, without calling `f`, if there's none to read.
    fn dsdt(&self, f: &mut dyn FnMut(&dyn Bytes)) -> bool {
        let _ = f;
        false
    }
}

/// The DSDT's address from the FADT: X_DSDT (offset 140) where it's filled
/// in, otherwise the 32-bit DSDT field (offset 40).
pub fn fadt_dsdt(fadt: &(impl Bytes + ?Sized)) -> Option<u64> {
    if fadt.len() >= 148
        && let Some(address) = u64_at(fadt, 140).filter(|&a| a != 0)
    {
        return Some(address);
    }
    u32_at(fadt, 40).filter(|&a| a != 0).map(u64::from)
}

/// The tables a root table lists, in physical memory.
pub struct RootTables<'a, P: Physical> {
    memory: &'a P,
    root: Root,
}

impl<'a, P: Physical> RootTables<'a, P> {
    pub fn new(memory: &'a P, root: Root) -> Self {
        Self { memory, root }
    }

    fn entry(&self, i: usize) -> Option<u64> {
        let root = PhysTable {
            memory: self.memory,
            address: self.root.address,
            len: HEADER_LEN + self.root.entries * self.root.entry_size,
        };
        let at = HEADER_LEN + i * self.root.entry_size;
        match self.root.entry_size {
            8 => u64_at(&root, at),
            _ => u32_at(&root, at).map(u64::from),
        }
    }
}

impl<P: Physical> Tables for RootTables<'_, P> {
    fn count(&self) -> usize {
        self.root.entries
    }

    fn with(&self, i: usize, f: &mut dyn FnMut(&dyn Bytes)) -> bool {
        match self.entry(i).filter(|&a| a != 0) {
            Some(address) => self.at(address, f),
            None => false,
        }
    }

    fn dsdt(&self, f: &mut dyn FnMut(&dyn Bytes)) -> bool {
        match find(self, b"FACP", |fadt| fadt_dsdt(fadt)).flatten() {
            Some(address) => self.at(address, f),
            None => false,
        }
    }
}

impl<P: Physical> RootTables<'_, P> {
    /// Calls `f` with the table at `address`, as long as its header says.
    fn at(&self, address: u64, f: &mut dyn FnMut(&dyn Bytes)) -> bool {
        let mut header = [0; HEADER_LEN];
        if !self.memory.read(address, &mut header) {
            return false;
        }
        let len = length(&header[..]).unwrap_or(0);
        if !(HEADER_LEN..=MAX_TABLE_LEN).contains(&len) {
            return false;
        }
        f(&PhysTable {
            memory: self.memory,
            address,
            len,
        });
        true
    }
}

/// No tables at all, for when the root table couldn't be read.
pub struct NoTables;

impl Tables for NoTables {
    fn count(&self) -> usize {
        0
    }

    fn with(&self, _: usize, _: &mut dyn FnMut(&dyn Bytes)) -> bool {
        false
    }
}

/// Calls `f` with the first table whose signature is `wanted`, and returns
/// what it returned.
pub fn find<T>(
    tables: &impl Tables,
    wanted: &[u8; 4],
    mut f: impl FnMut(&dyn Bytes) -> T,
) -> Option<T> {
    for i in 0..tables.count() {
        let mut result = None;
        tables.with(i, &mut |bytes| {
            if signature(bytes).as_ref() == Some(wanted) {
                result = Some(f(bytes));
            }
        });
        if result.is_some() {
            return result;
        }
    }
    None
}

/// One entry of the MADT, of the kinds the inventory reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MadtEntry {
    /// A CPU's local APIC (type 0) or local x2APIC (type 9).
    LocalApic { apic_id: u32, enabled: bool },
    /// An IOAPIC (type 1): its ID, registers and first GSI.
    IoApic { id: u8, address: u32, gsi_base: u32 },
    /// An interrupt source override (type 2): ISA IRQ `source` arrives at
    /// `gsi`, with polarity and trigger mode in `flags`.
    Override { source: u8, gsi: u32, flags: u16 },
    /// A 64-bit local APIC address (type 5), which replaces the header's.
    LocalApicAddress(u64),
    /// Any other type.
    Other(u8),
}

/// The local APIC's address from the MADT's header.
pub fn madt_local_apic(madt: &(impl Bytes + ?Sized)) -> Option<u32> {
    u32_at(madt, HEADER_LEN)
}

/// Calls `f` with each MADT entry, in order. Returns false if the entries
/// stopped at one that runs past the table or has a length under 2.
pub fn madt_entries(madt: &(impl Bytes + ?Sized), mut f: impl FnMut(MadtEntry)) -> bool {
    // The header, then the local APIC address and the flags.
    let mut at = HEADER_LEN + 8;
    let end = madt.len();
    while at < end {
        let (Some(kind), Some(len)) = (u8_at(madt, at), u8_at(madt, at + 1)) else {
            return false;
        };
        let len = usize::from(len);
        if len < 2 || at + len > end {
            return false;
        }
        let entry = match (kind, len) {
            (0, 8..) => u32_at(madt, at + 4)
                .zip(u8_at(madt, at + 3))
                .map(|(flags, id)| MadtEntry::LocalApic {
                    apic_id: id.into(),
                    enabled: flags & 1 != 0,
                }),
            (1, 12..) => u8_at(madt, at + 2)
                .zip(u32_at(madt, at + 4))
                .zip(u32_at(madt, at + 8))
                .map(|((id, address), gsi_base)| MadtEntry::IoApic {
                    id,
                    address,
                    gsi_base,
                }),
            (2, 10..) => u8_at(madt, at + 3)
                .zip(u32_at(madt, at + 4))
                .zip(u16_at(madt, at + 8))
                .map(|((source, gsi), flags)| MadtEntry::Override { source, gsi, flags }),
            (5, 12..) => u64_at(madt, at + 4).map(MadtEntry::LocalApicAddress),
            (9, 16..) => u32_at(madt, at + 4)
                .zip(u32_at(madt, at + 8))
                .map(|(id, flags)| MadtEntry::LocalApic {
                    apic_id: id,
                    enabled: flags & 1 != 0,
                }),
            _ => Some(MadtEntry::Other(kind)),
        };
        f(entry.unwrap_or(MadtEntry::Other(kind)));
        at += len;
    }
    true
}

/// The HPET's register block: its address, when it is in memory, as the
/// specification requires.
pub fn hpet_base(hpet: &(impl Bytes + ?Sized)) -> Option<u64> {
    // The base address is a Generic Address Structure at offset 40: the
    // address space (0 for memory) first, the 64-bit address at offset 44.
    (u8_at(hpet, 40)? == 0).then(|| u64_at(hpet, 44))?
}

/// One ECAM region from the MCFG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ecam {
    pub base: u64,
    pub segment: u16,
    pub start_bus: u8,
    pub end_bus: u8,
}

impl Ecam {
    /// The address of a function's configuration space.
    pub fn address(&self, bus: u8, device: u8, function: u8) -> Option<u64> {
        if bus < self.start_bus || bus > self.end_bus || device > 31 || function > 7 {
            return None;
        }
        let offset = (u64::from(bus - self.start_bus) << 20)
            | (u64::from(device) << 15)
            | (u64::from(function) << 12);
        self.base.checked_add(offset)
    }
}

/// Calls `f` with each of the MCFG's regions.
pub fn mcfg_regions(mcfg: &(impl Bytes + ?Sized), mut f: impl FnMut(Ecam)) {
    // The header, 8 reserved bytes, then 16 bytes per region.
    let mut at = HEADER_LEN + 8;
    while at + 16 <= mcfg.len() {
        if let (Some(base), Some(segment), Some(start_bus), Some(end_bus)) = (
            u64_at(mcfg, at),
            u16_at(mcfg, at + 8),
            u8_at(mcfg, at + 10),
            u8_at(mcfg, at + 11),
        ) {
            f(Ecam {
                base,
                segment,
                start_bus,
                end_bus,
            });
        }
        at += 16;
    }
}

/// The first ECAM region for segment 0, the one PCs have.
pub fn ecam(tables: &impl Tables) -> Option<Ecam> {
    find(tables, b"MCFG", |mcfg| {
        let mut first = None;
        mcfg_regions(mcfg, |region| {
            if region.segment == 0 && region.end_bus >= region.start_bus {
                first = first.or(Some(region));
            }
        });
        first
    })
    .flatten()
}

/// Where the ACPI PM timer is, from the FADT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmTimer {
    Port {
        port: u64,
        bits: u8,
    },
    Memory {
        address: u64,
        bits: u8,
    },
    /// The FADT says there isn't one, as on hardware-reduced ACPI.
    None,
}

/// The FADT's reset register: writing `value` to it resets the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetRegister {
    pub port: u16,
    pub value: u8,
}

/// The reset register from the FADT (ACPI 6.5, section 4.8.4.6): RESET_REG,
/// a Generic Address Structure at 116, and RESET_VALUE at 128, used only
/// when the flags at 112 have RESET_REG_SUP (bit 10). Only a register in I/O
/// space is taken, as on PCs (QEMU's q35 and most firmware give port 0xCF9);
/// one in memory or PCI configuration space is None, and the caller falls
/// back to the legacy ways.
pub fn fadt_reset(fadt: &(impl Bytes + ?Sized)) -> Option<ResetRegister> {
    let flags = u32_at(fadt, 112)?;
    if flags & (1 << 10) == 0 {
        return None;
    }
    let (space, address, value) = (u8_at(fadt, 116)?, u64_at(fadt, 120)?, u8_at(fadt, 128)?);
    if space != 1 || address == 0 {
        return None;
    }
    Some(ResetRegister {
        port: u16::try_from(address).ok()?,
        value,
    })
}

/// The PM timer from the FADT.
pub fn fadt_pm_timer(fadt: &(impl Bytes + ?Sized)) -> Option<PmTimer> {
    let flags = u32_at(fadt, 112)?;
    // TMR_VAL_EXT: the counter is 32 bits wide instead of 24.
    let bits = if flags & (1 << 8) != 0 { 32 } else { 24 };
    // X_PM_TMR_BLK, from ACPI 2.0 on, is a Generic Address Structure at 208
    // that wins over the 32-bit PM_TMR_BLK at 76 when it is filled in.
    if fadt.len() >= 220
        && let (Some(space), Some(address)) = (u8_at(fadt, 208), u64_at(fadt, 212))
        && address != 0
    {
        return match space {
            1 => Some(PmTimer::Port {
                port: address,
                bits,
            }),
            0 => Some(PmTimer::Memory { address, bits }),
            _ => None,
        };
    }
    let port = u32_at(fadt, 76)?;
    let len = u8_at(fadt, 91)?;
    if port == 0 || len != 4 {
        return Some(PmTimer::None);
    }
    Some(PmTimer::Port {
        port: port.into(),
        bits,
    })
}

/// The TPM2 table's start method.
pub fn tpm2_start_method(tpm2: &(impl Bytes + ?Sized)) -> Option<u32> {
    u32_at(tpm2, 48)
}

/// What a start method means, in the TCG ACPI specification's terms.
pub fn start_method_name(method: u32) -> Option<&'static str> {
    Some(match method {
        2 => "an ACPI start method",
        6 => "the FIFO (TIS) interface",
        7 => "the CRB interface",
        8 => "the CRB interface with an ACPI start method",
        11 => "the CRB interface with an Arm SMC start method",
        _ => return None,
    })
}

/// What the root checks found, for the tables line.
#[derive(Clone, Copy, Debug)]
pub struct RootChecks {
    pub rsdp_ok: bool,
    pub root_name: &'static str,
    pub root_ok: bool,
}

impl RootChecks {
    /// For tables read as files, with no RSDP or root table to check.
    pub const NONE: RootChecks = RootChecks {
        rsdp_ok: true,
        root_name: "",
        root_ok: true,
    };
}

/// The most tables the tables line sorts. A PC has a few dozen at most.
const MAX_LISTED: usize = 64;

/// Writes the `acpi tables` line: the root table's signatures, sorted, each
/// with a count when it appears more than once, then whether every checksum
/// came out right.
pub fn tables_line(out: &mut impl Write, tables: &impl Tables, root: &RootChecks) -> fmt::Result {
    let mut listed = [[0u8; 4]; MAX_LISTED];
    let mut n = 0;
    let mut bad = [[0u8; 4]; MAX_LISTED];
    let mut n_bad = 0;
    let mut unreadable = 0;
    for i in 0..tables.count() {
        let mut seen = None;
        let read = tables.with(i, &mut |bytes| {
            let sig = signature(bytes).unwrap_or(*b"????");
            let ok = checksum_ok(bytes, bytes.len()) == Some(true);
            seen = Some((sig, ok));
        });
        match seen {
            Some((sig, ok)) if read => {
                if n < MAX_LISTED {
                    listed[n] = sig;
                    n += 1;
                }
                if !ok && n_bad < MAX_LISTED {
                    bad[n_bad] = sig;
                    n_bad += 1;
                }
            }
            _ => unreadable += 1,
        }
    }
    let listed = &mut listed[..n];
    listed.sort_unstable();
    // Sorted too, so the line doesn't depend on the root table's order,
    // which Linux's copies of the tables don't keep.
    let bad = &mut bad[..n_bad];
    bad.sort_unstable();

    write!(out, "  acpi tables:")?;
    let mut i = 0;
    while i < listed.len() {
        let same = listed[i..].iter().take_while(|s| **s == listed[i]).count();
        write!(out, " {}", text(&listed[i]))?;
        if same > 1 {
            write!(out, " x{same}")?;
        }
        i += same;
    }
    if listed.is_empty() {
        write!(out, " none")?;
    }
    if unreadable > 0 {
        write!(out, ", {unreadable} unreadable")?;
    }
    if root.rsdp_ok && root.root_ok && n_bad == 0 {
        return writeln!(out, ", checksums good");
    }
    write!(out, ", bad checksums:")?;
    if !root.rsdp_ok {
        write!(out, " RSDP")?;
    }
    if !root.root_ok {
        write!(out, " {}", root.root_name)?;
    }
    for sig in bad.iter() {
        write!(out, " {}", text(sig))?;
    }
    writeln!(out)
}

/// A signature as text; anything not printable becomes `?`.
fn text(signature: &[u8; 4]) -> &str {
    if signature.iter().all(|b| b.is_ascii_graphic()) {
        core::str::from_utf8(signature).unwrap_or("????")
    } else {
        "????"
    }
}

/// Writes the lines decoded from the tables: the local APIC and the CPUs,
/// the IOAPICs, the IRQ overrides, the HPET, ECAM, the PM timer, the TPM2's
/// start method and whether there is a WDAT.
pub fn detail_lines(out: &mut impl Write, tables: &impl Tables) -> fmt::Result {
    madt_lines(out, tables)?;

    match find(tables, b"HPET", |t| hpet_base(t)) {
        Some(Some(base)) => writeln!(out, "  hpet: at {base:#x}")?,
        Some(None) => writeln!(out, "  hpet: the table gives no memory address")?,
        None => writeln!(out, "  hpet: no table")?,
    }

    match find(tables, b"MCFG", |mcfg| {
        let mut regions = 0;
        mcfg_regions(mcfg, |_| regions += 1);
        regions
    }) {
        None => writeln!(out, "  ecam: no MCFG table")?,
        Some(0) => writeln!(out, "  ecam: the MCFG lists no regions")?,
        Some(_) => {
            write!(out, "  ecam:")?;
            let mut first = true;
            find(tables, b"MCFG", |mcfg| {
                mcfg_regions(mcfg, |r| {
                    let separator = if first { " " } else { "; " };
                    first = false;
                    let _ = write!(
                        out,
                        "{separator}at {:#x}, segment {}, buses {} to {}",
                        r.base, r.segment, r.start_bus, r.end_bus
                    );
                });
            });
            writeln!(out)?;
        }
    }

    match find(tables, b"FACP", |t| fadt_pm_timer(t)) {
        Some(Some(PmTimer::Port { port, bits })) => {
            writeln!(out, "  pm timer: port {port:#x}, {bits} bits")?
        }
        Some(Some(PmTimer::Memory { address, bits })) => {
            writeln!(out, "  pm timer: memory at {address:#x}, {bits} bits")?
        }
        Some(Some(PmTimer::None)) => writeln!(out, "  pm timer: none")?,
        Some(None) => writeln!(out, "  pm timer: the FADT is too short")?,
        None => writeln!(out, "  pm timer: no FADT")?,
    }

    match find(tables, b"TPM2", |t| tpm2_start_method(t)) {
        Some(Some(method)) => match start_method_name(method) {
            Some(name) => writeln!(out, "  tpm2: start method {method}, {name}")?,
            None => writeln!(out, "  tpm2: start method {method}")?,
        },
        Some(None) => writeln!(out, "  tpm2: the table is too short")?,
        None => writeln!(out, "  tpm2: no table")?,
    }

    if find(tables, b"WDAT", |_| ()).is_some() {
        writeln!(out, "  wdat: present")
    } else {
        writeln!(out, "  wdat: no table")
    }
}

fn madt_lines(out: &mut impl Write, tables: &impl Tables) -> fmt::Result {
    let found = find(tables, b"APIC", |madt| {
        let mut address = madt_local_apic(madt).map(u64::from);
        madt_entries(madt, |entry| {
            if let MadtEntry::LocalApicAddress(a) = entry {
                address = Some(a);
            }
        });
        (address, madt_entries(madt, |_| ()))
    });
    let Some((address, whole)) = found else {
        writeln!(out, "  local apic: no MADT")?;
        writeln!(out, "  ioapic: no MADT")?;
        return writeln!(out, "  irq overrides: no MADT");
    };

    match address {
        Some(a) => write!(out, "  local apic: at {a:#x}, APIC IDs")?,
        None => write!(out, "  local apic: the MADT is too short, APIC IDs")?,
    }
    let mut any = false;
    each_madt_entry(tables, |entry| {
        if let MadtEntry::LocalApic {
            apic_id,
            enabled: true,
        } = entry
        {
            any = true;
            write!(out, " {apic_id}")
        } else {
            Ok(())
        }
    })?;
    if !any {
        write!(out, " none")?;
    }
    if !whole {
        write!(out, ", and the entries run past the table")?;
    }
    writeln!(out)?;

    write!(out, "  ioapic:")?;
    let mut first = true;
    each_madt_entry(tables, |entry| {
        if let MadtEntry::IoApic {
            id,
            address,
            gsi_base,
        } = entry
        {
            let separator = if first { " " } else { ", " };
            first = false;
            write!(out, "{separator}{id} at {address:#x} from GSI {gsi_base}")
        } else {
            Ok(())
        }
    })?;
    if first {
        write!(out, " none")?;
    }
    writeln!(out)?;

    write!(out, "  irq overrides:")?;
    let mut first = true;
    each_madt_entry(tables, |entry| {
        if let MadtEntry::Override { source, gsi, flags } = entry {
            let separator = if first { " " } else { ", " };
            first = false;
            write!(out, "{separator}{source} to GSI {gsi}")?;
            // Bits 2 and 3 are the trigger mode, bits 0 and 1 the polarity;
            // 0 means the bus's own, which for ISA is edge and high.
            match (flags >> 2) & 3 {
                1 => write!(out, " edge")?,
                3 => write!(out, " level")?,
                _ => {}
            }
            match flags & 3 {
                1 => write!(out, " high")?,
                3 => write!(out, " low")?,
                _ => {}
            }
        }
        Ok(())
    })?;
    if first {
        write!(out, " none")?;
    }
    writeln!(out)
}

/// Calls `f` with each entry of the first MADT, stopping at its first error.
fn each_madt_entry(
    tables: &impl Tables,
    mut f: impl FnMut(MadtEntry) -> fmt::Result,
) -> fmt::Result {
    let mut result = Ok(());
    find(tables, b"APIC", |madt| {
        madt_entries(madt, |entry| {
            if result.is_ok() {
                result = f(entry);
            }
        });
    });
    result
}

#[cfg(test)]
pub mod build {
    //! Tables built in memory, for tests here and in the PCI scan's.

    /// A table with a header and `body`, its length and checksum filled in.
    pub fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(signature);
        t.extend_from_slice(&((36 + body.len()) as u32).to_le_bytes());
        t.push(revision);
        t.push(0);
        t.extend_from_slice(b"ARGUS ");
        t.extend_from_slice(b"GOVERNOR");
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(b"TEST");
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(body);
        fix_checksum(&mut t, 9);
        t
    }

    /// Sets the byte at `at` so the whole of `bytes` sums to zero.
    pub fn fix_checksum(bytes: &mut [u8], at: usize) {
        bytes[at] = 0;
        let sum = bytes.iter().fold(0u8, |s, &b| s.wrapping_add(b));
        bytes[at] = sum.wrapping_neg();
    }

    /// An ACPI 2.0 RSDP pointing at `xsdt`.
    pub fn rsdp(xsdt: u64) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(b"RSD PTR ");
        r.push(0);
        r.extend_from_slice(b"ARGUS ");
        r.push(2);
        r.extend_from_slice(&0u32.to_le_bytes());
        r.extend_from_slice(&36u32.to_le_bytes());
        r.extend_from_slice(&xsdt.to_le_bytes());
        r.extend_from_slice(&[0; 4]);
        let mut first = r[..20].to_vec();
        fix_checksum(&mut first, 8);
        r[8] = first[8];
        fix_checksum(&mut r, 32);
        r
    }

    /// A MADT like QEMU's for four CPUs: APIC IDs 0 to 3, one IOAPIC, and
    /// QEMU's overrides for IRQ 0 and the PCI interrupts.
    pub fn qemu_madt() -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0xfee0_0000u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        for id in 0..4u8 {
            body.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
        }
        body.extend_from_slice(&[1, 12, 0, 0]);
        body.extend_from_slice(&0xfec0_0000u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        for (source, gsi, flags) in [
            (0u8, 2u32, 0u16),
            (5, 5, 0xd),
            (9, 9, 0xd),
            (10, 10, 0xd),
            (11, 11, 0xd),
        ] {
            body.extend_from_slice(&[2, 10, 0, source]);
            body.extend_from_slice(&gsi.to_le_bytes());
            body.extend_from_slice(&flags.to_le_bytes());
        }
        // A local APIC NMI entry, which the inventory skips.
        body.extend_from_slice(&[4, 6, 0xff, 0, 0, 1]);
        table(b"APIC", 3, &body)
    }

    pub fn hpet(base: u64) -> Vec<u8> {
        let mut body = vec![0; 20];
        body[0..4].copy_from_slice(&0x8086_a201u32.to_le_bytes());
        body[4] = 0;
        body[8..16].copy_from_slice(&base.to_le_bytes());
        table(b"HPET", 1, &body)
    }

    pub fn mcfg(regions: &[(u64, u16, u8, u8)]) -> Vec<u8> {
        let mut body = vec![0; 8];
        for &(base, segment, start, end) in regions {
            body.extend_from_slice(&base.to_le_bytes());
            body.extend_from_slice(&segment.to_le_bytes());
            body.extend_from_slice(&[start, end, 0, 0, 0, 0]);
        }
        table(b"MCFG", 1, &body)
    }

    /// A 276-byte FADT (ACPI 6) with the PM timer at `port`, 24 bits, given
    /// in both PM_TMR_BLK and X_PM_TMR_BLK.
    pub fn fadt(port: u32) -> Vec<u8> {
        let mut body = vec![0; 276 - 36];
        body[76 - 36..80 - 36].copy_from_slice(&port.to_le_bytes());
        body[91 - 36] = 4;
        body[208 - 36] = 1;
        body[209 - 36] = 32;
        body[212 - 36..220 - 36].copy_from_slice(&u64::from(port).to_le_bytes());
        table(b"FACP", 6, &body)
    }

    /// The FADT [`fadt`] builds, with RESET_REG_SUP and a reset register
    /// in `space` at `address`, written with `value`.
    pub fn fadt_with_reset(port: u32, space: u8, address: u64, value: u8) -> Vec<u8> {
        let mut body = vec![0; 276 - 36];
        body[76 - 36..80 - 36].copy_from_slice(&port.to_le_bytes());
        body[91 - 36] = 4;
        body[112 - 36..116 - 36].copy_from_slice(&(1_u32 << 10).to_le_bytes());
        body[116 - 36] = space;
        body[117 - 36] = 8;
        body[120 - 36..128 - 36].copy_from_slice(&address.to_le_bytes());
        body[128 - 36] = value;
        table(b"FACP", 6, &body)
    }

    pub fn tpm2(start_method: u32) -> Vec<u8> {
        let mut body = vec![0; 16];
        body[12..16].copy_from_slice(&start_method.to_le_bytes());
        table(b"TPM2", 4, &body)
    }

    /// A directory of its own under the system's temporary directory, gone
    /// when dropped.
    pub struct Scratch(pub std::path::PathBuf);

    impl Scratch {
        pub fn new(what: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("governor-{what}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// What scripts/linux-report.sh prints with `flag` and `dir`, indented as
    /// in the inventory.
    pub fn linux_report(flag: &str, dir: &std::path::Path) -> String {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/linux-report.sh");
        let output = std::process::Command::new("bash")
            .arg(script)
            .arg(flag)
            .arg(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| format!("  {line}\n"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;
    use crate::phys::fake::Memory;
    use proptest::prelude::*;

    #[test]
    fn the_fadt_gives_its_reset_register() {
        let fadt = build::fadt_with_reset(0x608, 1, 0xCF9, 0x0F);
        assert_eq!(
            fadt_reset(&fadt[..]),
            Some(ResetRegister {
                port: 0xCF9,
                value: 0x0F
            })
        );
        // No RESET_REG_SUP, as build::fadt has it.
        assert_eq!(fadt_reset(&build::fadt(0x608)[..]), None);
        // In memory, or past the I/O space's 64 KiB: the legacy ways.
        assert_eq!(
            fadt_reset(&build::fadt_with_reset(0x608, 0, 0xFED0_0000, 1)[..]),
            None
        );
        assert_eq!(
            fadt_reset(&build::fadt_with_reset(0x608, 1, 0x1_0000, 1)[..]),
            None
        );
        assert_eq!(
            fadt_reset(&build::fadt_with_reset(0x608, 1, 0, 1)[..]),
            None
        );
        // An ACPI 1.0 FADT, too short for the register.
        assert_eq!(fadt_reset(&fadt[..116]), None);
    }

    /// Tables as a list of byte vectors, as the files under
    /// /sys/firmware/acpi/tables are.
    struct Files(Vec<Vec<u8>>);

    impl Bytes for Vec<u8> {
        fn len(&self) -> usize {
            Vec::len(self)
        }

        fn get(&self, offset: usize, out: &mut [u8]) -> bool {
            Bytes::get(&self[..], offset, out)
        }
    }

    impl Tables for Files {
        fn count(&self) -> usize {
            self.0.len()
        }

        fn with(&self, i: usize, f: &mut dyn FnMut(&dyn Bytes)) -> bool {
            match self.0.get(i) {
                Some(t) => {
                    f(t);
                    true
                }
                None => false,
            }
        }
    }

    fn lines(tables: &impl Tables, root: &RootChecks) -> String {
        let mut out = String::new();
        tables_line(&mut out, tables, root).unwrap();
        detail_lines(&mut out, tables).unwrap();
        out
    }

    fn qemu_like() -> Vec<Vec<u8>> {
        vec![
            fadt(0x608),
            qemu_madt(),
            hpet(0xfed0_0000),
            mcfg(&[(0xb000_0000, 0, 0, 255)]),
            table(b"WAET", 1, &[0; 4]),
        ]
    }

    #[test]
    fn qemu_like_tables() {
        assert_eq!(
            lines(&Files(qemu_like()), &RootChecks::NONE),
            "  acpi tables: APIC FACP HPET MCFG WAET, checksums good\n\
             \x20 local apic: at 0xfee00000, APIC IDs 0 1 2 3\n\
             \x20 ioapic: 0 at 0xfec00000 from GSI 0\n\
             \x20 irq overrides: 0 to GSI 2, 5 to GSI 5 level high, 9 to GSI 9 level high, \
             10 to GSI 10 level high, 11 to GSI 11 level high\n\
             \x20 hpet: at 0xfed00000\n\
             \x20 ecam: at 0xb0000000, segment 0, buses 0 to 255\n\
             \x20 pm timer: port 0x608, 24 bits\n\
             \x20 tpm2: no table\n\
             \x20 wdat: no table\n"
        );
    }

    /// The tables placed in fake memory behind an RSDP and an XSDT, and the
    /// lines the loader would print from them.
    fn through_memory(tables: &[Vec<u8>], break_xsdt: bool) -> String {
        let memory = Memory::default();
        let mut addresses = Vec::new();
        for (i, t) in tables.iter().enumerate() {
            let at = 0x7f00_0000 + 0x1000 * i as u64;
            memory.place(at, t);
            addresses.extend_from_slice(&at.to_le_bytes());
        }
        let mut xsdt = table(b"XSDT", 1, &addresses);
        if break_xsdt {
            xsdt[20] ^= 1;
        }
        memory.place(0x7e00_0000, &xsdt);
        memory.place(0x7d00_0014, &rsdp(0x7e00_0000));
        let rsdp = read_rsdp(&memory, 0x7d00_0014).unwrap();
        let root = read_root(&memory, &rsdp).unwrap();
        let checks = RootChecks {
            rsdp_ok: rsdp.checksum_ok,
            root_name: root.name,
            root_ok: root.checksum_ok,
        };
        lines(&RootTables::new(&memory, root), &checks)
    }

    #[test]
    fn through_the_xsdt_the_lines_are_the_same_as_from_files() {
        let tables = qemu_like();
        assert_eq!(
            through_memory(&tables, false),
            lines(&Files(tables), &RootChecks::NONE)
        );
    }

    #[test]
    fn a_bad_xsdt_checksum_is_reported() {
        let out = through_memory(&qemu_like(), true);
        assert!(
            out.starts_with("  acpi tables: APIC FACP HPET MCFG WAET, bad checksums: XSDT\n"),
            "{out}"
        );
    }

    #[test]
    fn rsdp_checks() {
        let memory = Memory::default();
        let mut r = rsdp(0x7e00_0000);
        memory.place(0x1000, &r);
        let found = read_rsdp(&memory, 0x1000).unwrap();
        assert_eq!(found.xsdt, Some(0x7e00_0000));
        assert!(found.checksum_ok);

        // A bad extended checksum, with the first 20 bytes still right.
        r[33] ^= 0x40;
        memory.place(0x2000, &r);
        assert!(!read_rsdp(&memory, 0x2000).unwrap().checksum_ok);

        // A bad first checksum, with the extended one put right again.
        let mut r = rsdp(0x7e00_0000);
        r[16] ^= 1;
        fix_checksum(&mut r, 32);
        memory.place(0x3000, &r);
        assert!(!read_rsdp(&memory, 0x3000).unwrap().checksum_ok);

        assert_eq!(
            read_rsdp(&memory, 0x9000),
            Err(Problem::RsdpUnreadable(0x9000))
        );
        memory.place(0x4000, &[0; 36]);
        assert_eq!(read_rsdp(&memory, 0x4000), Err(Problem::NotAnRsdp(0x4000)));
    }

    #[test]
    fn acpi_1_uses_the_rsdt() {
        let memory = Memory::default();
        let madt = qemu_madt();
        memory.place(0x5000, &madt);
        memory.place(0x6000, &table(b"RSDT", 1, &0x5000u32.to_le_bytes()));
        let mut r = b"RSD PTR \0ARGUS \0".to_vec();
        r.extend_from_slice(&0x6000u32.to_le_bytes());
        fix_checksum(&mut r, 8);
        memory.place(0x1000, &r);
        let rsdp = read_rsdp(&memory, 0x1000).unwrap();
        assert_eq!(
            (rsdp.revision, rsdp.xsdt, rsdp.checksum_ok),
            (0, None, true)
        );
        let root = read_root(&memory, &rsdp).unwrap();
        assert_eq!((root.name, root.entries), ("RSDT", 1));
        let tables = RootTables::new(&memory, root);
        assert_eq!(find(&tables, b"APIC", |t| t.len()), Some(madt.len()));
    }

    #[test]
    fn a_root_table_that_isnt_one_is_refused() {
        let memory = Memory::default();
        memory.place(0x7e00_0000, &table(b"FACP", 1, &[]));
        let rsdp = Rsdp {
            revision: 2,
            rsdt: 0,
            xsdt: Some(0x7e00_0000),
            checksum_ok: true,
        };
        assert_eq!(
            read_root(&memory, &rsdp),
            Err(Problem::NotARoot("XSDT", 0x7e00_0000))
        );
        let elsewhere = Rsdp {
            xsdt: Some(0x10),
            ..rsdp
        };
        assert_eq!(
            read_root(&memory, &elsewhere),
            Err(Problem::RootUnreadable("XSDT", 0x10))
        );
    }

    #[test]
    fn duplicates_unreadable_entries_and_bad_tables() {
        let mut ssdt_bad = table(b"SSDT", 2, &[1, 2, 3]);
        ssdt_bad[38] ^= 0xff;
        let tables = [
            table(b"SSDT", 2, &[1]),
            table(b"SSDT", 2, &[2]),
            ssdt_bad,
            tpm2(6),
            table(b"WDAT", 1, &[0; 32]),
        ];
        let memory = Memory::default();
        let mut addresses = Vec::new();
        for (i, t) in tables.iter().enumerate() {
            let at = 0x1000 * (i as u64 + 1);
            memory.place(at, t);
            addresses.extend_from_slice(&at.to_le_bytes());
        }
        // One more entry, to an address with nothing behind it.
        addresses.extend_from_slice(&0xdead_0000u64.to_le_bytes());
        memory.place(0x10_0000, &table(b"XSDT", 1, &addresses));
        let root = read_root(
            &memory,
            &Rsdp {
                revision: 2,
                rsdt: 0,
                xsdt: Some(0x10_0000),
                checksum_ok: true,
            },
        )
        .unwrap();
        let checks = RootChecks {
            rsdp_ok: false,
            root_name: root.name,
            root_ok: root.checksum_ok,
        };
        let out = lines(&RootTables::new(&memory, root), &checks);
        let mut out = out.lines();
        assert_eq!(
            out.next(),
            Some("  acpi tables: SSDT x3 TPM2 WDAT, 1 unreadable, bad checksums: RSDP SSDT")
        );
        let rest: Vec<_> = out.collect();
        assert_eq!(
            rest,
            [
                "  local apic: no MADT",
                "  ioapic: no MADT",
                "  irq overrides: no MADT",
                "  hpet: no table",
                "  ecam: no MCFG table",
                "  pm timer: no FADT",
                "  tpm2: start method 6, the FIFO (TIS) interface",
                "  wdat: present",
            ]
        );
    }

    #[test]
    fn madt_entry_kinds() {
        let mut body = Vec::new();
        body.extend_from_slice(&0xfee0_0000u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        // An enabled CPU, a disabled one, an x2APIC one, then the 64-bit
        // address override.
        body.extend_from_slice(&[0, 8, 0, 4, 1, 0, 0, 0]);
        body.extend_from_slice(&[0, 8, 1, 6, 0, 0, 0, 0]);
        body.extend_from_slice(&[9, 16, 0, 0]);
        body.extend_from_slice(&300u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&[5, 12, 0, 0]);
        body.extend_from_slice(&0x1_fee0_0000u64.to_le_bytes());
        // An active-low, level override, like an SCI's on many boards.
        body.extend_from_slice(&[2, 10, 0, 9]);
        body.extend_from_slice(&9u32.to_le_bytes());
        body.extend_from_slice(&0xfu16.to_le_bytes());
        let tables = Files(vec![table(b"APIC", 5, &body)]);
        let out = lines(&tables, &RootChecks::NONE);
        assert!(
            out.contains("  local apic: at 0x1fee00000, APIC IDs 4 300\n"),
            "{out}"
        );
        assert!(out.contains("  ioapic: none\n"), "{out}");
        assert!(
            out.contains("  irq overrides: 9 to GSI 9 level low\n"),
            "{out}"
        );
    }

    #[test]
    fn a_madt_entry_running_past_the_end_stops_the_list() {
        let mut body = Vec::new();
        body.extend_from_slice(&0xfee0_0000u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&[0, 8, 0, 0, 1, 0, 0, 0]);
        body.extend_from_slice(&[0, 40, 1, 1, 1, 0, 0, 0]);
        let out = lines(&Files(vec![table(b"APIC", 5, &body)]), &RootChecks::NONE);
        assert!(
            out.contains("APIC IDs 0, and the entries run past the table\n"),
            "{out}"
        );
        // A zero length would loop forever if followed.
        let mut body = body[..16].to_vec();
        body.extend_from_slice(&[0, 0]);
        let mut entries = 0;
        assert!(!madt_entries(&table(b"APIC", 5, &body)[..], |_| entries += 1));
        assert_eq!(entries, 1);
    }

    #[test]
    fn pm_timer_forms() {
        assert_eq!(
            fadt_pm_timer(&fadt(0x408)[..]),
            Some(PmTimer::Port {
                port: 0x408,
                bits: 24
            })
        );
        // 32 bits wide, from TMR_VAL_EXT.
        let mut f = fadt(0x408);
        f[113] |= 1;
        assert_eq!(
            fadt_pm_timer(&f[..]),
            Some(PmTimer::Port {
                port: 0x408,
                bits: 32
            })
        );
        // An ACPI 1.0 FADT, 116 bytes, has only PM_TMR_BLK.
        let short = fadt(0x1008)[36..116].to_vec();
        let short = table(b"FACP", 1, &short);
        assert_eq!(
            fadt_pm_timer(&short[..]),
            Some(PmTimer::Port {
                port: 0x1008,
                bits: 24
            })
        );
        // X_PM_TMR_BLK wins, and can be in memory.
        let mut f = fadt(0x408);
        f[208] = 0;
        f[212..220].copy_from_slice(&0xfe00_0008u64.to_le_bytes());
        assert_eq!(
            fadt_pm_timer(&f[..]),
            Some(PmTimer::Memory {
                address: 0xfe00_0008,
                bits: 24
            })
        );
        // Hardware-reduced ACPI: no timer anywhere.
        assert_eq!(fadt_pm_timer(&fadt(0)[..]), Some(PmTimer::None));
        // Too short to have the flags.
        assert_eq!(fadt_pm_timer(&table(b"FACP", 1, &[0; 40])[..]), None);
    }

    #[test]
    fn hpet_and_mcfg() {
        assert_eq!(hpet_base(&hpet(0xfed0_0000)[..]), Some(0xfed0_0000));
        let mut io = hpet(0xfed0_0000);
        io[40] = 1;
        assert_eq!(hpet_base(&io[..]), None);
        let tables = Files(vec![mcfg(&[
            (0xc000_0000, 1, 0, 63),
            (0xe000_0000, 0, 0, 255),
        ])]);
        assert_eq!(
            ecam(&tables),
            Some(Ecam {
                base: 0xe000_0000,
                segment: 0,
                start_bus: 0,
                end_bus: 255
            })
        );
        let out = lines(&tables, &RootChecks::NONE);
        assert!(
            out.contains("  ecam: at 0xc0000000, segment 1, buses 0 to 63; at 0xe0000000, segment 0, buses 0 to 255\n"),
            "{out}"
        );
    }

    #[test]
    fn ecam_addresses() {
        let e = Ecam {
            base: 0xe000_0000,
            segment: 0,
            start_bus: 0,
            end_bus: 255,
        };
        assert_eq!(e.address(0, 0, 0), Some(0xe000_0000));
        assert_eq!(
            e.address(1, 2, 3),
            Some(0xe000_0000 + (1 << 20) + (2 << 15) + (3 << 12))
        );
        assert_eq!(e.address(0, 32, 0), None);
        assert_eq!(e.address(0, 0, 8), None);
        let narrow = Ecam {
            start_bus: 2,
            end_bus: 3,
            ..e
        };
        assert_eq!(narrow.address(1, 0, 0), None);
        assert_eq!(narrow.address(3, 0, 0), Some(0xe000_0000 + (1 << 20)));
        assert_eq!(narrow.address(4, 0, 0), None);
    }

    #[test]
    fn tpm2_start_methods() {
        let out = lines(&Files(vec![tpm2(7)]), &RootChecks::NONE);
        assert!(
            out.contains("  tpm2: start method 7, the CRB interface\n"),
            "{out}"
        );
        let out = lines(&Files(vec![tpm2(99)]), &RootChecks::NONE);
        assert!(out.contains("  tpm2: start method 99\n"), "{out}");
    }

    /// The tables written out as Linux names them in /sys/firmware/acpi/
    /// tables (a number after the signature when there are several), in the
    /// order of their names, and what the script makes of them.
    fn as_linux_sees_them(tables: &[Vec<u8>]) -> (Files, String) {
        let dir = Scratch::new("acpi");
        let mut named: Vec<(String, Vec<u8>)> = Vec::new();
        for t in tables {
            let sig = String::from_utf8_lossy(&t[..4]).into_owned();
            let same = tables.iter().filter(|o| o[..4] == t[..4]).count();
            let name = if same > 1 {
                let n = named.iter().filter(|(_, o)| o[..4] == t[..4]).count() + 1;
                format!("{sig}{n}")
            } else {
                sig
            };
            std::fs::write(dir.0.join(&name), t).unwrap();
            named.push((name, t.clone()));
        }
        // Linux's copies of the DSDT and the FACS, which the lines leave out,
        // and the directories beside the tables.
        std::fs::write(dir.0.join("DSDT"), table(b"DSDT", 2, &[0; 8])).unwrap();
        std::fs::write(dir.0.join("FACS"), b"FACS\x40\0\0\0").unwrap();
        std::fs::create_dir(dir.0.join("dynamic")).unwrap();
        named.sort_by(|a, b| a.0.cmp(&b.0));
        let files = Files(named.into_iter().map(|(_, t)| t).collect());
        (files, linux_report("--acpi-lines", &dir.0))
    }

    #[test]
    fn linux_report_reads_the_tables_as_the_loader_does() {
        let mut ssdt_bad = table(b"SSDT", 2, &[1, 2, 3]);
        ssdt_bad[38] ^= 0xff;
        let mut x2apic = qemu_madt();
        x2apic.truncate(36 + 8);
        x2apic.extend_from_slice(&[9, 16, 0, 0, 44, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        x2apic.extend_from_slice(&[5, 12, 0, 0, 0, 0, 0xe0, 0xfe, 1, 0, 0, 0]);
        x2apic.extend_from_slice(&[2, 10, 0, 9, 9, 0, 0, 0, 0xf, 0]);
        x2apic.extend_from_slice(&[0, 40]);
        x2apic[4] = x2apic.len() as u8;
        fix_checksum(&mut x2apic, 9);
        let mut fadt32 = fadt(0x1808);
        fadt32[113] |= 1;
        fadt32[208] = 0;
        let mut short_hpet = hpet(0xfed0_0000);
        short_hpet.truncate(50);
        let sets = [
            qemu_like(),
            vec![
                table(b"SSDT", 2, &[1]),
                ssdt_bad,
                tpm2(6),
                table(b"WDAT", 1, &[0; 32]),
                x2apic,
                fadt32,
                mcfg(&[]),
                short_hpet,
            ],
            vec![
                tpm2(99),
                fadt(0),
                mcfg(&[(0xe000_0000, 0, 0, 255), (0xd000_0000, 1, 0, 7)]),
            ],
            vec![],
        ];
        for set in sets {
            let (files, script) = as_linux_sees_them(&set);
            assert_eq!(script, lines(&files, &RootChecks::NONE));
        }
    }

    proptest! {
        /// Whatever the bytes, decoding returns, and never reads past the
        /// table.
        #[test]
        fn any_bytes_decode_without_panicking(
            tables in proptest::collection::vec(
                (prop::sample::select(vec![*b"APIC", *b"HPET", *b"MCFG", *b"FACP", *b"TPM2", *b"WDAT"]),
                 proptest::collection::vec(any::<u8>(), 0..300)),
                0..6,
            )
        ) {
            let files = Files(
                tables
                    .into_iter()
                    .map(|(sig, mut body)| {
                        let mut t = sig.to_vec();
                        t.append(&mut body);
                        t
                    })
                    .collect(),
            );
            let out = lines(&files, &RootChecks::NONE);
            prop_assert!(out.starts_with("  acpi tables:"));
            prop_assert_eq!(out.lines().count(), 9);
        }

        /// Every well-formed table's checksum comes out right, and changing
        /// any one byte makes it come out wrong.
        #[test]
        fn one_changed_byte_breaks_the_checksum(
            body in proptest::collection::vec(any::<u8>(), 0..200),
            at in any::<prop::sample::Index>(),
            flip in 1u8..,
        ) {
            let mut t = table(b"SSDT", 2, &body);
            prop_assert_eq!(checksum_ok(&t[..], t.len()), Some(true));
            let i = at.index(t.len());
            t[i] = t[i].wrapping_add(flip);
            prop_assert_eq!(checksum_ok(&t[..], t.len()), Some(false));
        }
    }

    proptest! {
        // Each case runs the script, so a few dozen are enough.
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// Tables of random contents, under the signatures the lines read,
        /// decode the same in the script as here, byte for byte.
        #[test]
        fn linux_report_and_loader_agree_on_any_bytes(
            tables in proptest::collection::vec(
                (prop::sample::select(vec![*b"APIC", *b"HPET", *b"MCFG", *b"FACP", *b"TPM2", *b"WDAT"]),
                 proptest::collection::vec(any::<u8>(), 0..260),
                 any::<bool>()),
                0..6,
            )
        ) {
            let tables: Vec<Vec<u8>> = tables
                .into_iter()
                .map(|(sig, body, well_formed)| {
                    if well_formed {
                        table(&sig, 1, &body)
                    } else {
                        let mut t = sig.to_vec();
                        t.extend_from_slice(&body);
                        t
                    }
                })
                .collect();
            let (files, script) = as_linux_sees_them(&tables);
            prop_assert_eq!(script, lines(&files, &RootChecks::NONE));
        }
    }
}
