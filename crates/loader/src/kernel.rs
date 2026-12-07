//! The kernel: chosen, checked, copied and relocated (step 4.2 and
//! milestone 6).
//!
//! The kernel built into the loader rides in its image: the build script
//! copies the kernel's ELF into OUT_DIR, and `include_bytes!` puts it in the
//! loader, with its detached signature and the node release key's public
//! half. A boot medium can also carry two slots of kernels
//! (docs/signed-boot.md). The loader tries the slot `governor/try` names,
//! then the other one, then the built-in kernel, and takes the first whose
//! signature the node release key made and whose security version is at or
//! above the floor. Before ExitBootServices it copies that kernel into pages
//! allocated as loader code, at whatever address the firmware gives, and
//! applies its relocations there.

use core::ptr::NonNull;

use governor_boot::choice::{self, Checked, Outcome, Slot, Source, Try, Verdict};
use governor_boot::signature::{self, Manifest};
use governor_platform::elf::{Elf, ElfError, Loaded};
use governor_platform::paging::PAGE;
use uefi::boot::{self, AllocateType, MemoryType};

use crate::floor::Found;
use crate::medium::{Description, Medium};

/// The kernel's ELF, as the build script left it: empty when the loader was
/// built without `cargo xtask`.
static ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernel.elf"));

/// Its detached signature.
static SIGNATURE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernel.sig"));

/// The node release key's public half: the only key whose kernels this
/// loader runs.
static NODE_KEY: [u8; 32] = *include_bytes!(concat!(env!("OUT_DIR"), "/node-release.key"));

/// The loaded kernel.
pub struct Kernel {
    /// Its pages: loader code in the memory map.
    pub start: u64,
    pub end: u64,
    pub loaded: Loaded,
    elf: Elf<'static>,
}

/// The kernel the loader picked, before it's loaded.
pub struct Chosen {
    pub source: Source,
    pub manifest: Manifest,
    pub confirmed: bool,
    /// Not the first kernel tried.
    pub fallback: bool,
    elf: &'static [u8],
}

/// What the loader looked at, for the lines it prints after
/// ExitBootServices, when the firmware's console is gone.
pub struct Report {
    pub medium: Description,
    pub tried: Try,
    /// Each candidate looked at, in order, and what came of it.
    pub verdicts: [Option<(Source, Verdict, bool)>; 3],
}

/// The report as lines for COM1: what the loader read, each candidate's
/// verdict, and the floor.
pub struct Lines<'a> {
    report: &'a Report,
    floor: u32,
    found: Found,
    /// The floor after this boot.
    now: u32,
}

impl Report {
    pub fn lines(&self, floor: u32, found: Found, now: u32) -> Lines<'_> {
        Lines {
            report: self,
            floor,
            found,
            now,
        }
    }
}

impl core::fmt::Display for Lines<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.found {
            Found::Absent => write!(f, "The security floor: 0, as no floor was ever set")?,
            Found::At(n) => write!(f, "The security floor: {n}")?,
            Found::Untrusted => write!(
                f,
                "The security floor: 0, as the variable had runtime access and was deleted"
            )?,
        }
        if self.now > self.floor {
            writeln!(f, ", raised to {} by this boot", self.now)?;
        } else {
            writeln!(f)?;
        }
        write!(f, "Kernel slots: from {}; ", self.report.medium)?;
        match self.report.tried {
            Try::Absent => writeln!(f, "no try file, so only the built-in kernel")?,
            Try::Slot(slot) => writeln!(f, "the try file names slot {}", slot.name())?,
            Try::Unreadable => writeln!(f, "the try file names no slot, so slot a first")?,
        }
        for (source, verdict, confirmed) in self.report.verdicts.iter().flatten() {
            writeln!(
                f,
                "  {source}: {verdict}{}",
                if *confirmed { " (confirmed)" } else { "" }
            )?;
        }
        Ok(())
    }
}

/// Why the kernel couldn't be loaded.
pub enum Problem {
    /// No candidate passed: the report says why for each.
    NoneBoots,
    Elf(ElfError),
    Pages(uefi::Error),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoneBoots => write!(
                f,
                "no kernel is signed by the node release key and at or above the security floor"
            ),
            Self::Elf(e) => write!(f, "the chosen kernel: {e}"),
            Self::Pages(e) => write!(f, "no pages for the kernel: {e}"),
        }
    }
}

impl From<ElfError> for Problem {
    fn from(e: ElfError) -> Self {
        Self::Elf(e)
    }
}

/// The files of one slot on the medium.
fn paths(slot: Slot) -> (&'static str, &'static str, &'static str) {
    match slot {
        Slot::A => (
            "governor/a/kernel.elf",
            "governor/a/kernel.sig",
            "governor/a/confirmed",
        ),
        Slot::B => (
            "governor/b/kernel.elf",
            "governor/b/kernel.sig",
            "governor/b/confirmed",
        ),
    }
}

/// Reads one candidate from the medium, or from the loader's own image,
/// and checks its signature.
fn check(medium: &mut Medium, source: Source) -> (Checked, &'static [u8]) {
    let (elf, sig, confirmed) = match source {
        Source::BuiltIn => (
            (!ELF.is_empty()).then_some(ELF),
            (!SIGNATURE.is_empty()).then_some(SIGNATURE),
            false,
        ),
        Source::Slot(slot) => {
            let (elf, sig, confirmed) = paths(slot);
            let elf = medium.read_pages(elf);
            let sig = elf.and_then(|_| medium.read_pages(sig));
            (elf, sig, sig.is_some() && medium.exists(confirmed))
        }
    };
    let (outcome, elf) = match (elf, sig) {
        (Some(elf), Some(sig)) => match signature::verify(&NODE_KEY, sig, elf) {
            Ok(m) => (Outcome::Verified(m), elf),
            Err(r) => (Outcome::Refused(r), &[][..]),
        },
        _ => (Outcome::Missing, &[][..]),
    };
    (
        Checked {
            source,
            outcome,
            confirmed,
        },
        elf,
    )
}

/// Picks the kernel to boot: the first candidate, in the order the medium's
/// `governor/try` gives, that is signed and at or above `floor`. Must run
/// before ExitBootServices.
pub fn choose(medium: &mut Medium, floor: u32) -> (Option<Chosen>, Report) {
    let mut buf = [0_u8; 8];
    let tried = match medium.read_small("governor/try", &mut buf) {
        Some(n) => choice::parse_try(&buf[..n]),
        // A try file longer than the buffer can't name a slot.
        None if medium.exists("governor/try") => Try::Unreadable,
        None => Try::Absent,
    };
    let mut report = Report {
        medium: medium.describe(),
        tried,
        verdicts: [None; 3],
    };
    for (i, &source) in choice::order(tried).iter().enumerate() {
        let (checked, elf) = check(medium, source);
        let verdict = choice::verdict(floor, &checked);
        report.verdicts[i] = Some((source, verdict, checked.confirmed));
        if let Verdict::Boots(manifest) = verdict {
            let chosen = Chosen {
                source,
                manifest,
                confirmed: checked.confirmed,
                fallback: i > 0,
                elf,
            };
            return (Some(chosen), report);
        }
    }
    (None, report)
}

impl Chosen {
    /// The kernel's bytes as signed: what the TPM measures.
    pub fn elf(&self) -> &'static [u8] {
        self.elf
    }

    /// Whether it boots on trial (governor_boot::choice::on_trial).
    pub fn on_trial(&self) -> bool {
        choice::on_trial(&Checked {
            source: self.source,
            outcome: Outcome::Verified(self.manifest),
            confirmed: self.confirmed,
        })
    }

    /// The floor once this kernel boots.
    pub fn floor_after(&self, floor: u32) -> u32 {
        choice::floor_after(
            floor,
            &Checked {
                source: self.source,
                outcome: Outcome::Verified(self.manifest),
                confirmed: self.confirmed,
            },
        )
    }

    /// Copies the kernel into loader-code pages and relocates it. Must run
    /// before ExitBootServices.
    pub fn load(&self) -> Result<Kernel, Problem> {
        let elf = Elf::parse(self.elf)?;
        let span = elf.span()?;
        let base = boot::allocate_pages(
            AllocateType::AnyPages,
            MemoryType::LOADER_CODE,
            (span / PAGE) as usize,
        )
        .map(|p: NonNull<u8>| p.as_ptr() as u64)
        .map_err(Problem::Pages)?;
        // SAFETY: the pages are ours, as loader code, span bytes from base,
        // and the firmware's tables map them one to one; nothing else refers
        // to them.
        let image = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, span as usize) };
        let loaded = elf.load(image, base)?;
        Ok(Kernel {
            start: base,
            end: base + span,
            loaded,
            elf,
        })
    }
}

impl Kernel {
    /// Calls `f` with the pages of each of the kernel's code segments.
    pub fn code_pages(&self, f: impl FnMut(u64, u64)) {
        // load() already checked the segments, so this can't fail.
        let _ = self.elf.code_pages(self.start, f);
    }
}
