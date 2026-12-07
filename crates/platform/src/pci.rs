//! The PCI scan: every function on segment 0, read through ECAM, the memory
//! mapped configuration space whose address the MCFG gives.
//!
//! For each function the inventory prints its bus, device and function, its
//! vendor and device IDs, its class, and its BARs: what each decodes (I/O or
//! memory, 32 or 64 bits, prefetchable or not), where the firmware put it,
//! and how big it is. On the box this should show the two Intel I210s.
//!
//! A BAR's size isn't stored anywhere: it is found by writing all ones to the
//! BAR and reading back which address bits stuck (PCI Local Bus
//! Specification 3.0, section 6.2.5.1). While a BAR holds all ones it could
//! decode an address that belongs to something else, so the function's
//! memory and I/O decoding is turned off around the sizing, and every
//! register is put back as it was. Host bridges are the exception, as in
//! Linux: turning their decoding off can cut the CPU off from memory, so
//! their BARs are sized with decoding left on.
//!
//! The scan goes through the [`Config`] trait, so the decoding and the sizing
//! are unit tested on the host against a model of a few devices.

use core::fmt::{self, Write};

use crate::acpi::Ecam;
use crate::phys::Physical;

/// Bus, device and function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bdf {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl fmt::Display for Bdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02x}:{:02x}.{:x}",
            self.bus, self.device, self.function
        )
    }
}

/// Configuration space: 32-bit reads and writes of one function's registers.
pub trait Config {
    /// The buses there are.
    fn buses(&self) -> (u8, u8);

    /// None for a function that isn't there, or a register that can't be
    /// reached.
    fn read(&self, at: Bdf, offset: u16) -> Option<u32>;

    fn write(&self, at: Bdf, offset: u16, value: u32) -> bool;
}

/// Configuration space through ECAM.
pub struct EcamConfig<'a, P: Physical> {
    memory: &'a P,
    ecam: Ecam,
}

impl<'a, P: Physical> EcamConfig<'a, P> {
    pub fn new(memory: &'a P, ecam: Ecam) -> Self {
        Self { memory, ecam }
    }

    fn address(&self, at: Bdf, offset: u16) -> Option<u64> {
        if offset >= 4096 || !offset.is_multiple_of(4) {
            return None;
        }
        let function = self.ecam.address(at.bus, at.device, at.function)?;
        Some(function + u64::from(offset))
    }
}

impl<P: Physical> Config for EcamConfig<'_, P> {
    fn buses(&self) -> (u8, u8) {
        (self.ecam.start_bus, self.ecam.end_bus)
    }

    fn read(&self, at: Bdf, offset: u16) -> Option<u32> {
        self.memory.read_u32(self.address(at, offset)?)
    }

    fn write(&self, at: Bdf, offset: u16, value: u32) -> bool {
        self.address(at, offset)
            .is_some_and(|address| self.memory.write_u32(address, value))
    }
}

/// One function's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    pub at: Bdf,
    pub vendor: u16,
    pub device: u16,
    /// Base class, subclass and programming interface.
    pub class: [u8; 3],
    /// The header type, without the multi-function bit: 0 for a device, 1
    /// for a PCI-to-PCI bridge, 2 for a CardBus bridge.
    pub header: u8,
}

impl Function {
    fn is_host_bridge(&self) -> bool {
        self.class[0] == 0x06 && self.class[1] == 0x00
    }

    /// How many BARs the header has.
    fn bar_count(&self) -> usize {
        match self.header {
            0 => 6,
            1 => 2,
            _ => 0,
        }
    }

    /// Whether this is an Intel I210 Ethernet controller, in any of its
    /// variants (copper, fiber, SGMII, SerDes, with or without flash).
    pub fn is_i210(&self) -> bool {
        self.vendor == 0x8086
            && matches!(
                self.device,
                0x1533 | 0x1536 | 0x1537 | 0x1538 | 0x157b | 0x157c | 0x15f6
            )
    }
}

const ABSENT: u16 = 0xffff;

/// Reads a function's identity, or None if nothing answers there.
pub fn identify(config: &impl Config, at: Bdf) -> Option<Function> {
    let ids = config.read(at, 0x00)?;
    let vendor = ids as u16;
    if vendor == ABSENT {
        return None;
    }
    let class = config.read(at, 0x08)?;
    let header = config.read(at, 0x0c)?;
    Some(Function {
        at,
        vendor,
        device: (ids >> 16) as u16,
        class: [(class >> 24) as u8, (class >> 16) as u8, (class >> 8) as u8],
        header: (header >> 16) as u8 & 0x7f,
    })
}

/// Calls `f` with every function on every bus ECAM covers, in order. A
/// device's functions 1 to 7 are looked at only when function 0 is there and
/// says it has more, as the specification requires.
pub fn scan(config: &impl Config, mut f: impl FnMut(Function)) {
    let (first, last) = config.buses();
    for bus in first..=last {
        for device in 0..32 {
            let at = Bdf {
                bus,
                device,
                function: 0,
            };
            let Some(zero) = identify(config, at) else {
                continue;
            };
            let multi = config
                .read(at, 0x0c)
                .is_some_and(|header| header & (1 << 23) != 0);
            f(zero);
            if multi {
                for function in 1..8 {
                    if let Some(found) = identify(config, Bdf { function, ..at }) {
                        f(found);
                    }
                }
            }
        }
    }
}

/// What a BAR decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Io,
    Mem32,
    Mem64,
}

/// One implemented BAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub index: u8,
    pub kind: Kind,
    pub prefetchable: bool,
    pub address: u64,
    pub size: u64,
}

const COMMAND: u16 = 0x04;
const IO_AND_MEMORY: u32 = 0b11;

/// Reads and sizes a function's BARs. A BAR that sizes to zero isn't
/// implemented and is left out; the second half of a 64-bit BAR is part of
/// the first.
pub fn bars(config: &impl Config, function: &Function) -> [Option<Bar>; 6] {
    let mut found = [None; 6];
    let count = function.bar_count();
    if count == 0 {
        return found;
    }
    let at = function.at;
    let Some(command) = config.read(at, COMMAND) else {
        return found;
    };
    // Only the low 16 bits are the command register. The high 16 are the
    // status register, whose error bits clear when a one is written to them,
    // so the writes here give it zeros, which change nothing.
    let command = command & 0xffff;
    let quiet = !function.is_host_bridge();
    if quiet {
        config.write(at, COMMAND, command & !IO_AND_MEMORY);
    }

    let mut i = 0;
    while i < count {
        let offset = 0x10 + 4 * i as u16;
        let Some((low, low_mask)) = probe(config, at, offset) else {
            break;
        };
        if low & 1 == 1 {
            let size = lowest_bit(u64::from(low_mask & !0x3));
            if size != 0 {
                found[i] = Some(Bar {
                    index: i as u8,
                    kind: Kind::Io,
                    prefetchable: false,
                    address: u64::from(low & !0x3),
                    size,
                });
            }
            i += 1;
            continue;
        }
        let prefetchable = low & 0x8 != 0;
        if (low >> 1) & 0b11 == 0b10 && i + 1 < count {
            let Some((high, high_mask)) = probe(config, at, offset + 4) else {
                break;
            };
            let mask = (u64::from(high_mask) << 32) | u64::from(low_mask & !0xf);
            let size = lowest_bit(mask);
            if size != 0 {
                found[i] = Some(Bar {
                    index: i as u8,
                    kind: Kind::Mem64,
                    prefetchable,
                    address: (u64::from(high) << 32) | u64::from(low & !0xf),
                    size,
                });
            }
            i += 2;
        } else {
            let size = lowest_bit(u64::from(low_mask & !0xf));
            if size != 0 {
                found[i] = Some(Bar {
                    index: i as u8,
                    kind: Kind::Mem32,
                    prefetchable,
                    address: u64::from(low & !0xf),
                    size,
                });
            }
            i += 1;
        }
    }

    if quiet {
        config.write(at, COMMAND, command);
    }
    found
}

/// The command register's bits a driver turns on: answer memory accesses,
/// master the bus (for DMA), and keep the legacy interrupt line quiet.
pub const MEMORY_SPACE: u32 = 1 << 1;
pub const BUS_MASTER: u32 = 1 << 2;
pub const INTX_DISABLE: u32 = 1 << 10;

/// The status register's capability-list bit, in the dword at 0x04, and
/// where the list starts.
const CAPABILITY_LIST: u32 = 1 << 20;
const CAPABILITY_POINTER: u16 = 0x34;

/// The capability IDs used here (PCI Local Bus Specification 3.0, appendix
/// H).
pub const MSI: u8 = 0x05;
pub const PCI_EXPRESS: u8 = 0x10;

/// Where capability `id` starts in the function's configuration space, if
/// it has one. The list lives in the 192 bytes after the header, so at most
/// 48 entries are followed, and a list that loops ends there.
pub fn capability(config: &impl Config, at: Bdf, id: u8) -> Option<u16> {
    if config.read(at, COMMAND)? & CAPABILITY_LIST == 0 {
        return None;
    }
    let mut pointer = (config.read(at, CAPABILITY_POINTER)? & 0xFC) as u16;
    for _ in 0..48 {
        if pointer < 0x40 {
            return None;
        }
        let header = config.read(at, pointer)?;
        if header as u8 == id {
            return Some(pointer);
        }
        pointer = ((header >> 8) & 0xFC) as u16;
    }
    None
}

/// Lets a device's driver run it: memory space and bus mastering on, the
/// legacy interrupt line off. Writes zeros to the status half, which
/// changes nothing there.
pub fn enable_driver(config: &impl Config, at: Bdf) -> bool {
    let Some(value) = config.read(at, COMMAND) else {
        return false;
    };
    config.write(
        at,
        COMMAND,
        (value & 0xFFFF) | MEMORY_SPACE | BUS_MASTER | INTX_DISABLE,
    )
}

/// The MSI message that reaches local APIC `apic_id` at `vector`: fixed
/// delivery, edge-triggered, physical destination (SDM 3A, 11.11). Without
/// interrupt remapping the destination is 8 bits.
pub const fn msi_message(apic_id: u8, vector: u8) -> (u64, u16) {
    (0xFEE0_0000 | ((apic_id as u64) << 12), vector as u16)
}

/// Why MSI couldn't be set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsiProblem {
    /// The function has no MSI capability.
    NoCapability,
    /// Its configuration space stopped answering.
    Unreachable,
}

impl fmt::Display for MsiProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MsiProblem::NoCapability => write!(f, "it has no MSI capability"),
            MsiProblem::Unreachable => write!(f, "its configuration space didn't answer"),
        }
    }
}

/// Points the function's MSI at `address` with `data` (from
/// [`msi_message`]), one vector, unmasked, and enables it; disabled while
/// the message is written. The capability's offset.
pub fn enable_msi(
    config: &impl Config,
    at: Bdf,
    address: u64,
    data: u16,
) -> Result<u16, MsiProblem> {
    let cap = capability(config, at, MSI).ok_or(MsiProblem::NoCapability)?;
    let header = config.read(at, cap).ok_or(MsiProblem::Unreachable)?;
    let control = (header >> 16) as u16;
    let wide = control & MSI_64_BIT != 0;
    // One vector (multiple message enable 0), and off for now.
    let off = control & !(MSI_MULTIPLE_ENABLE | MSI_ENABLE);
    config.write(at, cap, (header & 0xFFFF) | (u32::from(off) << 16));
    config.write(at, cap + 4, address as u32);
    let data_at = if wide {
        config.write(at, cap + 8, (address >> 32) as u32);
        cap + 0x0C
    } else {
        cap + 8
    };
    // The data register is the dword's low half; the high half is reserved,
    // or the extended data, which stays off.
    let old = config.read(at, data_at).ok_or(MsiProblem::Unreachable)?;
    config.write(at, data_at, (old & 0xFFFF_0000) | u32::from(data));
    if control & MSI_PER_VECTOR_MASK != 0 {
        let mask_at = if wide { cap + 0x10 } else { cap + 0x0C };
        let mask = config.read(at, mask_at).ok_or(MsiProblem::Unreachable)?;
        config.write(at, mask_at, mask & !1);
    }
    config.write(
        at,
        cap,
        (header & 0xFFFF) | (u32::from(off | MSI_ENABLE) << 16),
    );
    Ok(cap)
}

/// MSI's message control bits.
const MSI_ENABLE: u16 = 1 << 0;
const MSI_MULTIPLE_ENABLE: u16 = 0b111 << 4;
const MSI_64_BIT: u16 = 1 << 7;
const MSI_PER_VECTOR_MASK: u16 = 1 << 8;

/// A BAR's value, and what reads back after writing all ones to it; the
/// value is put back before returning.
fn probe(config: &impl Config, at: Bdf, offset: u16) -> Option<(u32, u32)> {
    let value = config.read(at, offset)?;
    config.write(at, offset, u32::MAX);
    let mask = config.read(at, offset);
    config.write(at, offset, value);
    Some((value, mask?))
}

/// The lowest set bit, which is the size of a region whose address bits
/// above it are writable. Zero for zero.
fn lowest_bit(mask: u64) -> u64 {
    mask.isolate_lowest_one()
}

/// Writes the PCI lines: a summary, with where the I210s are, then one line
/// per function.
pub fn report(out: &mut impl Write, config: &impl Config) -> fmt::Result {
    let mut count = 0;
    let mut i210s = 0;
    scan(config, |f| {
        count += 1;
        i210s += usize::from(f.is_i210());
    });
    write!(out, "  pci: {count} functions, ")?;
    match i210s {
        0 => write!(out, "no I210")?,
        1 => write!(out, "1 I210 at")?,
        n => write!(out, "{n} I210s at")?,
    }
    let mut result = Ok(());
    scan(config, |f| {
        if f.is_i210() && result.is_ok() {
            result = write!(out, " {}", f.at);
        }
    });
    result?;
    writeln!(out)?;

    scan(config, |f| {
        if result.is_ok() {
            result = function_line(out, config, &f);
        }
    });
    result
}

fn function_line(out: &mut impl Write, config: &impl Config, f: &Function) -> fmt::Result {
    write!(
        out,
        "  pci {}: {:04x}:{:04x}, class {:02x}.{:02x}.{:02x}",
        f.at, f.vendor, f.device, f.class[0], f.class[1], f.class[2]
    )?;
    for bar in bars(config, f).iter().flatten() {
        let kind = match bar.kind {
            Kind::Io => "io",
            Kind::Mem32 => "mem32",
            Kind::Mem64 => "mem64",
        };
        write!(out, ", BAR{} {kind} {:#x} ", bar.index, bar.address)?;
        size(out, bar.size)?;
        if bar.prefetchable {
            write!(out, " prefetchable")?;
        }
    }
    writeln!(out)
}

/// A size in the largest unit that divides it: GiB, MiB, KiB or bytes.
fn size(out: &mut impl Write, bytes: u64) -> fmt::Result {
    for (unit, name) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return write!(out, "{} {name}", bytes / unit);
        }
    }
    write!(out, "{bytes} bytes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phys::fake::Memory;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// A model of a few functions' configuration space: plain registers,
    /// except that BARs keep only their writable bits, the status register's
    /// error bits clear when written with ones, and every write is logged.
    #[derive(Default)]
    struct Model {
        registers: RefCell<BTreeMap<(Bdf, u16), u32>>,
        /// Per BAR register: the bits software can write, and the read-only
        /// type bits.
        bars: BTreeMap<(Bdf, u16), (u32, u32)>,
        writes: RefCell<Vec<(Bdf, u16, u32)>>,
        /// Set when a BAR held all ones while its function decoded.
        decoding_while_probed: RefCell<Vec<Bdf>>,
    }

    fn bdf(bus: u8, device: u8, function: u8) -> Bdf {
        Bdf {
            bus,
            device,
            function,
        }
    }

    impl Model {
        fn function(&mut self, at: Bdf, ids: u32, class: u32, header: u32) {
            let mut r = self.registers.borrow_mut();
            r.insert((at, 0x00), ids);
            r.insert((at, 0x04), 0x0010_0007);
            r.insert((at, 0x08), class);
            r.insert((at, 0x0c), header << 16);
        }

        /// A BAR of `size` bytes at `address`, with `kind` its low type bits.
        fn bar(&mut self, at: Bdf, offset: u16, address: u32, size: u32, kind: u32) {
            let type_mask = if kind & 1 == 1 { 0x3 } else { 0xf };
            let writable = !(size - 1) & !type_mask;
            self.bars.insert((at, offset), (writable, kind));
            self.registers
                .borrow_mut()
                .insert((at, offset), (address & writable) | kind);
        }
    }

    impl Config for Model {
        fn buses(&self) -> (u8, u8) {
            (0, 3)
        }

        fn read(&self, at: Bdf, offset: u16) -> Option<u32> {
            let r = self.registers.borrow();
            if !r.contains_key(&(at, 0)) {
                // Nothing there: reads come back all ones.
                return Some(u32::MAX);
            }
            Some(r.get(&(at, offset)).copied().unwrap_or(0))
        }

        fn write(&self, at: Bdf, offset: u16, value: u32) -> bool {
            self.writes.borrow_mut().push((at, offset, value));
            let mut r = self.registers.borrow_mut();
            let stored = match (offset, self.bars.get(&(at, offset))) {
                (_, Some(&(writable, kind))) => {
                    let command = r.get(&(at, 0x04)).copied().unwrap_or(0);
                    if value == u32::MAX && command & IO_AND_MEMORY != 0 {
                        self.decoding_while_probed.borrow_mut().push(at);
                    }
                    (value & writable) | kind
                }
                (0x04, None) => {
                    let old = r.get(&(at, 0x04)).copied().unwrap_or(0);
                    let status = (old >> 16) & !(value >> 16);
                    (status << 16) | (value & 0xffff)
                }
                // A BAR the function doesn't implement reads as zero.
                (0x10..0x18, None) => 0,
                (0x18..0x28, None) if r.get(&(at, 0x0c)).is_some_and(|h| (h >> 16) & 0x7f == 0) => {
                    0
                }
                _ => value,
            };
            r.insert((at, offset), stored);
            true
        }
    }

    /// A function with a capability list: power management at 0x40, MSI at
    /// 0x50 (64-bit when `wide`, with per-vector masking), PCI Express at
    /// 0x70.
    fn with_capabilities(wide: bool) -> (Model, Bdf) {
        let mut m = Model::default();
        let at = bdf(0, 2, 0);
        m.function(at, 0x10c9_8086, 0x0200_0000, 0);
        let mut r = m.registers.borrow_mut();
        r.insert((at, 0x04), 0x0010_0000);
        r.insert((at, 0x34), 0x40);
        r.insert((at, 0x40), 0x0003_5001);
        let control: u32 = if wide { 0x0180 } else { 0x0100 } | (0b011 << 1);
        r.insert((at, 0x50), (control << 16) | 0x7005);
        r.insert((at, 0x5c), 0xffff_0000);
        r.insert((at, 0x60), 0x1);
        r.insert((at, 0x58), 0xabcd_0000);
        r.insert((at, 0x70), 0x0002_0010);
        drop(r);
        (m, at)
    }

    #[test]
    fn capabilities_are_found_along_the_list() {
        let (m, at) = with_capabilities(true);
        assert_eq!(capability(&m, at, MSI), Some(0x50));
        assert_eq!(capability(&m, at, PCI_EXPRESS), Some(0x70));
        assert_eq!(capability(&m, at, 0x11), None);
        // Without the status bit there is no list.
        m.registers.borrow_mut().insert((at, 0x04), 0);
        assert_eq!(capability(&m, at, MSI), None);
    }

    #[test]
    fn a_capability_list_that_loops_ends() {
        let (m, at) = with_capabilities(true);
        m.registers.borrow_mut().insert((at, 0x70), 0x0002_4010);
        assert_eq!(capability(&m, at, 0x11), None);
    }

    #[test]
    fn msi_is_written_disabled_then_enabled_with_one_vector() {
        let (m, at) = with_capabilities(true);
        let (address, data) = msi_message(0, 0x50);
        assert_eq!(address, 0xFEE0_0000);
        assert_eq!(enable_msi(&m, at, address, data), Ok(0x50));
        let r = m.registers.borrow();
        assert_eq!(r[&(at, 0x54)], 0xFEE0_0000);
        assert_eq!(r[&(at, 0x58)], 0);
        assert_eq!(r[&(at, 0x5c)], 0xffff_0050);
        // The mask bit is clear, and the enable is the last write.
        assert_eq!(r[&(at, 0x60)], 0);
        let control = r[&(at, 0x50)] >> 16;
        assert_eq!(control & 0x71, 1);
        let writes = m.writes.borrow();
        let first = writes.iter().position(|w| w.1 == 0x50).unwrap();
        assert_eq!((writes[first].2 >> 16) & 1, 0);
        assert_eq!(writes.last().unwrap().1, 0x50);
    }

    #[test]
    fn a_32_bit_msi_keeps_its_data_after_the_address() {
        let (m, at) = with_capabilities(false);
        enable_msi(&m, at, 0xFEE0_1000, 0x51).unwrap();
        let r = m.registers.borrow();
        assert_eq!(r[&(at, 0x54)], 0xFEE0_1000);
        assert_eq!(r[&(at, 0x58)], 0xabcd_0051);
        assert_eq!(msi_message(1, 0x51).0, 0xFEE0_1000);
    }

    #[test]
    fn no_msi_capability_is_said() {
        let (m, at) = with_capabilities(true);
        m.registers.borrow_mut().insert((at, 0x40), 0x0003_0001);
        assert_eq!(
            enable_msi(&m, at, 0xFEE0_0000, 0x50),
            Err(MsiProblem::NoCapability)
        );
    }

    #[test]
    fn a_driver_gets_memory_bus_mastering_and_no_legacy_line() {
        let (m, at) = with_capabilities(true);
        m.registers.borrow_mut().insert((at, 0x04), 0xF810_0000);
        assert!(enable_driver(&m, at));
        let command = m.registers.borrow()[&(at, 0x04)];
        assert_eq!(command & 0xFFFF, MEMORY_SPACE | BUS_MASTER | INTX_DISABLE);
        // The status bits stay.
        assert_eq!(command >> 16, 0xF810);
    }

    /// A host bridge, a multi-function device with an I/O and a 32-bit BAR,
    /// a bridge, and two I210s with 64-bit memory BARs behind it.
    fn machine() -> Model {
        let mut m = Model::default();
        m.function(bdf(0, 0, 0), 0x5af0_8086, 0x0600_000b, 0);
        m.bar(bdf(0, 0, 0), 0x10, 0xfed1_0000, 0x8000, 0);
        m.function(bdf(0, 0x1f, 0), 0x2918_8086, 0x0601_0002, 0x80);
        m.function(bdf(0, 0x1f, 2), 0x2922_8086, 0x0106_0102, 0);
        m.bar(bdf(0, 0x1f, 2), 0x20, 0xc040, 32, 1);
        m.bar(bdf(0, 0x1f, 2), 0x24, 0xfebd_1000, 0x1000, 0);
        m.function(bdf(0, 0x13, 0), 0x5ada_8086, 0x0604_00f1, 1);
        for bus in [1, 2] {
            let at = bdf(bus, 0, 0);
            m.function(at, 0x157b_8086, 0x0200_0003, 0);
            m.bar(
                at,
                0x10,
                0x9110_0000 + (u32::from(bus) << 20),
                0x2_0000,
                0x4,
            );
            m.bars.insert((at, 0x14), (u32::MAX, 0));
            m.bar(at, 0x18, 0xa000 + (u32::from(bus) << 8), 32, 1);
            m.bar(at, 0x1c, 0x9120_0000 + (u32::from(bus) << 20), 0x4000, 0x4);
            m.bars.insert((at, 0x20), (u32::MAX, 0));
        }
        // Function 3 of a device with no function 0, which must not be found.
        m.function(bdf(0, 0x05, 3), 0x1234_1af4, 0xff00_0000, 0);
        m
    }

    fn report_of(m: &Model) -> String {
        let mut out = String::new();
        report(&mut out, m).unwrap();
        out
    }

    #[test]
    fn a_scan_finds_functions_and_sizes_their_bars() {
        let m = machine();
        assert_eq!(
            report_of(&m),
            "  pci: 6 functions, 2 I210s at 01:00.0 02:00.0\n\
             \x20 pci 00:00.0: 8086:5af0, class 06.00.00, BAR0 mem32 0xfed10000 32 KiB\n\
             \x20 pci 00:13.0: 8086:5ada, class 06.04.00\n\
             \x20 pci 00:1f.0: 8086:2918, class 06.01.00\n\
             \x20 pci 00:1f.2: 8086:2922, class 01.06.01, BAR4 io 0xc040 32 bytes, \
             BAR5 mem32 0xfebd1000 4 KiB\n\
             \x20 pci 01:00.0: 8086:157b, class 02.00.00, BAR0 mem64 0x91200000 128 KiB, \
             BAR2 io 0xa100 32 bytes, BAR3 mem64 0x91300000 16 KiB\n\
             \x20 pci 02:00.0: 8086:157b, class 02.00.00, BAR0 mem64 0x91300000 128 KiB, \
             BAR2 io 0xa200 32 bytes, BAR3 mem64 0x91400000 16 KiB\n"
        );
    }

    #[test]
    fn functions_past_zero_need_the_multi_function_bit() {
        // Device 5 is single-function, so its function 3 isn't looked at
        // (some devices answer every function number with function 0's
        // registers). Device 6 sets the bit, so its function 3 is found.
        let mut m = Model::default();
        m.function(bdf(0, 5, 0), 0x1000_1af4, 0x0200_0000, 0);
        m.function(bdf(0, 5, 3), 0x1000_1af4, 0x0200_0000, 0);
        m.function(bdf(0, 6, 0), 0x2918_8086, 0x0601_0002, 0x80);
        m.function(bdf(0, 6, 3), 0x2930_8086, 0x0c05_0002, 0);
        assert_eq!(
            report_of(&m),
            "  pci: 3 functions, no I210\n\
             \x20 pci 00:05.0: 1af4:1000, class 02.00.00\n\
             \x20 pci 00:06.0: 8086:2918, class 06.01.00\n\
             \x20 pci 00:06.3: 8086:2930, class 0c.05.00\n"
        );
    }

    #[test]
    fn sizing_puts_everything_back() {
        let m = machine();
        let before = m.registers.borrow().clone();
        report_of(&m);
        // A register never written reads as zero, so one that sizing wrote
        // and put back to zero has its old value.
        let after = m.registers.borrow();
        for (key, value) in after.iter() {
            assert_eq!(*value, before.get(key).copied().unwrap_or(0), "{key:?}");
        }
        assert!(before.keys().all(|key| after.contains_key(key)));
    }

    #[test]
    fn only_a_host_bridge_decodes_while_its_bars_are_probed() {
        let m = machine();
        report_of(&m);
        assert_eq!(*m.decoding_while_probed.borrow(), [bdf(0, 0, 0)]);
    }

    #[test]
    fn writes_never_clear_status_bits() {
        let m = machine();
        m.registers
            .borrow_mut()
            .insert((bdf(0, 0x1f, 2), 0x04), 0xf900_0007);
        report_of(&m);
        assert_eq!(m.registers.borrow()[&(bdf(0, 0x1f, 2), 0x04)], 0xf900_0007);
        for &(_, offset, value) in m.writes.borrow().iter() {
            if offset == COMMAND {
                assert_eq!(value >> 16, 0, "a write to the status register");
            }
        }
    }

    #[test]
    fn a_64_bit_bar_above_4g() {
        let mut m = Model::default();
        let at = bdf(0, 2, 0);
        m.function(at, 0x1111_1234, 0x0300_0000, 0);
        m.bar(at, 0x10, 0, 0x1000_0000, 0xc);
        m.bars.insert((at, 0x14), (0xffff_ffff, 0));
        m.registers.borrow_mut().insert((at, 0x14), 0x8);
        assert_eq!(
            bars(&m, &identify(&m, at).unwrap())[0],
            Some(Bar {
                index: 0,
                kind: Kind::Mem64,
                prefetchable: true,
                address: 0x8_0000_0000,
                size: 0x1000_0000,
            })
        );
    }

    #[test]
    fn a_bridge_has_two_bars_and_a_cardbus_bridge_none() {
        let mut m = Model::default();
        let bridge = bdf(0, 1, 0);
        m.function(bridge, 0x0001_1b36, 0x0604_0000, 1);
        m.bar(bridge, 0x10, 0xfe00_0000, 0x1000, 0);
        // Offset 0x18 is the bus numbers in a bridge's header, not a BAR.
        m.registers.borrow_mut().insert((bridge, 0x18), 0x0002_0100);
        let found = bars(&m, &identify(&m, bridge).unwrap());
        assert_eq!(found.iter().flatten().count(), 1);
        assert_eq!(m.registers.borrow()[&(bridge, 0x18)], 0x0002_0100);
        assert!(
            m.writes
                .borrow()
                .iter()
                .all(|&(_, offset, _)| offset != 0x18)
        );

        let cardbus = bdf(0, 2, 0);
        m.function(cardbus, 0x0002_1b36, 0x0607_0000, 2);
        let found = bars(&m, &identify(&m, cardbus).unwrap());
        assert!(found.iter().all(Option::is_none));
    }

    #[test]
    fn linux_report_prints_linuxs_scan_as_the_loader_prints_its_own() {
        // What Linux's sysfs shows for the machine above: per function its
        // IDs, class and a resource file of start, end and flags, BARs first.
        // Linux adds flags of its own, such as IORESOURCE_SIZEALIGN (0x40000),
        // which change nothing here.
        let dir = crate::acpi::build::Scratch::new("pci");
        type Sysfs<'a> = (&'a str, u16, u16, u32, &'a [(u64, u64, u64)]);
        let functions: [Sysfs; 6] = [
            (
                "00:00.0",
                0x8086,
                0x5af0,
                0x060000,
                &[(0xfed1_0000, 0x8000, 0x40200)],
            ),
            ("00:13.0", 0x8086, 0x5ada, 0x060400, &[]),
            ("00:1f.0", 0x8086, 0x2918, 0x060100, &[]),
            (
                "00:1f.2",
                0x8086,
                0x2922,
                0x010601,
                &[
                    (0, 0, 0),
                    (0, 0, 0),
                    (0, 0, 0),
                    (0, 0, 0),
                    (0xc040, 32, 0x40101),
                    (0xfebd_1000, 0x1000, 0x40200),
                ],
            ),
            (
                "01:00.0",
                0x8086,
                0x157b,
                0x020000,
                &[
                    (0x9120_0000, 0x2_0000, 0x140204),
                    (0, 0, 0),
                    (0xa100, 32, 0x40101),
                    (0x9130_0000, 0x4000, 0x140204),
                ],
            ),
            (
                "02:00.0",
                0x8086,
                0x157b,
                0x020000,
                &[
                    (0x9130_0000, 0x2_0000, 0x140204),
                    (0, 0, 0),
                    (0xa200, 32, 0x40101),
                    (0x9140_0000, 0x4000, 0x140204),
                ],
            ),
        ];
        for (name, vendor, device, class, bars) in functions {
            let d = dir.0.join(format!("0000:{name}"));
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("vendor"), format!("{vendor:#06x}\n")).unwrap();
            std::fs::write(d.join("device"), format!("{device:#06x}\n")).unwrap();
            std::fs::write(d.join("class"), format!("{class:#08x}\n")).unwrap();
            let mut resource = String::new();
            for i in 0..13 {
                let (start, size, flags) = bars.get(i).copied().unwrap_or((0, 0, 0));
                let end = if size == 0 { 0 } else { start + size - 1 };
                resource += &format!("{start:#018x} {end:#018x} {flags:#018x}\n");
            }
            std::fs::write(d.join("resource"), resource).unwrap();
        }
        assert_eq!(
            crate::acpi::build::linux_report("--pci-lines", &dir.0),
            report_of(&machine())
        );
    }

    #[test]
    fn sizes_are_shown_in_the_largest_unit() {
        let shown = |bytes| {
            let mut s = String::new();
            size(&mut s, bytes).unwrap();
            s
        };
        assert_eq!(shown(8), "8 bytes");
        assert_eq!(shown(4096), "4 KiB");
        assert_eq!(shown(0x1_8000), "96 KiB");
        assert_eq!(shown(16 << 20), "16 MiB");
        assert_eq!(shown(1 << 32), "4 GiB");
        assert_eq!(shown(1536), "1536 bytes");
    }

    #[test]
    fn ecam_reaches_configuration_space_through_memory() {
        let memory = Memory::default();
        let ecam = Ecam {
            base: 0xb000_0000,
            segment: 0,
            start_bus: 0,
            end_bus: 1,
        };
        let mut space = vec![0xff; 4096];
        space[..4].copy_from_slice(&0x29c0_8086u32.to_le_bytes());
        space[8..12].copy_from_slice(&0x0600_0000u32.to_le_bytes());
        memory.place(0xb000_0000, &space);
        // Bus 1, device 0, function 0: nothing there.
        memory.place(0xb010_0000, &[0xff; 4096]);
        let config = EcamConfig::new(&memory, ecam);
        let mut found = Vec::new();
        // Only the two placed functions can be read; the scan of the rest
        // finds nothing rather than failing.
        scan(&config, |f| found.push((f.at, f.vendor, f.device)));
        assert_eq!(found, [(bdf(0, 0, 0), 0x8086, 0x29c0)]);
        assert_eq!(config.read(bdf(0, 0, 0), 2), None);
        assert_eq!(config.read(bdf(0, 0, 0), 4096), None);
        assert_eq!(config.read(bdf(2, 0, 0), 0), None);
    }
}
