//! What a fault prints, and what happens after.
//!
//! A CPU exception, or an interrupt nothing registered for, ends the run:
//! one line on COM1 with the vector, its name, the error code, RIP and CR2,
//! then whatever the image registered with [`on_fault`]. A QEMU build ends
//! the run with its own exit code, so CI sees a fault as a fault; the
//! hardware image halts. The line comes from [`describe`], which is plain
//! formatting and checked on the host.
//!
//! COM1 is programmed afresh here, as the panic handler does: whatever was
//! using it won't run again.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::idt::Frame;

/// The exceptions' mnemonics and names, from the Intel SDM, volume 3A,
/// table 6-1, for vectors 0 to 31. Reserved vectors have none.
const EXCEPTIONS: [(&str, &str); 32] = [
    ("DE", "divide error"),
    ("DB", "debug"),
    ("NMI", "non-maskable interrupt"),
    ("BP", "breakpoint"),
    ("OF", "overflow"),
    ("BR", "bound range exceeded"),
    ("UD", "invalid opcode"),
    ("NM", "device not available"),
    ("DF", "double fault"),
    ("", "coprocessor segment overrun"),
    ("TS", "invalid TSS"),
    ("NP", "segment not present"),
    ("SS", "stack-segment fault"),
    ("GP", "general protection"),
    ("PF", "page fault"),
    ("", "reserved"),
    ("MF", "x87 floating-point error"),
    ("AC", "alignment check"),
    ("MC", "machine check"),
    ("XM", "SIMD floating-point exception"),
    ("VE", "virtualization exception"),
    ("CP", "control protection"),
    ("", "reserved"),
    ("", "reserved"),
    ("", "reserved"),
    ("", "reserved"),
    ("", "reserved"),
    ("", "reserved"),
    ("HV", "hypervisor injection"),
    ("VC", "VMM communication"),
    ("SX", "security exception"),
    ("", "reserved"),
];

/// The fault's line, for `vector` with the frame's error code and RIP and
/// the CPU's CR2 (the address a page fault couldn't reach; stale for any
/// other vector, but printed anyway, as it costs nothing and sometimes
/// tells).
///
/// ```text
/// fault: vector 14 (#PF, page fault), error code 0x2, rip 0x6e2a1c, cr2 0x0
/// fault: vector 77 (an interrupt with no handler), error code 0x0, rip ..., cr2 ...
/// ```
pub fn describe(out: &mut impl Write, frame: &Frame, cr2: u64) -> fmt::Result {
    let vector = frame.vector;
    write!(out, "fault: vector {vector} (")?;
    match usize::try_from(vector).ok().and_then(|v| EXCEPTIONS.get(v)) {
        Some(("", name)) => write!(out, "{name}")?,
        Some((mnemonic, name)) => write!(out, "#{mnemonic}, {name}")?,
        None => write!(out, "an interrupt with no handler")?,
    }
    write!(
        out,
        "), error code {:#x}, rip {:#x}, cr2 {:#x}",
        frame.error_code, frame.rip, cr2
    )?;
    // A page fault's error code says why (SDM 3A, figure 4-12).
    if vector == 14 {
        let code = frame.error_code;
        let what = if code & 1 == 0 {
            "not present"
        } else {
            "protection"
        };
        let access = if code & 0x10 != 0 {
            "fetch"
        } else if code & 2 != 0 {
            "write"
        } else {
            "read"
        };
        write!(out, " ({access}, {what})")?;
    }
    Ok(())
}

/// What runs after the line: a function that doesn't return, as usize, or 0
/// for the default, halting.
static ON_FAULT: AtomicUsize = AtomicUsize::new(0);

/// Sets what a fault does after printing its line. The QEMU build ends the
/// run with a fault code; the hardware image keeps the default, halting.
pub fn on_fault(end: fn() -> !) {
    ON_FAULT.store(end as usize, Ordering::Release);
}

/// The function [`on_fault`] set, if any.
fn end_hook() -> Option<fn() -> !> {
    let raw = ON_FAULT.load(Ordering::Acquire);
    if raw == 0 {
        None
    } else {
        // SAFETY: only `on_fault` stores a non-zero value, a `fn() -> !`
        // cast to usize.
        Some(unsafe { core::mem::transmute::<usize, fn() -> !>(raw) })
    }
}

/// Prints the fault's line on COM1 and ends the run.
#[cfg(not(test))]
pub fn report(frame: &Frame) -> ! {
    use crate::serial::SerialWriter;
    use crate::serial::uart16550::{BAUD_115200, COM1_BASE, PortIo, Uart16550};

    let cr2: u64;
    // SAFETY: reading CR2 has no side effects.
    unsafe {
        core::arch::asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags))
    };
    // SAFETY: nothing that was using COM1 runs again after a fault.
    let regs = unsafe { PortIo::new(COM1_BASE) };
    let mut com1 = Uart16550::new(regs, BAUD_115200);
    let mut out = SerialWriter(&mut com1);
    let _ = out.write_str("\n");
    let _ = describe(&mut out, frame, cr2);
    let _ = out.write_str("\n");
    match end_hook() {
        Some(end) => end(),
        None => halt(),
    }
}

/// The host's stand-in: the tests can't print on COM1, so a fault that gets
/// this far panics with its line.
#[cfg(test)]
pub fn report(frame: &Frame) -> ! {
    let mut line = String::new();
    let _ = describe(&mut line, frame, 0);
    let _ = end_hook();
    panic!("{line}")
}

/// Stops this CPU for good, with interrupts masked. HLT sits in a loop
/// because a non-maskable interrupt can still wake the CPU.
#[cfg(not(test))]
pub fn halt() -> ! {
    loop {
        // SAFETY: CLI and HLT touch no memory, and nothing runs after this.
        unsafe { core::arch::asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::idt;

    fn line(vector: u64, error_code: u64, rip: u64, cr2: u64) -> String {
        let frame = Frame {
            vector,
            error_code,
            rip,
            ..Frame::default()
        };
        let mut out = String::new();
        describe(&mut out, &frame, cr2).unwrap();
        out
    }

    #[test]
    fn an_invalid_opcode_reads_plainly() {
        assert_eq!(
            line(6, 0, 0x6e_2a1c, 0),
            "fault: vector 6 (#UD, invalid opcode), error code 0x0, rip 0x6e2a1c, cr2 0x0"
        );
    }

    #[test]
    fn a_page_fault_says_what_it_tried() {
        assert_eq!(
            line(14, 0x2, 0x1000, 0xdead_0000),
            "fault: vector 14 (#PF, page fault), error code 0x2, rip 0x1000, cr2 0xdead0000 (write, not present)"
        );
        assert!(line(14, 0x0, 0, 0).ends_with("(read, not present)"));
        assert!(line(14, 0x1, 0, 0).ends_with("(read, protection)"));
        assert!(line(14, 0x11, 0, 0).ends_with("(fetch, protection)"));
    }

    #[test]
    fn a_double_fault_and_a_general_protection_fault_have_their_names() {
        assert!(
            line(8, 0, 0, 0).starts_with("fault: vector 8 (#DF, double fault), error code 0x0")
        );
        assert!(
            line(13, 0x18, 0, 0)
                .starts_with("fault: vector 13 (#GP, general protection), error code 0x18")
        );
    }

    #[test]
    fn reserved_vectors_have_no_mnemonic() {
        assert!(line(15, 0, 0, 0).starts_with("fault: vector 15 (reserved)"));
        assert!(line(9, 0, 0, 0).starts_with("fault: vector 9 (coprocessor segment overrun)"));
    }

    #[test]
    fn an_unexpected_interrupt_is_named_as_one() {
        assert!(line(77, 0, 0, 0).starts_with("fault: vector 77 (an interrupt with no handler)"));
    }

    #[test]
    #[should_panic(expected = "fault: vector 99 (an interrupt with no handler)")]
    fn a_vector_with_no_handler_is_a_fault() {
        let frame = Frame {
            vector: 99,
            ..Frame::default()
        };
        idt::handle(&frame);
    }

    #[test]
    fn every_vector_below_32_has_a_name() {
        for vector in 0..32 {
            assert!(
                !line(vector, 0, 0, 0).contains("no handler"),
                "vector {vector}"
            );
        }
    }
}
