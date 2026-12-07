//! Handing out physical memory, once the node runs on its own stack and
//! page tables: 4 KiB frames from free RAM only.
//!
//! Free RAM is what the memory map calls conventional memory and what boot
//! services used ([`governor_proto::MemoryRegion::kind`]). Nothing else is
//! ever handed out: reserved memory, where EDK II based firmware parks the
//! other cores, ACPI NVS, runtime services' code and data, which a boot
//! variable A/B scheme calls into, and the loader's own pages (the kernel,
//! its page tables and stack, and the copy of the memory map). Ranges the
//! caller names, such as page 0, are skipped as well.

use core::fmt::{self, Write};

use governor_proto::{MemoryKind, MemoryRegion, memory_type};

use crate::paging::PAGE;

/// How many ranges the allocator can be told to skip.
pub const MAX_EXCLUDED: usize = 8;

/// Frames from the free regions of a memory map, lowest address first.
pub struct FrameAllocator<'a> {
    regions: &'a [MemoryRegion],
    /// The region being handed out, and the next frame in it.
    region: usize,
    next: u64,
    excluded: [(u64, u64); MAX_EXCLUDED],
    excluded_len: usize,
}

impl<'a> FrameAllocator<'a> {
    /// An allocator over `regions`, skipping page 0.
    pub fn new(regions: &'a [MemoryRegion]) -> Self {
        let mut allocator = Self {
            regions,
            region: 0,
            next: regions.first().map_or(0, |r| r.start),
            excluded: [(0, 0); MAX_EXCLUDED],
            excluded_len: 0,
        };
        allocator.exclude(0, PAGE);
        allocator
    }

    /// Never hands out a frame that overlaps `start..end`. Returns false if
    /// there's no room to remember another range, in which case the caller
    /// shouldn't use the allocator.
    pub fn exclude(&mut self, start: u64, end: u64) -> bool {
        let Some(slot) = self.excluded.get_mut(self.excluded_len) else {
            return false;
        };
        *slot = (start, end);
        self.excluded_len += 1;
        true
    }

    fn is_excluded(&self, frame: u64) -> bool {
        self.excluded[..self.excluded_len]
            .iter()
            .any(|&(start, end)| frame < end && start < frame + PAGE)
    }

    /// The next free frame, or None when free RAM runs out.
    pub fn allocate(&mut self) -> Option<u64> {
        while let Some(region) = self.regions.get(self.region) {
            if region.kind() == MemoryKind::Free {
                let start = region.start.max(self.next).next_multiple_of(PAGE);
                let mut frame = start;
                while frame
                    .checked_add(PAGE)
                    .is_some_and(|end| end <= region.end())
                {
                    if !self.is_excluded(frame) {
                        self.next = frame + PAGE;
                        return Some(frame);
                    }
                    frame += PAGE;
                }
            }
            self.region += 1;
            self.next = self.regions.get(self.region).map_or(0, |r| r.start);
        }
        None
    }
}

/// Bytes of each kind the allocator keeps its hands off, for the boot log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
    pub free: u64,
    pub reserved: u64,
    pub acpi_nvs: u64,
    pub runtime: u64,
    pub loader: u64,
}

impl Kept {
    pub fn of(regions: &[MemoryRegion]) -> Self {
        let mut kept = Self::default();
        for region in regions {
            let bytes = region.end() - region.start;
            match region.ty {
                _ if region.kind() == MemoryKind::Free => kept.free += bytes,
                memory_type::RESERVED => kept.reserved += bytes,
                memory_type::ACPI_NON_VOLATILE => kept.acpi_nvs += bytes,
                memory_type::RUNTIME_SERVICES_CODE | memory_type::RUNTIME_SERVICES_DATA => {
                    kept.runtime += bytes
                }
                memory_type::LOADER_CODE | memory_type::LOADER_DATA => kept.loader += bytes,
                _ => {}
            }
        }
        kept
    }

    /// One line: what can be handed out, and what never is.
    pub fn line(&self, out: &mut impl Write) -> fmt::Result {
        const KIB: u64 = 1024;
        writeln!(
            out,
            "Frames to hand out: {} MiB of free RAM; never handed out: {} KiB reserved, {} KiB ACPI NVS, {} KiB runtime services, {} KiB the loader's",
            self.free / (KIB * KIB),
            self.reserved / KIB,
            self.acpi_nvs / KIB,
            self.runtime / KIB,
            self.loader / KIB,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_proto::memory_type::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    fn region(ty: u32, start: u64, pages: u64) -> MemoryRegion {
        MemoryRegion {
            ty,
            start,
            pages,
            ..MemoryRegion::default()
        }
    }

    #[test]
    fn only_free_kinds_are_handed_out() {
        let map = [
            region(CONVENTIONAL, 0, 2),
            region(RESERVED, 0x2000, 1),
            region(BOOT_SERVICES_DATA, 0x3000, 1),
            region(ACPI_NON_VOLATILE, 0x4000, 1),
            region(RUNTIME_SERVICES_CODE, 0x5000, 1),
            region(LOADER_DATA, 0x6000, 1),
            region(BOOT_SERVICES_CODE, 0x7000, 1),
        ];
        let mut frames = FrameAllocator::new(&map);
        let got: Vec<u64> = core::iter::from_fn(|| frames.allocate()).collect();
        assert_eq!(got, [0x1000, 0x3000, 0x7000], "page 0 is skipped too");
    }

    #[test]
    fn excluded_ranges_are_skipped() {
        let map = [region(CONVENTIONAL, 0x10_0000, 8)];
        let mut frames = FrameAllocator::new(&map);
        // Neither end on a page boundary: every frame either end touches is
        // kept out.
        assert!(frames.exclude(0x10_1800, 0x10_3001));
        let got: Vec<u64> = core::iter::from_fn(|| frames.allocate()).collect();
        assert_eq!(got, [0x10_0000, 0x10_4000, 0x10_5000, 0x10_6000, 0x10_7000]);
    }

    #[test]
    fn exclusions_run_out_of_room() {
        let mut frames = FrameAllocator::new(&[]);
        for _ in 1..MAX_EXCLUDED {
            assert!(frames.exclude(0, 1));
        }
        assert!(!frames.exclude(0, 1));
        assert_eq!(frames.allocate(), None);
    }

    #[test]
    fn the_kept_line_counts_each_kind() {
        let map = [
            region(CONVENTIONAL, 0, 512),
            region(RESERVED, 0x20_0000, 16),
            region(ACPI_NON_VOLATILE, 0x30_0000, 4),
            region(RUNTIME_SERVICES_DATA, 0x40_0000, 8),
            region(LOADER_CODE, 0x50_0000, 2),
            region(MMIO, 0xFEC0_0000, 1),
        ];
        let mut line = String::new();
        Kept::of(&map).line(&mut line).unwrap();
        assert_eq!(
            line,
            "Frames to hand out: 2 MiB of free RAM; never handed out: 64 KiB reserved, 16 KiB ACPI NVS, 32 KiB runtime services, 8 KiB the loader's\n"
        );
    }

    proptest! {
        // Whatever the map, every frame is in a free region, outside every
        // exclusion, handed out once, and every such frame is handed out.
        #[test]
        fn frames_come_from_free_ram_only_and_each_once(
            pieces in prop::collection::vec((0u32..16, 1u64..40, 0u64..4), 1..20),
            exclusions in prop::collection::vec((0u64..800, 1u64..6), 0..4),
        ) {
            let mut map = Vec::new();
            let mut at = 0;
            for &(ty, pages, gap) in &pieces {
                at += gap * PAGE;
                map.push(region(ty, at, pages));
                at += pages * PAGE;
            }
            let mut frames = FrameAllocator::new(&map);
            for &(page, pages) in &exclusions {
                frames.exclude(page * PAGE, (page + pages) * PAGE);
            }
            let excluded = |f: u64| f == 0 || exclusions.iter().any(|&(p, n)| p * PAGE <= f && f < (p + n) * PAGE);
            let mut seen = HashSet::new();
            while let Some(frame) = frames.allocate() {
                prop_assert!(frame.is_multiple_of(PAGE));
                prop_assert!(seen.insert(frame), "{:#x} twice", frame);
                prop_assert!(!excluded(frame), "{:#x} is excluded", frame);
                let owner = map.iter().find(|r| r.start <= frame && frame < r.end());
                prop_assert_eq!(owner.map(|r| r.kind()), Some(MemoryKind::Free), "{:#x}", frame);
            }
            let expected = map
                .iter()
                .filter(|r| r.kind() == MemoryKind::Free)
                .flat_map(|r| (0..r.pages).map(move |p| r.start + p * PAGE))
                .filter(|&f| !excluded(f))
                .count();
            prop_assert_eq!(seen.len(), expected);
        }
    }
}
