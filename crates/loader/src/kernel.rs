//! The kernel, carried inside the loader (step 4.2).
//!
//! The build script copies the kernel's ELF into OUT_DIR, and
//! `include_bytes!` puts it in the loader's own image, so the ESP holds one
//! file and the loader can't boot a kernel built apart from it. Before
//! ExitBootServices the loader copies it into pages allocated as loader
//! code, at whatever address the firmware gives, and applies its
//! relocations there.
//!
//! Before it does, it checks the kernel's detached signature, also embedded,
//! against the node release key the loader was built with
//! (docs/signed-boot.md), so the loader runs nothing the key didn't sign.

use core::ptr::NonNull;

use governor_boot::signature::{self, Manifest, Refusal};
use governor_platform::elf::{Elf, ElfError, Loaded};
use governor_platform::paging::PAGE;
use uefi::boot::{self, AllocateType, MemoryType};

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
    /// What its signature says it is.
    pub manifest: Manifest,
    elf: Elf<'static>,
}

/// Why the kernel couldn't be loaded.
pub enum Problem {
    /// The loader was built without one.
    Missing,
    /// Its signature was refused.
    Signature(Refusal),
    Elf(ElfError),
    Pages(uefi::Error),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Missing => write!(
                f,
                "this loader carries no kernel: build it with cargo xtask"
            ),
            Self::Signature(r) => write!(f, "the embedded kernel isn't run: {r}"),
            Self::Elf(e) => write!(f, "the embedded kernel: {e}"),
            Self::Pages(e) => write!(f, "no pages for the kernel: {e}"),
        }
    }
}

impl From<ElfError> for Problem {
    fn from(e: ElfError) -> Self {
        Self::Elf(e)
    }
}

/// Copies the kernel into loader-code pages and relocates it. Must run
/// before ExitBootServices.
pub fn load() -> Result<Kernel, Problem> {
    if ELF.is_empty() {
        return Err(Problem::Missing);
    }
    let manifest = signature::verify(&NODE_KEY, SIGNATURE, ELF).map_err(Problem::Signature)?;
    let elf = Elf::parse(ELF)?;
    let span = elf.span()?;
    let base = boot::allocate_pages(
        AllocateType::AnyPages,
        MemoryType::LOADER_CODE,
        (span / PAGE) as usize,
    )
    .map(|p: NonNull<u8>| p.as_ptr() as u64)
    .map_err(Problem::Pages)?;
    // SAFETY: the pages are ours, as loader code, span bytes from base, and
    // the firmware's tables map them one to one; nothing else refers to them.
    let image = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, span as usize) };
    let loaded = elf.load(image, base)?;
    Ok(Kernel {
        start: base,
        end: base + span,
        loaded,
        manifest,
        elf,
    })
}

impl Kernel {
    /// Calls `f` with the pages of each of the kernel's code segments.
    pub fn code_pages(&self, f: impl FnMut(u64, u64)) {
        // load() already checked the segments, so this can't fail.
        let _ = self.elf.code_pages(self.start, f);
    }
}
