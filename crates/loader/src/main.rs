//! governor_loader: the UEFI stage of the argus_governor edge node.
//!
//! Milestone 1: greet through the firmware, once on the UEFI console (ConOut)
//! and once on the serial port (the Serial I/O protocol).
//! Milestone 2: exit boot services, greet again by driving the COM1 UART
//! directly, and end the QEMU run through isa-debug-exit.
//! Milestone 3: hand COM1 to an Embassy task on a raw executor, which greets
//! once more before the run ends.
//! Before milestone 5: right after ExitBootServices, load our own GDT, TSS
//! and IDT, so a fault prints its vector, error code, RIP and CR2 on COM1.
//! Hardware inventory: before the Embassy task, print what CPUID, the memory
//! map, the ACPI tables, the legacy COM ports and a PCI scan say about the
//! machine, to compare QEMU with the box.
//!
//! With the `qemu` feature, as in `cargo run`, the run ends through QEMU's
//! isa-debug-exit device. Without it, as on the real box, the loader halts.

#![no_std]
#![no_main]

mod boot_info;
#[cfg(feature = "qemu")]
mod drill;
mod executor;
mod firmware_serial;
mod halt;
mod panic;
#[cfg(feature = "qemu")]
mod qemu;

use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};

use governor_platform::cpuid::{CpuInfo, ThisCpu};
use governor_platform::phys::IdentityMapped;
use governor_platform::serial::SerialWriter;
use governor_platform::serial::uart16550::{BAUD_115200, COM1_BASE, PortIo, Uart16550};
use governor_platform::{gdt, idt, inventory};
use governor_proto::BootInfo;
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

    // A fault drill, if the QEMU run asked for one.
    #[cfg(feature = "qemu")]
    if let Some(fault) = drill::requested("loader") {
        fault.raise();
    }

    // 5. The hardware inventory, for comparing QEMU with the box line by line.
    let info = BootInfo {
        rsdp,
        memory: boot_info::summarize(&memory_map),
    };
    // SAFETY: the firmware's page tables, still in use, map physical memory
    // one to one, and with boot services gone no firmware driver uses a PCI
    // device. The address width keeps reads inside what the CPU can address.
    let physical = unsafe { IdentityMapped::new(CpuInfo::new(ThisCpu).physical_address_bits()) };
    // SAFETY: QEMU's q35 and the box are both PCs, where each legacy COM port
    // address belongs to a 16550 or to nothing, and nothing else drives a PCI
    // device yet.
    let _ = unsafe { inventory::report(&mut SerialWriter(&mut com1), &info, &physical) };

    // 6. An Embassy task. COM1 moves into it, and the executor runs until the
    //    task says it has printed. unwrap() fails only if the task's pool,
    //    one slot by default, is already taken.
    executor::run(
        move |spawner| spawner.spawn(hello(com1).unwrap()),
        || HELLO_DONE.load(Ordering::Acquire),
    );

    // 7. Report success to QEMU, or halt on the real box.
    finish()
}

/// Ends a successful run under QEMU: the success code goes to isa-debug-exit,
/// and the run script turns it into exit status 0.
#[cfg(feature = "qemu")]
fn finish() -> ! {
    qemu::exit(qemu::ExitCode::Success);
    // Only reached without isa-debug-exit. Runtime services survive
    // ExitBootServices, so the firmware can still power the machine off.
    runtime::reset(uefi::runtime::ResetType::SHUTDOWN, Status::SUCCESS, None)
}

/// Ends a successful run on the real box, where nothing waits for a status:
/// the output stays on the serial console, and the CPU halts.
#[cfg(not(feature = "qemu"))]
fn finish() -> ! {
    halt::forever()
}

/// Set by `hello` once it has printed.
static HELLO_DONE: AtomicBool = AtomicBool::new(false);

#[embassy_executor::task]
async fn hello(mut com1: Uart16550<PortIo>) {
    let _ = writeln!(SerialWriter(&mut com1), "Hello from an Embassy task");
    HELLO_DONE.store(true, Ordering::Release);
}
