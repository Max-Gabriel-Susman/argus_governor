//! governor_loader: the UEFI stage of the argus_governor edge node.
//!
//! Milestone 1: greet through the firmware, once on the UEFI console (ConOut)
//! and once on the serial port (the Serial I/O protocol).
//! Milestone 2: exit boot services and greet again by driving the COM1 UART
//! directly.
//! Before milestone 5: right after ExitBootServices, load our own GDT, TSS
//! and IDT, so a fault prints its vector, error code, RIP and CR2 on COM1;
//! then page tables and a stack of our own, built from the memory map. The
//! kernel rides inside the loader's image, and the loader copies it into
//! loader-code pages and relocates it before ExitBootServices.
//! Hardware inventory: print what CPUID, the memory map, the ACPI tables,
//! the legacy COM ports and a PCI scan say about the machine, to compare
//! QEMU with the box.
//! Milestone 6: the kernel is the first of the boot medium's two slots, then
//! the one built into the loader, signed by the node release key and at or
//! above the security floor (docs/signed-boot.md). A slot the updater
//! hasn't confirmed boots on trial, with the watchdog armed for it.
//! Secure Boot: the loader prints whether the firmware checked its own
//! signature (docs/secure-boot.md).
//! The TPM: the loader measures the kernel into PCR 12 and has the TPM
//! quote PCRs 7 and 12 over the gateway's nonce, for the gateway to check
//! (docs/attestation.md).
//! Then hand over to the kernel, which runs the Embassy executor (milestone
//! 3's task moved there) and ends the run.
//!
//! With the `qemu` feature, as in `cargo run`, a fault drill can be asked
//! for through fw_cfg, and a fault ends the run through QEMU's isa-debug-exit
//! device. Without it, as on the real box, a fault halts.

#![no_std]
#![no_main]

mod boot_info;
mod firmware_serial;
mod floor;
mod halt;
mod kernel;
mod medium;
mod memory;
mod panic;
#[cfg(feature = "qemu")]
mod qemu;
mod secure_boot;
mod tpm;
mod watchdog;

use core::arch::asm;
use core::fmt::Write;

use governor_boot::choice::{Slot, Source};
use governor_platform::cpuid::{self, CpuInfo, ThisCpu};
use governor_platform::devices::Devices;
use governor_platform::phys::IdentityMapped;
use governor_platform::serial::SerialWriter;
use governor_platform::serial::uart16550::{BAUD_115200, COM1_BASE, PortIo, Uart16550};
use governor_platform::{gdt, idt, inventory, paging};
use governor_proto::{
    Attestation, BootInfo, HANDOFF_MAGIC, HANDOFF_VERSION, Handoff, MemoryRegion, MemorySummary,
    boot_source,
};
use uefi::prelude::*;

use crate::firmware_serial::FirmwareSerial;

const GREETING: &str = "Hello, Atom! (UEFI)";

#[entry]
fn main() -> Status {
    // 1. The UEFI console. OVMF mirrors ConOut onto COM1, so this line also
    //    reaches the terminal, wrapped in the firmware's terminal escapes.
    uefi::println!("{GREETING}");

    // 2. The serial port, through the firmware's Serial I/O protocol. The
    //    protocol is closed at the end of the Ok arm, while boot services
    //    still exist to close it.
    match FirmwareSerial::open() {
        Ok(mut port) => {
            // SerialWriter never fails, so there is no error to handle.
            let _ = writeln!(SerialWriter(&mut port), "{GREETING}");
        }
        Err(err) => uefi::println!("no serial port: {err}"),
    }

    // 3. Leave the firmware. Where the ACPI tables start is in the UEFI
    //    configuration table, read first, while boot services still run. The
    //    memory map comes back from ExitBootServices.
    let rsdp = boot_info::find_rsdp();
    // The pages the loader keeps, as loader data: the page-table pool, the
    // new stack and the copy of the memory map.
    let reserved = match memory::reserve() {
        Ok(reserved) => reserved,
        Err(err) => panic!("couldn't allocate the loader's pages: {err}"),
    };
    // Whether the firmware checked this image, for the boot chain's lines.
    let secure_boot = secure_boot::read();
    // The kernel: the first of the medium's slots, then the one built into
    // the loader, that the node release key signed and that is at or above
    // the security floor (docs/signed-boot.md). Copied into loader code and
    // relocated for where it landed.
    let (floor, found) = match floor::read() {
        Ok(read) => read,
        Err(status) => panic!(
            "the security floor's variable holds something else ({status:?}), so nothing boots until it is cleared (docs/signed-boot.md)"
        ),
    };
    let mut medium = medium::open();
    let (chosen, report) = kernel::choose(&mut medium, floor);
    // The gateway's nonce for this start's quote (docs/attestation.md).
    let mut nonce = [0_u8; 72];
    let nonce = medium
        .read_small(tpm::NONCE_PATH, &mut nonce)
        .and_then(|n| tpm::nonce(&nonce[..n]));
    // The protocols close here, while boot services still exist to close
    // them.
    drop(medium);
    let Some(chosen) = chosen else {
        panic!(
            "{}\n{}",
            kernel::Problem::NoneBoots,
            report.lines(floor, found, floor)
        );
    };
    let kernel = match chosen.load() {
        Ok(kernel) => kernel,
        Err(problem) => panic!("{problem}"),
    };
    // The floor rises only when a confirmed slot boots, and before
    // ExitBootServices: the variable has no runtime access.
    let raised = chosen.floor_after(floor);
    let floor_now = if raised > floor {
        match floor::raise(raised) {
            Ok(()) => raised,
            Err(status) => panic!("couldn't raise the security floor to {raised}: {status:?}"),
        }
    } else {
        floor
    };
    // The kernel's measurement into PCR 12, and the TPM's quote of it, while
    // the firmware's TCG2 protocol is still there.
    let attestation = tpm::attest(chosen.elf(), nonce);

    // SAFETY: no protocol is open, nothing allocates, and nothing below uses
    // boot services. In particular, no more uefi::println!.
    let memory_map = unsafe { boot::exit_boot_services(None) };

    // The IDT still points at firmware handlers, in memory that is now ours.
    // EDK2-based firmware masks interrupts in ExitBootServices already; this
    // makes it explicit.
    //
    // SAFETY: clearing IF only blocks maskable interrupts.
    unsafe { asm!("cli", options(nomem, nostack)) };

    // Our own GDT, TSS and IDT, in the loader's image, before anything can
    // fault. From here a fault prints its line on COM1 and ends the run: in
    // the QEMU image with the fault's own exit code, on the box by halting.
    //
    // SAFETY: once, on the boot CPU, with interrupts masked, the GDT first.
    unsafe {
        gdt::load();
        idt::load();
    }
    #[cfg(feature = "qemu")]
    governor_platform::fault::on_fault(qemu::fault_exit);

    // 4. COM1, driven directly: a 16550 at I/O port 0x3F8, 115200 8N1.
    //    Uart16550::new programs every register it relies on, so the state the
    //    firmware's serial console redirection left behind doesn't matter.
    //
    // SAFETY: the firmware's serial driver stopped with boot services. The
    // only other user of COM1 is the panic handler, which takes it over only
    // when this code can no longer run.
    let regs = unsafe { PortIo::new(COM1_BASE) };
    let mut com1 = Uart16550::new(regs, BAUD_115200);
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Hello from bare metal: boot services exited"
    );
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Our own GDT, TSS and IDT are loaded, with double faults on their own stack"
    );

    // A fault drill on the firmware's tables, if the QEMU run asked for
    // one; the page and stack faults wait for ours.
    #[cfg(feature = "qemu")]
    if let Some(fault) = qemu::drill().filter(|f| !f.needs_our_tables()) {
        fault.raise();
    }

    // 5. Page tables and a stack of our own, so nothing depends on the
    //    firmware's, which sit in memory the map now calls free. Built from
    //    the memory map and the devices the ACPI tables and the PCI scan
    //    name, read under the firmware's identity map.
    let count = boot_info::copy_map(&memory_map, reserved.map);
    let regions: &'static [MemoryRegion] = &reserved.map[..count];
    let cpu = CpuInfo::new(ThisCpu);
    // SAFETY: the firmware's page tables, still in use, map physical memory
    // one to one, and with boot services gone no firmware driver uses a PCI
    // device. The address width keeps reads inside what the CPU can address.
    let physical = unsafe { IdentityMapped::new(cpu.physical_address_bits()) };
    let devices = Devices::discover(&physical, rsdp);
    let nx = cpu.has(&cpuid::NX);
    let mut layout = memory::MemoryLayout::new();
    let built = memory::layout(
        regions,
        &kernel,
        &devices,
        &physical,
        reserved.guard,
        &mut layout,
    )
    .and_then(|device_ranges| memory::build(&layout, reserved.pool, nx, device_ranges));
    let built = match built {
        Ok(built) => built,
        Err(problem) => panic!("no page tables of our own: {problem}"),
    };
    // SAFETY: the tables map, one to one as now, all RAM the map lists, so
    // the running code, the firmware's stack, the loader's statics (the GDT,
    // IDT and TSS among them) and the new stack; NX only if the CPU has it.
    unsafe { paging::activate(built.root, nx) };
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Our own page tables are loaded: {} ranges, {} of them devices (uncached), in {} tables at {:#x}; {}",
        built.ranges,
        built.devices,
        built.tables,
        built.root,
        if nx {
            "only code is executable"
        } else {
            "no NX on this CPU"
        },
    );

    let _ = writeln!(SerialWriter(&mut com1), "Secure Boot is {secure_boot}");
    let _ = write!(
        SerialWriter(&mut com1),
        "{}",
        report.lines(floor, found, floor_now)
    );
    let _ = writeln!(
        SerialWriter(&mut com1),
        "The kernel's signature holds: {}, version {}, security version {}, by the node release key",
        chosen.source,
        chosen.manifest.version(),
        chosen.manifest.security_version,
    );
    let _ = writeln!(
        SerialWriter(&mut com1),
        "The kernel is loaded: {} KiB at {:#x}, {} relocations applied, entry at {:#x}",
        (kernel.end - kernel.start) / 1024,
        kernel.start,
        kernel.loaded.relocations,
        kernel.loaded.entry,
    );
    let _ = write!(SerialWriter(&mut com1), "{}", tpm::Lines(&attestation));
    // A kernel on trial gets the watchdog armed for it, through our own
    // tables, which map the WDAT's memory registers (Devices::ranges).
    if chosen.on_trial() {
        let trial = watchdog::arm(&devices);
        let _ = writeln!(SerialWriter(&mut com1), "{trial}");
    }

    let state = State {
        com1,
        info: BootInfo {
            rsdp,
            memory: MemorySummary::of(regions),
        },
        stack: (reserved.guard + 4096, reserved.stack_top),
        regions,
        kernel: (kernel.start, kernel.end, kernel.loaded.entry),
        tables: (built.root, nx),
        record: Record {
            boot_source: match chosen.source {
                Source::BuiltIn => boot_source::BUILT_IN,
                Source::Slot(Slot::A) => boot_source::SLOT_A,
                Source::Slot(Slot::B) => boot_source::SLOT_B,
            },
            fallback: chosen.fallback.into(),
            kernel_version: chosen.manifest.version_bytes(),
            security_version: chosen.manifest.security_version,
            floor: floor_now,
        },
        attestation,
    };
    // SAFETY: the stack is loader data, mapped by the new tables, 16-byte
    // aligned at its top, and nothing else uses it. `state` stays where it
    // is, on the firmware's stack, which stays mapped and untouched: nothing
    // returns to it, and nothing hands boot-services memory out.
    unsafe {
        paging::switch_stack(
            reserved.stack_top,
            on_our_stack,
            &state as *const State as usize,
        )
    }
}

/// What the loader carries onto its own stack.
struct State {
    com1: Uart16550<PortIo>,
    info: BootInfo,
    /// The stack's lowest and one-past-highest addresses.
    stack: (u64, u64),
    /// The copy of the memory map, in loader data.
    regions: &'static [MemoryRegion],
    /// The kernel's pages and its entry point.
    kernel: (u64, u64, u64),
    /// The page tables' root, and whether they use NX.
    tables: (u64, bool),
    record: Record,
    attestation: Attestation,
}

/// Which kernel boots and why, for the Handoff.
struct Record {
    boot_source: u32,
    fallback: u32,
    kernel_version: [u8; 32],
    security_version: u32,
    floor: u32,
}

/// The rest of the loader, on its own stack and page tables.
extern "sysv64" fn on_our_stack(state: usize) -> ! {
    // SAFETY: `state` points at the State that main left on the firmware's
    // stack, still mapped and untouched; it's moved out once, here.
    let State {
        mut com1,
        info,
        stack,
        regions,
        kernel,
        tables,
        record,
        attestation,
    } = unsafe { core::ptr::read(state as *const State) };
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Running on our own stack: {} KiB at {:#x}, with an unmapped guard page below it",
        (stack.1 - stack.0) / 1024,
        stack.0,
    );

    // A fault drill that needs our own tables or stack, if the QEMU run
    // asked for one.
    #[cfg(feature = "qemu")]
    if let Some(fault) = qemu::drill() {
        fault.raise();
    }

    // 6. The hardware inventory, for comparing QEMU with the box line by
    //    line, now read through our own page tables.
    let cpu = CpuInfo::new(ThisCpu);
    // SAFETY: our tables map RAM and the devices one to one, and no firmware
    // driver uses a PCI device. A read of something they leave out, such as
    // reserved memory, faults with a line on COM1.
    let physical = unsafe { IdentityMapped::new(cpu.physical_address_bits()) };
    // SAFETY: QEMU's q35 and the box are both PCs, where each legacy COM port
    // address belongs to a 16550 or to nothing, and nothing else drives a PCI
    // device yet.
    let _ = unsafe { inventory::report(&mut SerialWriter(&mut com1), &info, &physical) };

    // 7. Hand over to the kernel (step 4.3), on this stack and these page
    //    tables, with what it needs to know in a Handoff. The kernel copies
    //    the Handoff before anything else, so it can live in this frame,
    //    which nothing returns to.
    let handoff = Handoff {
        magic: HANDOFF_MAGIC,
        version: HANDOFF_VERSION,
        size: size_of::<Handoff>() as u32,
        rsdp: info.rsdp.unwrap_or(0),
        regions: regions.as_ptr() as u64,
        region_count: regions.len() as u64,
        kernel_start: kernel.0,
        kernel_end: kernel.1,
        stack_start: stack.0,
        stack_end: stack.1,
        page_tables: tables.0,
        nx: tables.1.into(),
        boot_source: record.boot_source,
        fallback: record.fallback,
        kernel_version: record.kernel_version,
        security_version: record.security_version,
        floor: record.floor,
        attestation,
    };
    let _ = writeln!(
        SerialWriter(&mut com1),
        "Handing over to the kernel at {:#x}",
        kernel.2
    );
    // SAFETY: the entry point is the kernel's _start, relocated for where
    // it was loaded, in pages our tables map executable. It takes a pointer
    // to a Handoff in the System V convention and never returns.
    let enter: extern "sysv64" fn(*const Handoff) -> ! = unsafe { core::mem::transmute(kernel.2) };
    enter(&handoff)
}
