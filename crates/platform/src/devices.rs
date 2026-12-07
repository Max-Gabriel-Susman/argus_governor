//! Where the devices the node touches keep their registers, from the ACPI
//! tables and the PCI scan: what the page tables map uncached, and what the
//! interrupt and time code programs.
//!
//! The local APIC and the IOAPICs come from the MADT, the HPET from its own
//! table, PCI configuration space from the MCFG, and the TPM's registers
//! from the TCG PC Client Platform TPM Profile specification, which fixes
//! them at 0xFED40000, five 4 KiB localities, for both the FIFO and the CRB
//! interface; they're mapped only when there's a TPM2 table. Memory BARs
//! come from the PCI scan. The COM ports the namespace describes come from
//! the DSDT and the SSDTs (see the comports module).

use crate::acpi::{self, Ecam, MadtEntry, RootTables, Tables};
use crate::comports::{self, Found};
use crate::pci::{self, Config, Kind};
use crate::phys::Physical;
use crate::wdat::{self, Wdat};

/// The local APIC's address when the MADT doesn't give one: the
/// architectural default (SDM 3A, 11.4.1).
pub const DEFAULT_LOCAL_APIC: u64 = 0xFEE0_0000;

/// The TPM's register block (TCG PC Client PTP, 5.4.1 and 6.4.1).
pub const TPM_BASE: u64 = 0xFED4_0000;
pub const TPM_SIZE: u64 = 0x5000;

/// How many IOAPICs are kept. QEMU's q35 has one, and so does the box.
pub const MAX_IOAPICS: usize = 4;

/// One IOAPIC: its ID, its registers' address and the first GSI it routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoApic {
    pub id: u8,
    pub address: u64,
    pub gsi_base: u32,
}

/// An ISA IRQ the MADT moves: it arrives at `gsi`, with the polarity and
/// trigger mode in `flags` (ACPI 6.5, table 5.26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Override {
    pub source: u8,
    pub gsi: u32,
    pub flags: u16,
}

/// How many interrupt source overrides are kept. QEMU has five.
pub const MAX_OVERRIDES: usize = 16;

/// What the firmware's tables say about the devices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    pub local_apic: Option<u64>,
    pub ioapics: [Option<IoApic>; MAX_IOAPICS],
    pub overrides: [Option<Override>; MAX_OVERRIDES],
    pub hpet: Option<u64>,
    pub ecam: Option<Ecam>,
    pub tpm: bool,
    /// The PNP0501 devices in the DSDT and the SSDTs.
    pub uarts: Found,
    /// The firmware's watchdog, if it has a WDAT: the table, or why it
    /// can't be used.
    pub wdat: Option<Result<Wdat, wdat::Problem>>,
    /// The FADT's reset register, if it has one in I/O space.
    pub reset: Option<acpi::ResetRegister>,
}

impl Devices {
    /// Reads what the ACPI tables say.
    pub fn from_tables(tables: &impl Tables) -> Self {
        let mut devices = Self::default();
        acpi::find(tables, b"APIC", |madt| {
            devices.local_apic = acpi::madt_local_apic(madt).map(u64::from);
            let (mut ioapics, mut overrides) = (0, 0);
            acpi::madt_entries(madt, |entry| match entry {
                MadtEntry::IoApic {
                    id,
                    address,
                    gsi_base,
                } if ioapics < MAX_IOAPICS => {
                    devices.ioapics[ioapics] = Some(IoApic {
                        id,
                        address: address.into(),
                        gsi_base,
                    });
                    ioapics += 1;
                }
                MadtEntry::Override { source, gsi, flags } if overrides < MAX_OVERRIDES => {
                    devices.overrides[overrides] = Some(Override { source, gsi, flags });
                    overrides += 1;
                }
                MadtEntry::LocalApicAddress(address) => devices.local_apic = Some(address),
                _ => {}
            });
        });
        devices.hpet = acpi::find(tables, b"HPET", |hpet| acpi::hpet_base(hpet)).flatten();
        devices.ecam = acpi::ecam(tables);
        devices.tpm = acpi::find(tables, b"TPM2", |_| ()).is_some();
        devices.wdat = acpi::find(tables, b"WDAT", |wdat| Wdat::parse(wdat));
        devices.reset = acpi::find(tables, b"FACP", |fadt| acpi::fadt_reset(fadt)).flatten();
        tables.dsdt(&mut |dsdt| comports::scan(dsdt, &mut devices.uarts));
        for i in 0..tables.count() {
            tables.with(i, &mut |table| {
                if acpi::signature(table) == Some(*b"SSDT") {
                    comports::scan(table, &mut devices.uarts);
                }
            });
        }
        devices
    }

    /// Reads the ACPI tables behind the RSDP at `rsdp`. With no RSDP, or
    /// tables that can't be read, there are no devices but the local APIC
    /// at its default address.
    pub fn discover(physical: &impl Physical, rsdp: Option<u64>) -> Self {
        let root = rsdp.and_then(|address| {
            let rsdp = acpi::read_rsdp(physical, address).ok()?;
            acpi::read_root(physical, &rsdp).ok()
        });
        match root {
            Some(root) => Self::from_tables(&RootTables::new(physical, root)),
            None => Self::default(),
        }
    }

    /// The local APIC's address, or the architectural default.
    pub fn local_apic(&self) -> u64 {
        self.local_apic.unwrap_or(DEFAULT_LOCAL_APIC)
    }

    /// Where ISA IRQ `irq` arrives, and its flags: an override's, or the
    /// same-numbered GSI, edge-triggered and active high, as ISA IRQs are by
    /// default.
    pub fn isa_irq(&self, irq: u8) -> (u32, u16) {
        self.overrides
            .iter()
            .flatten()
            .find(|o| o.source == irq)
            .map_or((irq.into(), 0), |o| (o.gsi, o.flags))
    }

    /// Calls `f` with each device register range from the ACPI tables, as
    /// `(start, end)`. Ranges are whole pages; the page tables widen them.
    pub fn ranges(&self, mut f: impl FnMut(u64, u64)) {
        let local_apic = self.local_apic();
        f(local_apic, local_apic + 0x1000);
        for ioapic in self.ioapics.iter().flatten() {
            f(ioapic.address, ioapic.address + 0x1000);
        }
        if let Some(hpet) = self.hpet {
            f(hpet, hpet + 0x1000);
        }
        if let Some(ecam) = self.ecam {
            let buses = u64::from(ecam.end_bus - ecam.start_bus) + 1;
            f(ecam.base, ecam.base + (buses << 20));
        }
        if self.tpm {
            f(TPM_BASE, TPM_BASE + TPM_SIZE);
        }
        // A WDAT's registers in memory, a page for each; most are in I/O
        // space, which needs no mapping.
        if let Some(Ok(wdat)) = &self.wdat {
            for register in wdat.memory_registers() {
                let page = register.address & !0xFFF;
                f(page, page + 0x1000);
            }
        }
    }
}

/// Calls `f` with each assigned memory BAR the PCI scan finds, as
/// `(start, end)`. Sizing a BAR writes to the function's configuration
/// space, as the inventory's scan does, and puts every register back.
pub fn memory_bars(config: &impl Config, mut f: impl FnMut(u64, u64)) {
    pci::scan(config, |function| {
        for bar in pci::bars(config, &function).into_iter().flatten() {
            if bar.kind != Kind::Io && bar.address != 0 {
                f(bar.address, bar.address.saturating_add(bar.size));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acpi::build::{hpet, mcfg, qemu_madt, table, tpm2};

    /// The tables as a list, for [`Tables`].
    struct List(Vec<Vec<u8>>);

    impl Tables for List {
        fn count(&self) -> usize {
            self.0.len()
        }

        fn with(&self, i: usize, f: &mut dyn FnMut(&dyn acpi::Bytes)) -> bool {
            f(&self.0[i]);
            true
        }

        /// The DSDT is in the list too, here, though a real root table
        /// never lists it.
        fn dsdt(&self, f: &mut dyn FnMut(&dyn acpi::Bytes)) -> bool {
            match self.0.iter().find(|t| t.starts_with(b"DSDT")) {
                Some(dsdt) => {
                    f(dsdt);
                    true
                }
                None => false,
            }
        }
    }

    #[test]
    fn qemu_s_tables_give_its_devices() {
        let tables = List(vec![
            qemu_madt(),
            hpet(0xFED0_0000),
            mcfg(&[(0xB000_0000, 0, 0, 255)]),
        ]);
        let devices = Devices::from_tables(&tables);
        assert_eq!(devices.local_apic, Some(0xFEE0_0000));
        assert_eq!(
            devices.ioapics[0],
            Some(IoApic {
                id: 0,
                address: 0xFEC0_0000,
                gsi_base: 0
            })
        );
        assert_eq!(devices.hpet, Some(0xFED0_0000));
        assert!(!devices.tpm);
        assert_eq!(devices.isa_irq(0), (2, 0), "the timer's override");
        assert_eq!(devices.isa_irq(4), (4, 0), "COM1, no override");
        let mut ranges = Vec::new();
        devices.ranges(|s, e| ranges.push((s, e)));
        assert_eq!(
            ranges,
            [
                (0xFEE0_0000, 0xFEE0_1000),
                (0xFEC0_0000, 0xFEC0_1000),
                (0xFED0_0000, 0xFED0_1000),
                (0xB000_0000, 0xC000_0000),
            ]
        );
    }

    #[test]
    fn a_tpm2_table_maps_the_tpm_s_localities() {
        let tables = List(vec![tpm2(6)]);
        let devices = Devices::from_tables(&tables);
        assert!(devices.tpm);
        let mut ranges = Vec::new();
        devices.ranges(|s, e| ranges.push((s, e)));
        assert!(ranges.contains(&(0xFED4_0000, 0xFED4_5000)));
        assert!(
            ranges.contains(&(DEFAULT_LOCAL_APIC, DEFAULT_LOCAL_APIC + 0x1000)),
            "no MADT: the default"
        );
    }

    #[test]
    fn an_ecam_region_covers_only_its_buses() {
        let tables = List(vec![mcfg(&[(0xE000_0000, 0, 0, 63)])]);
        let mut ranges = Vec::new();
        Devices::from_tables(&tables).ranges(|s, e| ranges.push((s, e)));
        assert!(ranges.contains(&(0xE000_0000, 0xE400_0000)));
    }

    #[test]
    fn a_64_bit_local_apic_address_wins() {
        let mut body = Vec::new();
        body.extend(0xFEE0_0000u32.to_le_bytes());
        body.extend(1u32.to_le_bytes());
        body.extend([5, 12, 0, 0]);
        body.extend(0x1_0000_0000u64.to_le_bytes());
        let tables = List(vec![table(b"APIC", 4, &body)]);
        assert_eq!(Devices::from_tables(&tables).local_apic(), 0x1_0000_0000);
    }

    /// Device (NAME) { Name (_HID, EisaId ("PNP0501")) Name (_CRS, { IO
    /// (base) IRQNoFlags (irq) }) }, with lengths under 64 bytes.
    fn uart_device(name: &[u8; 4], base: u16, irq: u8) -> Vec<u8> {
        let mut template = vec![0x47, 0x01];
        template.extend(base.to_le_bytes());
        template.extend(base.to_le_bytes());
        template.extend([0x01, 0x08, 0x22]);
        template.extend((1u16 << irq).to_le_bytes());
        template.extend([0x79, 0x00]);
        let mut body = name.to_vec();
        body.extend([0x08, b'_', b'H', b'I', b'D', 0x0C, 0x41, 0xD0, 0x05, 0x01]);
        body.extend([0x08, b'_', b'C', b'R', b'S', 0x11, template.len() as u8 + 3]);
        body.extend([0x0A, template.len() as u8]);
        body.extend(template);
        let mut device = vec![0x5B, 0x82, body.len() as u8 + 1];
        device.extend(body);
        device
    }

    #[test]
    fn com_ports_come_from_the_dsdt_and_the_ssdts() {
        let tables = List(vec![
            table(b"DSDT", 2, &uart_device(b"COM1", 0x3F8, 4)),
            table(b"SSDT", 2, &uart_device(b"UAR3", 0x3E8, 7)),
        ]);
        let uarts = Devices::from_tables(&tables).uarts.uarts;
        let found: Vec<_> = uarts
            .iter()
            .flatten()
            .map(|u| (u.name, u.base, u.irq))
            .collect();
        assert_eq!(
            found,
            [(*b"COM1", 0x3F8, Some(4)), (*b"UAR3", 0x3E8, Some(7))]
        );
    }

    #[test]
    fn the_fadt_points_to_the_dsdt() {
        let mut fadt = crate::acpi::build::fadt(0x608);
        fadt[40..44].copy_from_slice(&0x7FB0_0000u32.to_le_bytes());
        assert_eq!(acpi::fadt_dsdt(&fadt[..]), Some(0x7FB0_0000));
        fadt[140..148].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        assert_eq!(
            acpi::fadt_dsdt(&fadt[..]),
            Some(0x1_0000_0000),
            "X_DSDT wins"
        );
        assert_eq!(acpi::fadt_dsdt(&crate::acpi::build::fadt(0x608)[..]), None);
    }
}
