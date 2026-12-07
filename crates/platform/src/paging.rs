//! Page tables of our own: the memory map's RAM and the devices the node
//! touches, identity mapped, so nothing after ExitBootServices depends on the
//! firmware's tables, which sit in memory the map calls free.
//!
//! Four-level paging (Intel SDM, volume 3A, 4.5), with 2 MiB pages wherever
//! a range covers a whole aligned 2 MiB and 4 KiB pages at its edges. RAM is
//! write-back; devices are uncached, through the PAT entry that PCD and PWT
//! together select (3), which the loader sets to UC along with the rest of
//! the power-on PAT (SDM 3A, 13.12.4). Only code is executable, when the CPU
//! has NX. Everything is writable and ring 0.
//!
//! The tables come from a [`Frames`] implementation, so the mapping can be
//! checked on the host with frames in a vector. [`Layout`] is the list of
//! ranges to map, with holes cut out: the null page, and the guard page
//! under the kernel's stack.

/// A small page, and the granularity of every range here.
pub const PAGE: u64 = 0x1000;
/// A large page, mapped by one page directory entry.
pub const LARGE_PAGE: u64 = 0x20_0000;

const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
const WRITE_THROUGH: u64 = 1 << 3;
const CACHE_DISABLE: u64 = 1 << 4;
const LARGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

/// The highest address four-level paging identity maps: the lower half of
/// the 48-bit address space.
pub const ADDRESS_LIMIT: u64 = 1 << 47;

/// The PAT as the CPU sets it at power-on: entries 0 to 3 are write-back,
/// write-through, UC- and UC, repeated for 4 to 7. Written back explicitly,
/// so PCD and PWT together mean UC whatever the firmware left.
pub const DEFAULT_PAT: u64 = 0x0007_0406_0007_0406;

/// How a range is cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cache {
    /// Ordinary RAM.
    WriteBack,
    /// Device registers: every access reaches the device, in order.
    Uncached,
}

/// What a mapping allows, beyond being present and writable in ring 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub cache: Cache,
    pub executable: bool,
}

impl Attributes {
    /// RAM that holds code.
    pub const CODE: Self = Self {
        cache: Cache::WriteBack,
        executable: true,
    };
    /// RAM that holds data.
    pub const DATA: Self = Self {
        cache: Cache::WriteBack,
        executable: false,
    };
    /// Device registers.
    pub const DEVICE: Self = Self {
        cache: Cache::Uncached,
        executable: false,
    };
}

/// Where page tables come from, and how to reach them.
pub trait Frames {
    /// A zeroed 4 KiB frame for a table, or None when there are no more.
    fn allocate(&mut self) -> Option<u64>;
    /// The table in `frame`, which [`Frames::allocate`] returned.
    fn table(&mut self, frame: u64) -> &mut [u64; 512];
}

/// Why a range couldn't be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// The frames for tables ran out.
    OutOfFrames,
    /// Part of the range is already mapped with other attributes.
    Conflict { address: u64 },
    /// The range isn't page aligned, or runs past [`ADDRESS_LIMIT`].
    BadRange { start: u64, end: u64 },
}

impl core::fmt::Display for MapError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::OutOfFrames => write!(f, "no frames left for page tables"),
            Self::Conflict { address } => {
                write!(f, "{address:#x} is already mapped differently")
            }
            Self::BadRange { start, end } => write!(f, "can't map {start:#x} to {end:#x}"),
        }
    }
}

/// What an address translates to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub physical: u64,
    pub attributes: Attributes,
    /// The size of the page that maps it: [`PAGE`] or [`LARGE_PAGE`].
    pub page: u64,
}

/// A set of identity-mapped page tables being built.
pub struct Mapper<F: Frames> {
    frames: F,
    root: u64,
    nx: bool,
    tables: usize,
}

impl<F: Frames> Mapper<F> {
    /// An empty top-level table. With `nx` false (a CPU without NX), every
    /// page is executable.
    pub fn new(mut frames: F, nx: bool) -> Result<Self, MapError> {
        let root = frames.allocate().ok_or(MapError::OutOfFrames)?;
        Ok(Self {
            frames,
            root,
            nx,
            tables: 1,
        })
    }

    /// The top-level table's address, for CR3.
    pub fn root(&self) -> u64 {
        self.root
    }

    /// How many 4 KiB tables the mapping uses.
    pub fn tables(&self) -> usize {
        self.tables
    }

    /// Maps `start..end` to itself. Mapping a page again with the same
    /// attributes is allowed; with different ones it's a conflict.
    pub fn map(&mut self, start: u64, end: u64, attributes: Attributes) -> Result<(), MapError> {
        if !start.is_multiple_of(PAGE)
            || !end.is_multiple_of(PAGE)
            || end < start
            || end > ADDRESS_LIMIT
        {
            return Err(MapError::BadRange { start, end });
        }
        let mut at = start;
        while at < end {
            if at.is_multiple_of(LARGE_PAGE) && end - at >= LARGE_PAGE {
                self.map_large(at, attributes)?;
                at += LARGE_PAGE;
            } else {
                self.map_small(at, attributes)?;
                at += PAGE;
            }
        }
        Ok(())
    }

    /// What `address` maps to, if anything.
    pub fn translate(&mut self, address: u64) -> Option<Translation> {
        let mut table = self.root;
        for level in [3, 2, 1, 0] {
            let entry = self.frames.table(table)[index(address, level)];
            if entry & PRESENT == 0 {
                return None;
            }
            let page = match level {
                1 if entry & LARGE != 0 => LARGE_PAGE,
                0 => PAGE,
                _ => {
                    table = entry & ADDRESS;
                    continue;
                }
            };
            return Some(Translation {
                physical: (entry & ADDRESS & !(page - 1)) | (address & (page - 1)),
                attributes: Attributes {
                    cache: if entry & CACHE_DISABLE != 0 {
                        Cache::Uncached
                    } else {
                        Cache::WriteBack
                    },
                    executable: entry & NO_EXECUTE == 0,
                },
                page,
            });
        }
        None
    }

    /// Gives the frames back, once the tables are built.
    pub fn into_frames(self) -> F {
        self.frames
    }

    fn leaf(&self, address: u64, attributes: Attributes) -> u64 {
        let mut entry = address | PRESENT | WRITABLE;
        if attributes.cache == Cache::Uncached {
            entry |= CACHE_DISABLE | WRITE_THROUGH;
        }
        if self.nx && !attributes.executable {
            entry |= NO_EXECUTE;
        }
        entry
    }

    /// The table that entry `level` levels below the root covers for
    /// `address`, made if it isn't there. Stops at the page directory
    /// (level 1) for a large page, at the page table (level 0) otherwise.
    fn walk(&mut self, address: u64, down_to: u32) -> Result<u64, MapError> {
        let mut table = self.root;
        for level in (down_to + 1..=3).rev() {
            let slot = index(address, level);
            let entry = self.frames.table(table)[slot];
            table = if entry & PRESENT == 0 {
                let next = self.frames.allocate().ok_or(MapError::OutOfFrames)?;
                self.tables += 1;
                self.frames.table(table)[slot] = next | PRESENT | WRITABLE;
                next
            } else if entry & LARGE != 0 {
                return Err(MapError::Conflict { address });
            } else {
                entry & ADDRESS
            };
        }
        Ok(table)
    }

    fn map_large(&mut self, address: u64, attributes: Attributes) -> Result<(), MapError> {
        let directory = self.walk(address, 1)?;
        let slot = index(address, 1);
        let entry = self.frames.table(directory)[slot];
        let wanted = self.leaf(address, attributes) | LARGE;
        if entry & PRESENT == 0 {
            self.frames.table(directory)[slot] = wanted;
            Ok(())
        } else if entry & LARGE != 0 {
            if entry == wanted {
                Ok(())
            } else {
                Err(MapError::Conflict { address })
            }
        } else {
            // Part of this 2 MiB is already mapped in small pages: fill in
            // the rest the same way.
            for page in 0..LARGE_PAGE / PAGE {
                self.map_small(address + page * PAGE, attributes)?;
            }
            Ok(())
        }
    }

    fn map_small(&mut self, address: u64, attributes: Attributes) -> Result<(), MapError> {
        let directory = self.walk(address, 1)?;
        let entry = self.frames.table(directory)[index(address, 1)];
        if entry & PRESENT != 0 && entry & LARGE != 0 {
            let wanted = self.leaf(address & !(LARGE_PAGE - 1), attributes) | LARGE;
            return if entry == wanted {
                Ok(())
            } else {
                Err(MapError::Conflict { address })
            };
        }
        let table = self.walk(address, 0)?;
        let slot = index(address, 0);
        let entry = self.frames.table(table)[slot];
        let wanted = self.leaf(address, attributes);
        if entry & PRESENT == 0 {
            self.frames.table(table)[slot] = wanted;
            Ok(())
        } else if entry == wanted {
            Ok(())
        } else {
            Err(MapError::Conflict { address })
        }
    }
}

/// The index into the table at `level` (3 for the PML4, 0 for a page table)
/// for `address`.
fn index(address: u64, level: u32) -> usize {
    ((address >> (12 + 9 * level)) & 0x1FF) as usize
}

/// One range to map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
    pub attributes: Attributes,
}

/// The ranges to map, at most `N` of them, without an allocator.
pub struct Layout<const N: usize> {
    ranges: [Range; N],
    len: usize,
}

/// The layout is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutFull;

impl<const N: usize> Default for Layout<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Layout<N> {
    pub const fn new() -> Self {
        Self {
            ranges: [Range {
                start: 0,
                end: 0,
                attributes: Attributes::DATA,
            }; N],
            len: 0,
        }
    }

    /// Adds `start..end`, widened to whole pages. A range directly after the
    /// last one, with the same attributes, extends it.
    pub fn add(&mut self, start: u64, end: u64, attributes: Attributes) -> Result<(), LayoutFull> {
        let start = start & !(PAGE - 1);
        let end = end.saturating_add(PAGE - 1) & !(PAGE - 1);
        if start >= end {
            return Ok(());
        }
        if let Some(last) = self.ranges[..self.len].last_mut()
            && last.end == start
            && last.attributes == attributes
        {
            last.end = end;
            return Ok(());
        }
        self.push(Range {
            start,
            end,
            attributes,
        })
    }

    fn push(&mut self, range: Range) -> Result<(), LayoutFull> {
        let slot = self.ranges.get_mut(self.len).ok_or(LayoutFull)?;
        *slot = range;
        self.len += 1;
        Ok(())
    }

    /// Cuts `start..end`, widened to whole pages, out of every range, so it
    /// stays unmapped.
    pub fn remove(&mut self, start: u64, end: u64) -> Result<(), LayoutFull> {
        let start = start & !(PAGE - 1);
        let end = end.saturating_add(PAGE - 1) & !(PAGE - 1);
        let mut i = 0;
        while i < self.len {
            let range = self.ranges[i];
            if range.end <= start || end <= range.start {
                i += 1;
                continue;
            }
            let before = (range.start < start).then_some(Range {
                end: start,
                ..range
            });
            let after = (end < range.end).then_some(Range {
                start: end,
                ..range
            });
            match (before, after) {
                (Some(b), Some(a)) => {
                    self.ranges[i] = b;
                    self.push(a)?;
                    i += 1;
                }
                (Some(only), None) | (None, Some(only)) => {
                    self.ranges[i] = only;
                    i += 1;
                }
                (None, None) => {
                    self.len -= 1;
                    self.ranges[i] = self.ranges[self.len];
                }
            }
        }
        Ok(())
    }

    pub fn ranges(&self) -> &[Range] {
        &self.ranges[..self.len]
    }

    /// Maps every range with `mapper`.
    pub fn map_into<F: Frames>(&self, mapper: &mut Mapper<F>) -> Result<(), MapError> {
        self.ranges()
            .iter()
            .try_for_each(|r| mapper.map(r.start, r.end, r.attributes))
    }
}

/// Frames taken in order from one block of identity-mapped memory: the pool
/// the loader allocates as loader data before ExitBootServices.
pub struct Pool {
    next: u64,
    end: u64,
}

impl Pool {
    /// The frames from `start` to `end`.
    ///
    /// # Safety
    ///
    /// The block must be RAM nothing else uses, page aligned, and reachable
    /// at its physical address: the firmware's identity map while the tables
    /// are built, and the new tables' after.
    pub unsafe fn new(start: u64, end: u64) -> Self {
        Self { next: start, end }
    }

    /// How many bytes of the pool are left.
    pub fn left(&self) -> u64 {
        self.end - self.next
    }
}

impl Frames for Pool {
    fn allocate(&mut self) -> Option<u64> {
        if self.end - self.next < PAGE {
            return None;
        }
        let frame = self.next;
        self.next += PAGE;
        // SAFETY: `new`'s caller guarantees the block is ours and mapped,
        // and each frame is handed out once.
        unsafe { core::ptr::write_bytes(frame as usize as *mut u8, 0, PAGE as usize) };
        Some(frame)
    }

    fn table(&mut self, frame: u64) -> &mut [u64; 512] {
        // SAFETY: `frame` came from `allocate`, so it's an aligned page of
        // the pool, which only page tables use.
        unsafe { &mut *(frame as usize as *mut [u64; 512]) }
    }
}

#[cfg(not(test))]
mod cpu {
    use core::arch::asm;

    /// The model-specific registers this touches.
    const IA32_PAT: u32 = 0x277;
    const IA32_EFER: u32 = 0xC000_0080;
    const EFER_NXE: u64 = 1 << 11;

    unsafe fn read_msr(msr: u32) -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: the caller names an MSR the CPU has.
        unsafe {
            asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags))
        };
        u64::from(high) << 32 | u64::from(low)
    }

    unsafe fn write_msr(msr: u32, value: u64) {
        // SAFETY: the caller names an MSR the CPU has and a valid value.
        unsafe {
            asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack, preserves_flags));
        }
    }

    /// Sets the PAT to its power-on value, turns NX on if `nx`, and loads
    /// `root` into CR3.
    ///
    /// # Safety
    ///
    /// The tables at `root` must map, as now, everything the CPU will touch
    /// from here: the running code, its stack, the GDT, IDT and TSS, and
    /// the tables themselves. With `nx`, the CPU must have NX.
    pub unsafe fn activate(root: u64, nx: bool) {
        // SAFETY: every x86-64 CPU has the PAT and EFER; the caller vouches
        // for NX and for the tables.
        unsafe {
            write_msr(IA32_PAT, super::DEFAULT_PAT);
            if nx {
                write_msr(IA32_EFER, read_msr(IA32_EFER) | EFER_NXE);
            }
            asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags));
        }
    }

    /// Moves to the stack whose top is `top` and calls `next(argument)`,
    /// which never returns. Nothing on the old stack is used again unless
    /// `argument` points there.
    ///
    /// # Safety
    ///
    /// `top` must be 16-byte aligned, the top of a mapped stack nothing else
    /// uses.
    pub unsafe fn switch_stack(
        top: u64,
        next: extern "sysv64" fn(usize) -> !,
        argument: usize,
    ) -> ! {
        // SAFETY: the caller vouches for the stack; `next` takes its one
        // argument in RDI and never returns, so the old stack is left behind.
        unsafe {
            asm!(
                "mov rsp, {top}",
                "xor ebp, ebp",
                "call {next}",
                "ud2",
                top = in(reg) top,
                next = in(reg) next,
                in("rdi") argument,
                options(noreturn),
            )
        }
    }
}

#[cfg(not(test))]
pub use cpu::{activate, switch_stack};

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Frames in a vector, at made-up addresses above anything mapped.
    struct Fake {
        base: u64,
        tables: Vec<[u64; 512]>,
        limit: usize,
    }

    impl Fake {
        fn new(limit: usize) -> Self {
            Self {
                base: 0x7_0000_0000,
                tables: Vec::new(),
                limit,
            }
        }
    }

    impl Frames for Fake {
        fn allocate(&mut self) -> Option<u64> {
            if self.tables.len() == self.limit {
                return None;
            }
            self.tables.push([0; 512]);
            Some(self.base + (self.tables.len() as u64 - 1) * PAGE)
        }

        fn table(&mut self, frame: u64) -> &mut [u64; 512] {
            &mut self.tables[((frame - self.base) / PAGE) as usize]
        }
    }

    fn mapper() -> Mapper<Fake> {
        Mapper::new(Fake::new(4096), true).unwrap()
    }

    #[test]
    fn aligned_ram_takes_large_pages_and_the_edges_small_ones() {
        let mut m = mapper();
        m.map(0x1000, 0x40_3000, Attributes::DATA).unwrap();
        assert_eq!(m.translate(0x1000).unwrap().page, PAGE);
        assert_eq!(m.translate(0x1F_F000).unwrap().page, PAGE);
        let large = m.translate(0x20_0000).unwrap();
        assert_eq!((large.physical, large.page), (0x20_0000, LARGE_PAGE));
        assert_eq!(m.translate(0x3F_FFFF).unwrap().physical, 0x3F_FFFF);
        assert_eq!(m.translate(0x40_2000).unwrap().page, PAGE);
        assert_eq!(m.translate(0x40_3000), None);
        assert_eq!(m.translate(0x0), None, "the null page");
        // PML4, PDPT, PD, and two page tables for the edges.
        assert_eq!(m.tables(), 5);
    }

    #[test]
    fn devices_are_uncached_and_nothing_but_code_runs() {
        let mut m = mapper();
        m.map(0xFED0_0000, 0xFED0_1000, Attributes::DEVICE).unwrap();
        m.map(0x10_0000, 0x10_1000, Attributes::CODE).unwrap();
        m.map(0x10_1000, 0x10_2000, Attributes::DATA).unwrap();
        let hpet = m.translate(0xFED0_00F0).unwrap();
        assert_eq!(hpet.attributes, Attributes::DEVICE);
        assert!(m.translate(0x10_0000).unwrap().attributes.executable);
        assert!(!m.translate(0x10_1000).unwrap().attributes.executable);
    }

    #[test]
    fn without_nx_everything_is_executable() {
        let mut m = Mapper::new(Fake::new(64), false).unwrap();
        m.map(0x10_0000, 0x10_1000, Attributes::DATA).unwrap();
        assert!(m.translate(0x10_0000).unwrap().attributes.executable);
    }

    #[test]
    fn the_same_mapping_twice_is_fine_and_a_different_one_is_not() {
        let mut m = mapper();
        m.map(0xFEE0_0000, 0xFEE0_1000, Attributes::DEVICE).unwrap();
        m.map(0xFEE0_0000, 0xFEE0_1000, Attributes::DEVICE).unwrap();
        assert_eq!(
            m.map(0xFEE0_0000, 0xFEE0_1000, Attributes::DATA),
            Err(MapError::Conflict {
                address: 0xFEE0_0000
            })
        );
        m.map(0x4000_0000, 0x4040_0000, Attributes::DATA).unwrap();
        m.map(0x4010_0000, 0x4010_1000, Attributes::DATA).unwrap();
        assert_eq!(
            m.map(0x4010_0000, 0x4010_1000, Attributes::DEVICE),
            Err(MapError::Conflict {
                address: 0x4010_0000
            })
        );
    }

    #[test]
    fn a_large_range_over_small_pages_fills_in_around_them() {
        let mut m = mapper();
        m.map(0x60_0000, 0x60_1000, Attributes::DATA).unwrap();
        m.map(0x40_0000, 0x80_0000, Attributes::DATA).unwrap();
        assert_eq!(m.translate(0x60_0000).unwrap().page, PAGE);
        assert_eq!(m.translate(0x7F_F000).unwrap().page, PAGE);
        assert_eq!(m.translate(0x40_0000).unwrap().page, LARGE_PAGE);
    }

    #[test]
    fn bad_ranges_are_refused() {
        let mut m = mapper();
        assert!(matches!(
            m.map(0x1001, 0x2000, Attributes::DATA),
            Err(MapError::BadRange { .. })
        ));
        assert!(matches!(
            m.map(0x2000, 0x1000, Attributes::DATA),
            Err(MapError::BadRange { .. })
        ));
        assert!(matches!(
            m.map(ADDRESS_LIMIT - PAGE, ADDRESS_LIMIT + PAGE, Attributes::DATA),
            Err(MapError::BadRange { .. })
        ));
    }

    #[test]
    fn running_out_of_frames_is_reported() {
        let mut m = Mapper::new(Fake::new(3), true).unwrap();
        assert_eq!(
            m.map(0x1000, 0x2000, Attributes::DATA),
            Err(MapError::OutOfFrames)
        );
    }

    #[test]
    fn the_layout_cuts_holes_and_merges_neighbours() {
        let mut layout = Layout::<8>::new();
        layout.add(0, 0x9_F000, Attributes::DATA).unwrap();
        layout.add(0x9_F000, 0xA_0000, Attributes::DATA).unwrap();
        layout.add(0x10_0000, 0x20_0000, Attributes::CODE).unwrap();
        layout
            .add(0xFED4_0000, 0xFED4_0010, Attributes::DEVICE)
            .unwrap();
        assert_eq!(layout.ranges().len(), 3);
        assert_eq!(layout.ranges()[2].end, 0xFED4_1000, "widened to a page");
        layout.remove(0, PAGE).unwrap();
        layout.remove(0x18_0000, 0x18_1000).unwrap();
        let ranges: Vec<(u64, u64)> = layout.ranges().iter().map(|r| (r.start, r.end)).collect();
        assert_eq!(
            ranges,
            [
                (0x1000, 0xA_0000),
                (0x10_0000, 0x18_0000),
                (0xFED4_0000, 0xFED4_1000),
                (0x18_1000, 0x20_0000)
            ]
        );
        let mut full = Layout::<1>::new();
        full.add(0, 0x2000, Attributes::DATA).unwrap();
        assert_eq!(
            full.remove(0x1000, 0x1000 + 1),
            Ok(()),
            "a hole at the end doesn't split"
        );
        full.add(0x10_0000, 0x10_3000, Attributes::DATA)
            .unwrap_err();
    }

    #[test]
    fn removing_a_whole_range_drops_it() {
        let mut layout = Layout::<4>::new();
        layout.add(0x1000, 0x2000, Attributes::DATA).unwrap();
        layout.add(0x5000, 0x6000, Attributes::CODE).unwrap();
        layout.remove(0x1000, 0x2000).unwrap();
        assert_eq!(layout.ranges().len(), 1);
        assert_eq!(layout.ranges()[0].start, 0x5000);
    }

    fn attributes() -> impl Strategy<Value = Attributes> {
        prop_oneof![
            Just(Attributes::DATA),
            Just(Attributes::CODE),
            Just(Attributes::DEVICE)
        ]
    }

    proptest! {
        // Disjoint ranges of any size and alignment, with holes cut out: every
        // page of what's left maps to itself with its own attributes, and
        // every hole and every gap stays unmapped.
        #[test]
        fn every_page_maps_to_itself_and_holes_stay_holes(
            pieces in prop::collection::vec((1u64..1200, 0u64..1200, attributes()), 1..12),
            holes in prop::collection::vec((0u64..20_000, 1u64..4), 0..6),
        ) {
            let mut layout = Layout::<64>::new();
            let mut at = 0x1000;
            for &(len, gap, attributes) in &pieces {
                let start = at + gap * PAGE;
                layout.add(start, start + len * PAGE, attributes).unwrap();
                at = start + len * PAGE;
            }
            for &(page, pages) in &holes {
                layout.remove(page * PAGE, (page + pages) * PAGE).unwrap();
            }
            let mut m = Mapper::new(Fake::new(4096), true).unwrap();
            layout.map_into(&mut m).unwrap();
            let mut page = 0;
            while page * PAGE < at + PAGE {
                let address = page * PAGE;
                let expected = layout
                    .ranges()
                    .iter()
                    .find(|r| r.start <= address && address < r.end)
                    .map(|r| r.attributes);
                let got = m.translate(address + 0x123);
                prop_assert_eq!(got.map(|t| t.attributes), expected, "page {:#x}", address);
                if let Some(t) = got {
                    prop_assert_eq!(t.physical, address + 0x123);
                }
                page += 1;
            }
        }
    }
}
