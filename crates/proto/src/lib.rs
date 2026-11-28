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

    #[test]
    fn other_regions_count_as_entries_only() {
        // PCIe configuration space, for example.
        let mut summary = MemorySummary::default();
        summary.add(MemoryKind::Other, 0xE000_0000, 256 * MIB);
        assert_eq!(summary.regions, 1);
        assert_eq!((summary.ram, summary.ram_end), (0, 0));
    }
}
