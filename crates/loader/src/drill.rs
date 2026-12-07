//! Fault drills, for the QEMU image only: CI asks for one through QEMU's
//! fw_cfg, and the loader raises that fault on purpose, so the test sees the
//! handler's line on COM1 and the fault's exit status.
//!
//! The file `opt/governor/fault` holds `<stage>:<fault>`. This module reads
//! the loader's stage; the stage names the image that raises the fault, so
//! one file serves the loader's drills and, later, the kernel's.

use core::arch::asm;

use governor_platform::fw_cfg::{FwCfg, PortIo};

/// The fw_cfg file that picks a drill.
const FILE: &str = "opt/governor/fault";

/// Which fault, if any, the run should raise in `stage`.
pub fn requested(stage: &str) -> Option<Drill> {
    // SAFETY: this module is only built with the `qemu` feature, so only
    // under QEMU, where ports 0x510 and 0x511 are fw_cfg; nothing else reads
    // fw_cfg after ExitBootServices.
    let mut cfg = FwCfg::probe(unsafe { PortIo::new() })?;
    let mut buf = [0u8; 32];
    let len = cfg.read_file(FILE, &mut buf)?.min(buf.len());
    let text = core::str::from_utf8(&buf[..len]).ok()?.trim_end();
    let (asked, name) = text.split_once(':')?;
    (asked == stage).then(|| Drill::from_name(name)).flatten()
}

/// The faults a drill can raise.
#[derive(Clone, Copy)]
pub enum Drill {
    /// An invalid opcode (#UD), from UD2.
    InvalidOpcode,
    /// A general protection fault (#GP), from a read of a non-canonical
    /// address.
    GeneralProtection,
    /// A breakpoint (#BP), from INT3.
    Breakpoint,
    /// A page fault (#PF), from a read of page 0, which our tables leave
    /// out.
    PageFault,
    /// A double fault (#DF), from running off the end of our stack: the
    /// push into the guard page faults, and so does delivering that page
    /// fault on the same stack, so the CPU raises a double fault, whose
    /// handler has a stack of its own.
    DoubleFault,
}

impl Drill {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "ud" => Some(Self::InvalidOpcode),
            "gp" => Some(Self::GeneralProtection),
            "bp" => Some(Self::Breakpoint),
            "pf" => Some(Self::PageFault),
            "df" => Some(Self::DoubleFault),
            _ => None,
        }
    }

    /// Whether the fault needs the loader's own page tables and stack.
    pub fn needs_our_tables(self) -> bool {
        matches!(self, Self::PageFault | Self::DoubleFault)
    }

    /// Raises the fault. The handler reports it and ends the run, so this
    /// never comes back.
    pub fn raise(self) -> ! {
        // SAFETY: each instruction faults by design, into our own IDT, whose
        // handler doesn't return to it.
        unsafe {
            match self {
                Self::InvalidOpcode => asm!("ud2", options(nomem, nostack)),
                Self::GeneralProtection => asm!(
                    "mov {0}, qword ptr [{0}]",
                    inout(reg) 0x8000_0000_0000_0000u64 => _,
                    options(readonly, nostack),
                ),
                Self::Breakpoint => asm!("int3", options(nomem, nostack)),
                Self::PageFault => asm!(
                    "mov {0}, qword ptr [{0}]",
                    inout(reg) 0u64 => _,
                    options(readonly, nostack),
                ),
                Self::DoubleFault => overflow(0),
            }
        }
        unreachable!("the fault handler returned")
    }
}

/// Calls itself with a frame big enough that the stack runs out quickly.
/// black_box keeps the compiler from turning the recursion into a loop.
#[allow(unconditional_recursion)]
fn overflow(depth: u64) -> ! {
    let frame = core::hint::black_box([depth; 64]);
    overflow(core::hint::black_box(frame[0] + 1))
}
