//! Collecting the [`BootInfo`](governor_proto::BootInfo) from the firmware.

use governor_proto::{MemoryRegion, MemorySummary};
use uefi::mem::memory_map::{MemoryMap, MemoryMapOwned};
use uefi::system;
use uefi::table::cfg::ConfigTableEntry;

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

/// The memory map in the node's own layout, one region per descriptor, in
/// `out`, which must have room for them all. Returns how many there are.
pub fn copy_map(map: &MemoryMapOwned, out: &mut [MemoryRegion]) -> usize {
    let mut count = 0;
    for (slot, region) in out.iter_mut().zip(map.entries()) {
        *slot = MemoryRegion {
            ty: region.ty.0,
            reserved: 0,
            start: region.phys_start,
            pages: region.page_count,
            attribute: region.att.bits(),
        };
        count += 1;
    }
    count
}

/// Totals the memory map.
///
/// Boot services memory counts as free, although the stack the firmware gave
/// the loader is still in it, until the loader moves to its own.
pub fn summarize(regions: &[MemoryRegion]) -> MemorySummary {
    let mut summary = MemorySummary::default();
    for region in regions {
        summary.add(
            region.kind(),
            region.start,
            region.pages * MemoryRegion::PAGE,
        );
    }
    summary
}
