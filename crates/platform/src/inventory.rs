//! The hardware inventory: what the machine says about itself, printed one
//! subject per line, so a boot on the box can be compared line by line with
//! one in QEMU.

use core::fmt::{self, Write};

use governor_proto::{BootInfo, MemorySummary};

use crate::acpi::{self, NoTables, RootChecks, RootTables};
use crate::cpuid::{self, CpuInfo, Cpuid, FEATURES, ThisCpu};
use crate::pci::{self, EcamConfig};
use crate::phys::Physical;
use crate::serial::uart16550::{self, LEGACY_COM_BASES};

const MIB: u64 = 1 << 20;

/// Writes the inventory to `out`, reading the ACPI tables and PCI
/// configuration space through `physical`.
///
/// # Safety
///
/// Must run on a PC, where each legacy COM port address belongs to a 16550 or
/// to nothing, because this tests their scratch registers. A UART in use, such
/// as the one behind `out`, isn't disturbed: see [`uart16550::responds`].
/// Sizing the PCI BARs writes to every function's configuration space, so no
/// driver may be using a PCI device; every register is put back.
pub unsafe fn report(
    out: &mut impl Write,
    info: &BootInfo,
    physical: &impl Physical,
) -> fmt::Result {
    writeln!(out, "inventory:")?;
    cpu(out, &CpuInfo::new(ThisCpu))?;
    memory(out, &info.memory)?;
    let ecam = match info.rsdp {
        Some(address) => {
            writeln!(out, "  acpi: RSDP at {address:#x}")?;
            acpi_lines(out, physical, address)?
        }
        None => {
            writeln!(out, "  acpi: the firmware gave no RSDP")?;
            writeln!(out, "  acpi tables: none")?;
            acpi::detail_lines(out, &NoTables)?;
            None
        }
    };
    // SAFETY: the caller's guarantee, passed on.
    unsafe { com_ports(out)? };
    match ecam {
        Some(ecam) => pci::report(out, &EcamConfig::new(physical, ecam)),
        None => writeln!(out, "  pci: no ECAM region for segment 0, so no scan"),
    }
}

/// The ACPI lines, from the tables behind the RSDP at `rsdp`. Returns the
/// ECAM region for the PCI scan.
fn acpi_lines(
    out: &mut impl Write,
    physical: &impl Physical,
    rsdp: u64,
) -> Result<Option<acpi::Ecam>, fmt::Error> {
    let found = acpi::read_rsdp(physical, rsdp)
        .and_then(|r| acpi::read_root(physical, &r).map(|root| (r, root)));
    match found {
        Ok((rsdp, root)) => {
            let checks = RootChecks {
                rsdp_ok: rsdp.checksum_ok,
                root_name: root.name,
                root_ok: root.checksum_ok,
            };
            let tables = RootTables::new(physical, root);
            acpi::tables_line(out, &tables, &checks)?;
            acpi::detail_lines(out, &tables)?;
            Ok(acpi::ecam(&tables))
        }
        Err(problem) => {
            writeln!(out, "  acpi tables: {problem}")?;
            acpi::detail_lines(out, &NoTables)?;
            Ok(None)
        }
    }
}

fn cpu(out: &mut impl Write, cpu: &CpuInfo<impl Cpuid>) -> fmt::Result {
    let signature = cpu.signature();
    let brand = cpu.brand();
    writeln!(
        out,
        "  cpu: {}, family {}, model {:#x}, stepping {}: {}",
        cpuid::text(&cpu.vendor()),
        signature.family,
        signature.model,
        signature.stepping,
        brand.as_ref().map_or("no brand string", |b| cpuid::text(b)),
    )?;

    match cpu.hypervisor() {
        Some(vendor) => writeln!(out, "  hypervisor: {}", cpuid::text(&vendor))?,
        None => writeln!(out, "  hypervisor: none")?,
    }

    write!(out, "  has:")?;
    for feature in FEATURES.iter().filter(|f| cpu.has(f)) {
        write!(out, " {}", feature.name)?;
    }
    write!(out, "\n  lacks:")?;
    for feature in FEATURES.iter().filter(|f| !cpu.has(f)) {
        write!(out, " {}", feature.name)?;
    }
    writeln!(out)?;

    match cpu.tsc() {
        Some(tsc) => {
            write!(
                out,
                "  tsc: CPUID 0x15: crystal {} Hz, ratio {}/{}",
                tsc.crystal_hz, tsc.numerator, tsc.denominator
            )?;
            match tsc.frequency_hz() {
                Some(hz) => writeln!(out, ", so {hz} Hz"),
                None => writeln!(out, ", no frequency"),
            }
        }
        None => writeln!(out, "  tsc: no CPUID leaf 0x15"),
    }
}

fn memory(out: &mut impl Write, memory: &MemorySummary) -> fmt::Result {
    writeln!(
        out,
        "  memory: {} MiB of RAM, {} MiB free ({} MiB above 4 GiB), RAM ends at {:#x}, {} map entries",
        memory.ram / MIB,
        memory.free / MIB,
        memory.free_above_4g / MIB,
        memory.ram_end,
        memory.regions,
    )
}

/// Which legacy COM port addresses have a 16550 answering.
///
/// # Safety
///
/// As for [`report`].
unsafe fn com_ports(out: &mut impl Write) -> fmt::Result {
    write!(out, "  com ports:")?;
    for (i, base) in LEGACY_COM_BASES.into_iter().enumerate() {
        // SAFETY: the caller guarantees `base` belongs to a 16550 or nothing.
        let answer = if unsafe { uart16550::responds(base) } {
            "yes"
        } else {
            "no"
        };
        let separator = if i == 0 { " " } else { ", " };
        write!(out, "{separator}{base:#x} {answer}")?;
    }
    writeln!(out)
}
