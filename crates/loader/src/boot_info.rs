//! Collecting the [`BootInfo`](governor_proto::BootInfo) from the firmware.

use governor_proto::{MemoryKind, MemorySummary};
use uefi::mem::memory_map::{MemoryMap, MemoryMapOwned, MemoryType};
use uefi::system;
use uefi::table::cfg::ConfigTableEntry;

/// The size of a page in the UEFI memory map, always 4 KiB.
const PAGE_SIZE: u64 = 4096;

/// The physical address of the ACPI RSDP, from the UEFI configuration table.
/// ACPI 2.0 and later have an entry of their own; the 1.0 entry is the
/// fallback. The loader calls this before ExitBootServices.
pub fn find_rsdp() -> Option<u64> {
    system::with_config_table(|entries| {
        let find = |guid| {
            entries
                .iter()
                .find(|entry| entry.guid == guid)
                .map(|entry| entry.address as u64)
        };
        find(ConfigTableEntry::ACPI2_GUID).or_else(|| find(ConfigTableEntry::ACPI_GUID))
    })
}

/// Totals the memory map ExitBootServices returned.
///
/// Boot services memory counts as free, although the stack the firmware gave
/// the loader is still in it, until the kernel brings its own.
pub fn summarize(map: &MemoryMapOwned) -> MemorySummary {
    let mut summary = MemorySummary::default();
    for region in map.entries() {
        let kind = match region.ty {
            MemoryType::CONVENTIONAL
            | MemoryType::BOOT_SERVICES_CODE
            | MemoryType::BOOT_SERVICES_DATA => MemoryKind::Free,
            MemoryType::LOADER_CODE
            | MemoryType::LOADER_DATA
            | MemoryType::RUNTIME_SERVICES_CODE
            | MemoryType::RUNTIME_SERVICES_DATA
            | MemoryType::ACPI_RECLAIM
            | MemoryType::ACPI_NON_VOLATILE => MemoryKind::Used,
            _ => MemoryKind::Other,
        };
        summary.add(kind, region.phys_start, region.page_count * PAGE_SIZE);
    }
    summary
}
