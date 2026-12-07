//! governor_proto: what one stage of the node hands to the next.
//!
//! For now that's [`BootInfo`], what the loader learned from the firmware
//! before leaving it. Plain data with no hardware access, so the host side can
//! use these types too.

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
}

#[cfg(test)]
mod tests {
    use super::*;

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
