//! governor_proto: what one stage of the node hands to the next.
//!
//! [`BootInfo`] is what the loader learned from the firmware before leaving
//! it, and [`Handoff`] is how it passes that, the memory map and what it set
//! up on to the kernel. Plain data with no hardware access, so the host side
//! can use these types too.

// std only for the unit tests, which run on the host.
#![cfg_attr(not(test), no_std)]

/// What the loader found out from the firmware.
#[derive(Clone, Copy, Debug)]
pub struct BootInfo {
    /// Physical address of the ACPI RSDP, from the UEFI configuration table.
    pub rsdp: Option<u64>,
    /// RAM, from the memory map ExitBootServices returned.
    pub memory: MemorySummary,
}

/// How the node counts a region of the firmware's memory map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryKind {
    /// RAM nothing needs any more: free memory, and what boot services used.
    Free,
    /// RAM still in use: by the loader, by runtime services or for ACPI.
    Used,
    /// Not RAM the node can count on: memory-mapped I/O, reserved, unusable.
    Other,
}

/// The UEFI memory types the firmware's memory map uses (UEFI 2.10, section
/// 7.2, `EFI_MEMORY_TYPE`).
pub mod memory_type {
    pub const RESERVED: u32 = 0;
    pub const LOADER_CODE: u32 = 1;
    pub const LOADER_DATA: u32 = 2;
    pub const BOOT_SERVICES_CODE: u32 = 3;
    pub const BOOT_SERVICES_DATA: u32 = 4;
    pub const RUNTIME_SERVICES_CODE: u32 = 5;
    pub const RUNTIME_SERVICES_DATA: u32 = 6;
    pub const CONVENTIONAL: u32 = 7;
    pub const UNUSABLE: u32 = 8;
    pub const ACPI_RECLAIM: u32 = 9;
    pub const ACPI_NON_VOLATILE: u32 = 10;
    pub const MMIO: u32 = 11;
    pub const MMIO_PORT_SPACE: u32 = 12;
    pub const PAL_CODE: u32 = 13;
    pub const PERSISTENT: u32 = 14;
    pub const UNACCEPTED: u32 = 15;
}

/// The memory map attribute bit for a region runtime services use, which a
/// boot-variable A/B scheme needs mapped (`EFI_MEMORY_RUNTIME`).
pub const MEMORY_RUNTIME: u64 = 1 << 63;

/// One region of the firmware's memory map, as the loader copies it for the
/// kernel: the descriptor's fields, in a layout of our own, so nothing past
/// the loader depends on the uefi crate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct MemoryRegion {
    /// One of [`memory_type`]'s values; others are firmware-specific.
    pub ty: u32,
    pub reserved: u32,
    /// Physical address of the first byte, 4 KiB aligned.
    pub start: u64,
    /// Length in 4 KiB pages.
    pub pages: u64,
    /// The descriptor's attribute bits, such as [`MEMORY_RUNTIME`].
    pub attribute: u64,
}

/// How the node's page tables map a region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapping {
    /// RAM, write-back cached. Only code the node or runtime services run
    /// from is executable.
    WriteBack { executable: bool },
    /// Device memory, uncached.
    Uncached,
    /// Not mapped: reserved, unusable or not memory at all. Leaving it out
    /// turns a stray access into a page fault with a line on COM1.
    Unmapped,
}

impl MemoryRegion {
    /// The map's page size, always 4 KiB.
    pub const PAGE: u64 = 4096;

    /// One past the last byte, saturating at the top of the address space.
    pub fn end(&self) -> u64 {
        self.start
            .saturating_add(self.pages.saturating_mul(Self::PAGE))
    }

    /// How the node counts the region.
    ///
    /// Free RAM is what may go to an allocator once the kernel runs on its
    /// own stack and page tables: free memory and what boot services used.
    /// Everything else stays put. Reserved memory, where EDK II based
    /// firmware parks the other cores, ACPI NVS, runtime services' code and
    /// data, and the loader's own pages (the kernel, its page tables, its
    /// stack) are never handed out.
    pub fn kind(&self) -> MemoryKind {
        use memory_type::*;
        match self.ty {
            CONVENTIONAL | BOOT_SERVICES_CODE | BOOT_SERVICES_DATA => MemoryKind::Free,
            LOADER_CODE
            | LOADER_DATA
            | RUNTIME_SERVICES_CODE
            | RUNTIME_SERVICES_DATA
            | ACPI_RECLAIM
            | ACPI_NON_VOLATILE => MemoryKind::Used,
            _ => MemoryKind::Other,
        }
    }

    /// How the node's page tables map the region.
    pub fn mapping(&self) -> Mapping {
        use memory_type::*;
        match self.ty {
            LOADER_CODE | RUNTIME_SERVICES_CODE => Mapping::WriteBack { executable: true },
            CONVENTIONAL
            | BOOT_SERVICES_CODE
            | BOOT_SERVICES_DATA
            | LOADER_DATA
            | RUNTIME_SERVICES_DATA
            | ACPI_RECLAIM
            | ACPI_NON_VOLATILE
            | PERSISTENT => Mapping::WriteBack { executable: false },
            MMIO => Mapping::Uncached,
            _ => Mapping::Unmapped,
        }
    }
}

const FOUR_GIB: u64 = 4 << 30;

/// Totals over the firmware's memory map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySummary {
    /// Entries in the map.
    pub regions: usize,
    /// Bytes of RAM, free or used.
    pub ram: u64,
    /// Bytes of free RAM.
    pub free: u64,
    /// The part of `free` above 4 GiB, where only 64-bit addresses reach.
    pub free_above_4g: u64,
    /// One past the highest RAM address.
    pub ram_end: u64,
}

impl MemorySummary {
    /// Adds one region of the map: `bytes` long, from physical address `start`.
    pub fn add(&mut self, kind: MemoryKind, start: u64, bytes: u64) {
        self.regions += 1;
        if kind == MemoryKind::Other {
            return;
        }
        let end = start.saturating_add(bytes);
        self.ram += bytes;
        self.ram_end = self.ram_end.max(end);
        if kind == MemoryKind::Free {
            self.free += bytes;
            self.free_above_4g += end.saturating_sub(start.max(FOUR_GIB));
        }
    }

    /// Totals a memory map.
    pub fn of(regions: &[MemoryRegion]) -> Self {
        let mut summary = Self::default();
        for region in regions {
            summary.add(
                region.kind(),
                region.start,
                region.pages * MemoryRegion::PAGE,
            );
        }
        summary
    }
}

/// The first field of a [`Handoff`], "govhandf" in little-endian bytes, so the
/// kernel can tell it was given one.
pub const HANDOFF_MAGIC: u64 = u64::from_le_bytes(*b"govhandf");

/// The layout of [`Handoff`] this code builds and reads. A change to the
/// struct changes it, so a loader and a kernel built apart can't misread
/// each other.
pub const HANDOFF_VERSION: u32 = 3;

/// What the loader hands the kernel when it jumps to it (step 4.3).
///
/// The loader and the kernel are separate programs, compiled for different
/// targets, so this is `repr(C)` with fixed-size fields only: addresses are
/// plain `u64`s, and the kernel turns them back into references after
/// [`check`](Handoff::check). Everything it names is identity-mapped by the
/// loader's page tables, in memory the map calls loader code or loader data,
/// which nothing hands out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Handoff {
    /// [`HANDOFF_MAGIC`].
    pub magic: u64,
    /// [`HANDOFF_VERSION`].
    pub version: u32,
    /// `size_of::<Handoff>()` as the loader saw it.
    pub size: u32,
    /// Physical address of the ACPI RSDP, or 0 for none.
    pub rsdp: u64,
    /// The memory map: `region_count` [`MemoryRegion`]s from this address.
    pub regions: u64,
    pub region_count: u64,
    /// The kernel's own pages.
    pub kernel_start: u64,
    pub kernel_end: u64,
    /// The stack the kernel starts on. The page below `stack_start` is the
    /// guard page, left unmapped.
    pub stack_start: u64,
    pub stack_end: u64,
    /// The root of the page tables in use (CR3).
    pub page_tables: u64,
    /// Whether those tables set NX on everything but code.
    pub nx: u64,
    /// Where the kernel came from (docs/signed-boot.md): one of
    /// [`boot_source`]'s values.
    pub boot_source: u32,
    /// 1 if it was a fallback: not the first kernel the loader tried.
    pub fallback: u32,
    /// Its version as signed: text padded with zero bytes.
    pub kernel_version: [u8; 32],
    /// Its security version as signed.
    pub security_version: u32,
    /// The security floor, after any rise this boot.
    pub floor: u32,
    /// What the TPM said of this start (docs/attestation.md).
    pub attestation: Attestation,
}

/// The length of a SHA-256 digest: a PCR's value in its SHA-256 bank.
pub const PCR_DIGEST: usize = 32;

/// The longest quote structure an [`Attestation`] holds.
pub const QUOTE_MAX: usize = 192;

/// What the loader's TPM did this start, for the kernel to report to the
/// gateway (docs/attestation.md): whether the kernel was measured and
/// quoted, and if so the quote, its signature, the attestation key that
/// made it and the PCR values it covers. Fixed-size fields only, like the
/// rest of the [`Handoff`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Attestation {
    /// One of [`attestation`]'s outcomes.
    pub outcome: u32,
    /// For [`attestation::FAILED`], the step that failed (one of
    /// [`attestation::step`]) and its code: the TPM's response code, or the
    /// firmware's status with its top bit cleared.
    pub step: u32,
    pub code: u32,
    /// How many bytes of `quote` are the quote.
    pub quote_len: u32,
    /// PCRs 7 and 12 as the TPM read them, SHA-256 bank.
    pub pcr7: [u8; PCR_DIGEST],
    pub pcr12: [u8; PCR_DIGEST],
    /// The attestation key's public point, x then y.
    pub key: [u8; 64],
    /// The quote's ECDSA signature, r then s.
    pub signature: [u8; 64],
    /// The signed quote structure (TPMS_ATTEST).
    pub quote: [u8; QUOTE_MAX],
}

impl Attestation {
    /// Nothing measured: no TPM, or no loader that measures.
    pub const NONE: Self = Self {
        outcome: attestation::NO_TPM,
        step: 0,
        code: 0,
        quote_len: 0,
        pcr7: [0; PCR_DIGEST],
        pcr12: [0; PCR_DIGEST],
        key: [0; 64],
        signature: [0; 64],
        quote: [0; QUOTE_MAX],
    };
}

/// [`Attestation::outcome`]'s values, and the steps a failure names.
pub mod attestation {
    /// Measured into PCR 12 and quoted.
    pub const QUOTED: u32 = 0;
    /// The firmware offers no TPM 2.0 (no EFI_TCG2 protocol, or no TPM
    /// behind it): nothing measured.
    pub const NO_TPM: u32 = 1;
    /// Measured, but not quoted: the medium had no nonce from the gateway.
    pub const NO_NONCE: u32 = 2;
    /// A step failed: [`Attestation::step`](super::Attestation::step) says
    /// which.
    pub const FAILED: u32 = 3;

    pub mod step {
        pub const MEASURE: u32 = 1;
        pub const CREATE_KEY: u32 = 2;
        pub const READ_PCRS: u32 = 3;
        pub const QUOTE: u32 = 4;
        pub const FLUSH: u32 = 5;
    }
}

/// [`Handoff::boot_source`]'s values.
pub mod boot_source {
    /// The kernel built into the loader.
    pub const BUILT_IN: u32 = 0;
    pub const SLOT_A: u32 = 1;
    pub const SLOT_B: u32 = 2;
}

/// Why a [`Handoff`] was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffError {
    /// No magic: not a handoff at all.
    Magic(u64),
    /// Another layout version.
    Version(u32),
    /// Another size, with the same version.
    Size(u32),
}

impl core::fmt::Display for HandoffError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Magic(m) => write!(f, "no handoff magic ({m:#x})"),
            Self::Version(v) => write!(f, "handoff version {v}, expected {HANDOFF_VERSION}"),
            Self::Size(s) => write!(
                f,
                "a handoff of {s} bytes, expected {}",
                core::mem::size_of::<Handoff>()
            ),
        }
    }
}

impl Handoff {
    /// Checks the magic, the version and the size.
    pub fn check(&self) -> Result<(), HandoffError> {
        if self.magic != HANDOFF_MAGIC {
            Err(HandoffError::Magic(self.magic))
        } else if self.version != HANDOFF_VERSION {
            Err(HandoffError::Version(self.version))
        } else if self.size as usize != core::mem::size_of::<Self>() {
            Err(HandoffError::Size(self.size))
        } else {
            Ok(())
        }
    }

    /// The memory map.
    ///
    /// # Safety
    ///
    /// [`check`](Self::check) passed, and `regions` points at `region_count`
    /// regions that stay mapped and unchanged for as long as the slice is
    /// used, as the loader's copy of the map in loader data does.
    pub unsafe fn regions(&self) -> &'static [MemoryRegion] {
        // SAFETY: as the caller promises.
        unsafe {
            core::slice::from_raw_parts(
                self.regions as *const MemoryRegion,
                self.region_count as usize,
            )
        }
    }

    /// The kernel's version, as text: up to the first zero byte, and empty
    /// if that isn't UTF-8.
    pub fn kernel_version(&self) -> &str {
        let end = self
            .kernel_version
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.kernel_version.len());
        core::str::from_utf8(&self.kernel_version[..end]).unwrap_or("")
    }

    /// The firmware's facts, as [`BootInfo`].
    pub fn boot_info(&self, regions: &[MemoryRegion]) -> BootInfo {
        BootInfo {
            rsdp: (self.rsdp != 0).then_some(self.rsdp),
            memory: MemorySummary::of(regions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handoff() -> Handoff {
        Handoff {
            magic: HANDOFF_MAGIC,
            version: HANDOFF_VERSION,
            size: size_of::<Handoff>() as u32,
            rsdp: 0x7FB7_D014,
            regions: 0,
            region_count: 0,
            kernel_start: 0x7E0C_5000,
            kernel_end: 0x7E0C_8000,
            stack_start: 0x7E0C_D000,
            stack_end: 0x7E0D_D000,
            page_tables: 0x7E0D_D000,
            nx: 1,
            boot_source: boot_source::SLOT_B,
            fallback: 0,
            kernel_version: *b"0.2.0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
            security_version: 2,
            floor: 1,
            attestation: Attestation::NONE,
        }
    }

    #[test]
    fn the_handoff_layout_is_fixed() {
        // Ten 8-byte fields, six 4-byte ones, the 32-byte version and the
        // attestation, with no padding: what both programs agree on,
        // whatever either is compiled for.
        assert_eq!(size_of::<Attestation>(), 16 + 32 + 32 + 64 + 64 + 192);
        assert_eq!(size_of::<Handoff>(), 136 + 400);
        assert_eq!(core::mem::offset_of!(Handoff, attestation), 136);
        assert_eq!(core::mem::offset_of!(Attestation, key), 80);
        assert_eq!(core::mem::offset_of!(Attestation, quote), 208);
        assert_eq!(core::mem::offset_of!(Handoff, version), 8);
        assert_eq!(core::mem::offset_of!(Handoff, size), 12);
        assert_eq!(core::mem::offset_of!(Handoff, regions), 24);
        assert_eq!(core::mem::offset_of!(Handoff, nx), 80);
        assert_eq!(core::mem::offset_of!(Handoff, boot_source), 88);
        assert_eq!(core::mem::offset_of!(Handoff, kernel_version), 96);
        assert_eq!(core::mem::offset_of!(Handoff, floor), 132);
        assert_eq!(&HANDOFF_MAGIC.to_le_bytes(), b"govhandf");
    }

    #[test]
    fn only_a_good_handoff_passes() {
        assert_eq!(handoff().check(), Ok(()));
        let mut h = handoff();
        h.magic = 0;
        assert_eq!(h.check(), Err(HandoffError::Magic(0)));
        let mut h = handoff();
        h.version = 1;
        assert_eq!(h.check(), Err(HandoffError::Version(1)));
        let mut h = handoff();
        h.size = 80;
        assert_eq!(h.check(), Err(HandoffError::Size(80)));
    }

    #[test]
    fn the_kernel_version_is_the_text_before_the_padding() {
        assert_eq!(handoff().kernel_version(), "0.2.0");
        let mut h = handoff();
        h.kernel_version = [b'x'; 32];
        assert_eq!(h.kernel_version().len(), 32);
        h.kernel_version[0] = 0xff;
        assert_eq!(h.kernel_version(), "");
    }

    #[test]
    fn the_handoff_gives_the_boot_info() {
        let regions = [MemoryRegion {
            ty: memory_type::CONVENTIONAL,
            reserved: 0,
            start: 0x10_0000,
            pages: 256,
            attribute: 0,
        }];
        let info = handoff().boot_info(&regions);
        assert_eq!(info.rsdp, Some(0x7FB7_D014));
        assert_eq!(info.memory.free, 1 << 20);
        let mut none = handoff();
        none.rsdp = 0;
        assert_eq!(none.boot_info(&regions).rsdp, None);
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn free_ram_below_and_above_4g() {
        // Laid out like QEMU's q35 with 8 GiB: 2 GiB low, 6 GiB from 4 GiB up.
        let mut summary = MemorySummary::default();
        summary.add(MemoryKind::Free, 0, 2048 * MIB);
        summary.add(MemoryKind::Free, FOUR_GIB, 6144 * MIB);
        assert_eq!(summary.ram, 8192 * MIB);
        assert_eq!(summary.free, 8192 * MIB);
        assert_eq!(summary.free_above_4g, 6144 * MIB);
        assert_eq!(summary.ram_end, 0x2_8000_0000);
        assert_eq!(summary.regions, 2);
    }

    #[test]
    fn a_region_across_4g_counts_its_upper_part() {
        let mut summary = MemorySummary::default();
        summary.add(MemoryKind::Free, FOUR_GIB - MIB, 3 * MIB);
        assert_eq!(summary.free, 3 * MIB);
        assert_eq!(summary.free_above_4g, 2 * MIB);
    }

    #[test]
    fn used_ram_is_ram_but_not_free() {
        let mut summary = MemorySummary::default();
        summary.add(MemoryKind::Used, 0x7F00_0000, MIB);
        assert_eq!((summary.ram, summary.free), (MIB, 0));
        assert_eq!(summary.ram_end, 0x7F10_0000);
    }

    fn region(ty: u32) -> MemoryRegion {
        MemoryRegion {
            ty,
            start: 0x10_0000,
            pages: 16,
            ..MemoryRegion::default()
        }
    }

    #[test]
    fn reserved_nvs_and_runtime_memory_are_never_free() {
        use memory_type::*;
        for ty in [
            RESERVED,
            ACPI_NON_VOLATILE,
            RUNTIME_SERVICES_CODE,
            RUNTIME_SERVICES_DATA,
            LOADER_CODE,
            LOADER_DATA,
            ACPI_RECLAIM,
            MMIO,
            UNUSABLE,
            PERSISTENT,
            0x8000_0000,
        ] {
            assert_ne!(region(ty).kind(), MemoryKind::Free, "type {ty}");
        }
        for ty in [CONVENTIONAL, BOOT_SERVICES_CODE, BOOT_SERVICES_DATA] {
            assert_eq!(region(ty).kind(), MemoryKind::Free, "type {ty}");
        }
    }

    #[test]
    fn only_loader_and_runtime_code_is_executable() {
        use memory_type::*;
        for ty in 0..16 {
            let executable = matches!(
                region(ty).mapping(),
                Mapping::WriteBack { executable: true }
            );
            assert_eq!(
                executable,
                ty == LOADER_CODE || ty == RUNTIME_SERVICES_CODE,
                "type {ty}"
            );
        }
        assert_eq!(region(MMIO).mapping(), Mapping::Uncached);
        assert_eq!(region(RESERVED).mapping(), Mapping::Unmapped);
        assert_eq!(
            region(0x7000_0000).mapping(),
            Mapping::Unmapped,
            "a firmware-specific type"
        );
    }

    #[test]
    fn a_region_ends_where_its_pages_do() {
        assert_eq!(region(7).end(), 0x11_0000);
        let huge = MemoryRegion {
            start: u64::MAX - 4095,
            pages: 2,
            ..MemoryRegion::default()
        };
        assert_eq!(huge.end(), u64::MAX);
    }

    #[test]
    fn other_regions_count_as_entries_only() {
        // PCIe configuration space, for example.
        let mut summary = MemorySummary::default();
        summary.add(MemoryKind::Other, 0xE000_0000, 256 * MIB);
        assert_eq!(summary.regions, 1);
        assert_eq!((summary.ram, summary.ram_end), (0, 0));
    }
}
