//! Fault drills, for QEMU images only: CI asks for one through QEMU's
//! fw_cfg, and the loader or the kernel raises that fault on purpose, so the
//! test sees the handler's line on COM1 and the fault's exit status.
//!
//! The file `opt/governor/fault` holds `<stage>:<fault>`. The stage names
//! the program that raises the fault, `loader` or `kernel`, so one file
//! serves both. Only the binaries' `qemu` builds call [`requested`].

use core::arch::asm;

use crate::fw_cfg::{FwCfg, Registers};

/// The fw_cfg file that picks a drill.
pub const FILE: &str = "opt/governor/fault";

/// Which fault, if any, the run asks `stage` to raise.
pub fn requested<R: Registers>(registers: R, stage: &str) -> Option<Drill> {
    let mut cfg = FwCfg::probe(registers)?;
    let mut buf = [0u8; 32];
    let len = cfg.read_file(FILE, &mut buf)?.min(buf.len());
    parse(core::str::from_utf8(&buf[..len]).ok()?, stage)
}

/// The drill `text` asks of `stage`.
fn parse(text: &str, stage: &str) -> Option<Drill> {
    let (asked, name) = text.trim_end().split_once(':')?;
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

    /// Whether the fault needs our own page tables and stack: page 0
    /// unmapped, and a guard page under the stack.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drill_is_for_its_own_stage_only() {
        assert!(matches!(
            parse("loader:pf", "loader"),
            Some(Drill::PageFault)
        ));
        assert!(parse("loader:pf", "kernel").is_none());
        assert!(matches!(
            parse("kernel:df\n", "kernel"),
            Some(Drill::DoubleFault)
        ));
    }

    #[test]
    fn anything_else_asks_for_nothing() {
        for text in ["", "loader", "loader:", "loader:xx", ":pf", "loader:pf:pf"] {
            assert!(parse(text, "loader").is_none(), "{text:?}");
        }
    }
}
