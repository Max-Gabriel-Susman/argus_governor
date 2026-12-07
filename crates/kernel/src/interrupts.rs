//! The interrupt controllers: both 8259s masked, the boot CPU's local APIC
//! on, and the I/O APIC routing the COM ports' IRQs.
//!
//! Vectors: ISA IRQ n arrives at 0x20 + n through the I/O APIC, the local
//! APIC timer at 0x40, the 8259s' spurious interrupts (if a masked one still
//! raises one) at 0xE7 and 0xEF, and the APIC's own spurious interrupt at
//! 0xFF. Any other vector reaches the IDT's default, which reports it as an
//! interrupt with no handler and ends the run.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use governor_platform::apic::{self, Access, LocalApic};
use governor_platform::devices::Devices;
use governor_platform::idt::{self, Frame};
use governor_platform::ioapic::{self, IoApic, Mmio};
use governor_platform::pic;

/// Where ISA IRQ 0 arrives; IRQ n at `ISA_BASE + n`.
pub const ISA_BASE: u8 = 0x20;
/// Where the 8259s' vectors move to before they're masked.
pub const PIC_BASE: u8 = 0xE0;
/// The local APIC timer's vector, for the time driver's wake-ups.
pub const TIMER_VECTOR: u8 = 0x40;

/// How the local APIC is reached, once [`init`] has run: 0 before, 1 for
/// x2APIC, otherwise the xAPIC page's address.
static ACCESS: AtomicU64 = AtomicU64::new(0);

/// What [`init`] set up, for the boot log.
pub struct Setup {
    pub x2apic: bool,
    pub apic_id: u32,
    pub apic_version: u8,
    /// The COM ports' IRQs, each once, COM1's first, with the GSI it
    /// arrives at, or None where no I/O APIC routes it.
    pub routes: [Option<(u8, Option<u32>)>; 4],
}

/// Why the interrupts couldn't be set up.
pub enum Problem {
    /// The boot CPU's APIC ID doesn't fit the I/O APIC's 8-bit destination,
    /// which only interrupt remapping widens.
    WideApicId(u32),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WideApicId(id) => write!(
                f,
                "APIC ID {id} is past the 255 an I/O APIC can address without interrupt remapping"
            ),
        }
    }
}

/// The local APIC, for code that runs after [`init`].
pub fn local_apic() -> LocalApic<Access> {
    let access = match ACCESS.load(Ordering::Acquire) {
        1 => Access::X2Apic,
        base => Access::XApic(base),
    };
    LocalApic::new(access, access == Access::X2Apic)
}

/// Masks interrupts, and says whether they were unmasked before, for
/// [`restore`].
pub fn mask() -> bool {
    let flags: u64;
    // SAFETY: reads RFLAGS, then masks interrupts; no memory is touched but
    // the stack, which PUSHFQ and POP balance. No `nomem`: what follows must
    // not be moved before the CLI.
    unsafe { asm!("pushfq", "pop {}", "cli", out(reg) flags, options(preserves_flags)) };
    flags & IF != 0
}

/// Unmasks interrupts again if [`mask`] found them unmasked.
pub fn restore(were_unmasked: bool) {
    if were_unmasked {
        // SAFETY: STI only unmasks interrupts, as they were before `mask`.
        // No `nomem`, as in `mask`.
        unsafe { asm!("sti", options(nostack)) };
    }
}

/// RFLAGS's interrupt flag.
const IF: u64 = 1 << 9;

/// Ends the interrupt being handled.
pub fn end_of_interrupt() {
    local_apic().end_of_interrupt();
}

/// Sets the controllers up, with interrupts masked in the CPU. `x2apic`
/// says whether to switch the APIC to x2APIC mode, which the CPU must have.
/// `com_irqs` are COM1's to COM4's ISA IRQs; COM1's is unmasked, and the
/// others wait, masked, for their drivers.
pub fn init(devices: &Devices, x2apic: bool, com_irqs: [u8; 4]) -> Result<Setup, Problem> {
    // SAFETY: a PC has the 8259s, and interrupts are masked.
    pic::remap_and_mask(&mut unsafe { pic::PortIo::new() }, PIC_BASE);
    for vector in pic::spurious_vectors(PIC_BASE) {
        idt::set_handler(vector, ignore);
    }
    idt::set_handler(apic::SPURIOUS_VECTOR, ignore);

    let access = if x2apic {
        // SAFETY: the caller checked CPUID, and nothing uses the xAPIC page.
        unsafe { apic::enable_x2apic() };
        Access::X2Apic
    } else {
        Access::XApic(devices.local_apic())
    };
    ACCESS.store(
        match access {
            Access::X2Apic => 1,
            Access::XApic(base) => base,
        },
        Ordering::Release,
    );
    let mut lapic = local_apic();
    lapic.enable();
    let apic_id = lapic.id();
    let destination = u8::try_from(apic_id).map_err(|_| Problem::WideApicId(apic_id))?;

    // Every input of every I/O APIC masked, then the COM IRQs routed to the
    // boot CPU, each once (COM3 and COM4 share one on the box).
    for io in devices.ioapics.iter().flatten() {
        // SAFETY: the MADT's address for this I/O APIC, mapped uncached by
        // the loader's tables, and only this code uses it.
        IoApic::new(unsafe { Mmio::new(io.address) }, io.gsi_base).mask_all();
    }
    let mut routes = [None; 4];
    for (n, irq) in com_irqs.into_iter().enumerate() {
        if com_irqs[..n].contains(&irq) {
            continue;
        }
        let (gsi, flags) = devices.isa_irq(irq);
        let entry = ioapic::redirection(ISA_BASE + irq, flags, destination, n != 0);
        let mut routed = None;
        for io in devices.ioapics.iter().flatten() {
            // SAFETY: as above.
            let mut ioapic = IoApic::new(unsafe { Mmio::new(io.address) }, io.gsi_base);
            if ioapic.routes(gsi) {
                ioapic.set(gsi, entry);
                routed = Some(gsi);
            }
        }
        routes[n] = Some((irq, routed));
    }
    Ok(Setup {
        x2apic,
        apic_id,
        apic_version: lapic.version(),
        routes,
    })
}

/// Routes ISA IRQ `irq` to the boot CPU at `ISA_BASE + irq`, unmasked, once
/// a driver is ready for it. Returns the GSI it arrives at, or None where no
/// I/O APIC routes it.
pub fn unmask(devices: &Devices, irq: u8) -> Option<u32> {
    // init() checked that the APIC ID fits in 8 bits.
    let destination = local_apic().id() as u8;
    let (gsi, flags) = devices.isa_irq(irq);
    let entry = ioapic::redirection(ISA_BASE + irq, flags, destination, false);
    let mut routed = None;
    for io in devices.ioapics.iter().flatten() {
        // SAFETY: as in init().
        let mut ioapic = IoApic::new(unsafe { Mmio::new(io.address) }, io.gsi_base);
        if ioapic.routes(gsi) {
            ioapic.set(gsi, entry);
            routed = Some(gsi);
        }
    }
    routed
}

/// For spurious interrupts, which take no EOI.
fn ignore(_frame: &Frame) {}
