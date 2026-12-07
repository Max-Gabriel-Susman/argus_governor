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

/// The fw_cfg file that asks the QEMU image's node to hang on purpose, so
/// the watchdog drill (`scripts/watchdog-check.sh`) sees the watchdog reset
/// it. A hardware image takes the same words from GOVERNOR_STALL when it's
/// built, for the same check on the box.
pub const STALL_FILE: &str = "opt/governor/stall";

/// A hang the node puts on itself, some seconds after it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall {
    /// Seconds after the tasks start.
    pub after_s: u32,
    /// How it hangs.
    pub how: Hang,
}

/// The two ways a node hangs that the watchdog has to catch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hang {
    /// A task that never yields: the timer's interrupt and the control step
    /// still run, but no other task does.
    Tasks,
    /// A loop with interrupts masked: nothing runs, the control step
    /// included.
    Masked,
}

/// Words that aren't `tasks:<s>` or `masked:<s>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadStall;

impl core::fmt::Display for BadStall {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("a stall is tasks:<s> or masked:<s>")
    }
}

/// The stall `opt/governor/stall` asks for, if any: `tasks:<s>` or
/// `masked:<s>`. Anything else is an error, so a typo in a test can't
/// quietly run without its hang.
pub fn stall_requested<R: Registers>(registers: R) -> Result<Option<Stall>, BadStall> {
    let Some(mut cfg) = FwCfg::probe(registers) else {
        return Ok(None);
    };
    let mut buf = [0u8; 32];
    let Some(len) = cfg.read_file(STALL_FILE, &mut buf) else {
        return Ok(None);
    };
    let text = buf.get(..len).ok_or(BadStall)?;
    Stall::parse(core::str::from_utf8(text).map_err(|_| BadStall)?).map(Some)
}

impl Stall {
    /// The stall `text` asks for: `tasks:<s>` or `masked:<s>`.
    pub fn parse(text: &str) -> Result<Stall, BadStall> {
        let (how, after) = text.trim_end().split_once(':').ok_or(BadStall)?;
        let how = match how {
            "tasks" => Hang::Tasks,
            "masked" => Hang::Masked,
            _ => return Err(BadStall),
        };
        let after_s = after.parse().map_err(|_| BadStall)?;
        Ok(Stall { after_s, how })
    }
}

impl core::fmt::Display for Stall {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let how = match self.how {
            Hang::Tasks => "a task that never yields",
            Hang::Masked => "a loop with interrupts masked",
        };
        write!(f, "{how}, {} s after the tasks start", self.after_s)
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
    fn a_stall_names_its_hang_and_when() {
        assert_eq!(
            Stall::parse("tasks:12\n"),
            Ok(Stall {
                after_s: 12,
                how: Hang::Tasks
            })
        );
        assert_eq!(
            Stall::parse("masked:0"),
            Ok(Stall {
                after_s: 0,
                how: Hang::Masked
            })
        );
        for text in [
            "",
            "tasks",
            "tasks:",
            "spin:3",
            "masked:-1",
            "tasks:3s",
            ":3",
        ] {
            assert_eq!(Stall::parse(text), Err(BadStall), "{text:?}");
        }
    }

    #[test]
    fn anything_else_asks_for_nothing() {
        for text in ["", "loader", "loader:", "loader:xx", ":pf", "loader:pf:pf"] {
            assert!(parse(text, "loader").is_none(), "{text:?}");
        }
    }
}
