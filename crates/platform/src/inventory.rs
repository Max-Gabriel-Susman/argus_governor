//! The hardware inventory: what the machine says about itself, printed one
//! subject per line, so a boot on the box can be compared line by line with
//! one in QEMU.

use core::fmt::{self, Write};

use governor_proto::{BootInfo, MemorySummary};

use crate::cpuid::{self, CpuInfo, Cpuid, FEATURES, ThisCpu};
use crate::serial::uart16550::{self, LEGACY_COM_BASES};

const MIB: u64 = 1 << 20;

/// Writes the inventory to `out`.
///
/// # Safety
///
/// Must run on a PC, where each legacy COM port address belongs to a 16550 or
/// to nothing, because this tests their scratch registers. A UART in use, such
/// as the one behind `out`, isn't disturbed: see [`uart16550::responds`].
pub unsafe fn report(out: &mut impl Write, info: &BootInfo) -> fmt::Result {
    writeln!(out, "inventory:")?;
    cpu(out, &CpuInfo::new(ThisCpu))?;
    memory(out, &info.memory)?;
    match info.rsdp {
        Some(address) => writeln!(out, "  acpi: RSDP at {address:#x}")?,
        None => writeln!(out, "  acpi: the firmware gave no RSDP")?,
    }
    // SAFETY: the caller's guarantee, passed on.
    unsafe { com_ports(out) }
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
