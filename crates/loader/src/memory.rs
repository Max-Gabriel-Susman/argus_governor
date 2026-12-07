//! The memory the loader takes from the firmware before ExitBootServices,
//! and the page tables it builds from the memory map after.
//!
//! Everything here is allocated as loader data while boot services still
//! run, so the memory map that ExitBootServices returns already counts it as
//! used, and nothing hands it out again: the page-table pool, the kernel's
//! stack with an unmapped guard page below it, and the buffer the memory map
//! is copied into for the kernel.

use core::ptr::NonNull;

use governor_platform::devices::{self, Devices};
use governor_platform::paging::{Attributes, Layout, MapError, Mapper, PAGE, Pool};
use governor_platform::pci::EcamConfig;
use governor_platform::phys::IdentityMapped;
use governor_proto::{Mapping, MemoryRegion};
use uefi::boot::{self, AllocateType, MemoryType};

use crate::kernel::Kernel;

/// Pages for page tables: 2 MiB. Mapping QEMU's 8 GiB takes some 30 tables
/// (120 KiB); the rest covers every range starting or ending off a 2 MiB
/// boundary, a table each, with room to spare.
pub const POOL_PAGES: usize = 512;

/// The kernel's stack: 64 KiB.
pub const STACK_PAGES: usize = 16;

/// Room for the memory map's regions: 16 KiB, 512 regions of 32 bytes. QEMU
/// has some 125, and firmware for a board like the box rarely more than 100.
pub const MAP_PAGES: usize = 4;

/// What the loader takes before ExitBootServices.
pub struct Reserved {
    pub pool: (u64, u64),
    /// The guard page, then the stack above it.
    pub guard: u64,
    pub stack_top: u64,
    pub map: &'static mut [MemoryRegion],
}

/// Takes the pages as loader data. Must run before ExitBootServices.
pub fn reserve() -> uefi::Result<Reserved> {
    let pool = pages(POOL_PAGES)?;
    let stack = pages(STACK_PAGES + 1)?;
    let map = pages(MAP_PAGES)?;
    let regions = MAP_PAGES * PAGE as usize / size_of::<MemoryRegion>();
    // SAFETY: the pages are ours, as loader data, aligned to 4 KiB, which
    // is more than a MemoryRegion needs, and zeroed here, which is a valid
    // MemoryRegion; nothing else refers to them.
    let map = unsafe {
        let start = map as usize as *mut MemoryRegion;
        core::ptr::write_bytes(start, 0, regions);
        core::slice::from_raw_parts_mut(start, regions)
    };
    Ok(Reserved {
        pool: (pool, pool + POOL_PAGES as u64 * PAGE),
        guard: stack,
        stack_top: stack + (STACK_PAGES as u64 + 1) * PAGE,
        map,
    })
}

fn pages(count: usize) -> uefi::Result<u64> {
    boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, count)
        .map(|p: NonNull<u8>| p.as_ptr() as u64)
}

/// The layout's room: the memory map's regions, merged where they touch,
/// plus the devices and the PCI BARs, plus the splits holes make.
pub type MemoryLayout = Layout<640>;

/// Why the page tables couldn't be built.
pub enum Problem {
    /// More ranges than the layout holds.
    TooManyRanges,
    Map(MapError),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooManyRanges => write!(f, "more ranges than the layout holds"),
            Self::Map(e) => write!(f, "{e}"),
        }
    }
}

/// What went into the tables, for the boot log.
pub struct Built {
    pub root: u64,
    pub tables: usize,
    pub ranges: usize,
    pub devices: usize,
}

/// The ranges to map: RAM as the memory map says, the kernel's segments by
/// their own flags, the devices from the ACPI tables and the PCI BARs
/// uncached, and nothing at page 0 or the stack's guard page.
pub fn layout(
    regions: &[MemoryRegion],
    kernel: &Kernel,
    devices: &Devices,
    physical: &IdentityMapped,
    guard: u64,
    layout: &mut MemoryLayout,
) -> Result<usize, Problem> {
    let full = |_| Problem::TooManyRanges;
    for region in regions {
        let attributes = match region.mapping() {
            Mapping::WriteBack { executable: true } => Attributes::CODE,
            Mapping::WriteBack { executable: false } => Attributes::DATA,
            Mapping::Uncached => Attributes::DEVICE,
            Mapping::Unmapped => continue,
        };
        layout
            .add(region.start, region.end(), attributes)
            .map_err(full)?;
    }
    // The kernel's pages are loader code in the map, all of them, but only
    // its code segments may run: its data and .bss stay not executable.
    layout.remove(kernel.start, kernel.end).map_err(full)?;
    layout
        .add(kernel.start, kernel.end, Attributes::DATA)
        .map_err(full)?;
    let mut result = Ok(());
    kernel.code_pages(|start, end| {
        if result.is_ok() {
            result = layout
                .remove(start, end)
                .and_then(|()| layout.add(start, end, Attributes::CODE));
        }
    });
    result.map_err(full)?;
    let mut device_ranges = 0;
    let mut result = Ok(());
    let mut add = |start: u64, end: u64| {
        device_ranges += 1;
        if result.is_ok() {
            result = layout.add(start, end, Attributes::DEVICE);
        }
    };
    devices.ranges(&mut add);
    if let Some(ecam) = devices.ecam {
        devices::memory_bars(&EcamConfig::new(physical, ecam), &mut add);
    }
    result.map_err(full)?;
    // Page 0 stays out, so a null pointer faults, and so does the page under
    // the stack, so running off its end faults instead of overwriting
    // whatever is below.
    layout.remove(0, PAGE).map_err(full)?;
    layout.remove(guard, guard + PAGE).map_err(full)?;
    Ok(device_ranges)
}

/// Builds the tables for `layout` from the pool.
pub fn build(
    layout: &MemoryLayout,
    pool: (u64, u64),
    nx: bool,
    devices: usize,
) -> Result<Built, Problem> {
    // SAFETY: the pool is loader data that nothing else uses, mapped one to
    // one by the firmware's tables now and by these after.
    let frames = unsafe { Pool::new(pool.0, pool.1) };
    let mut mapper = Mapper::new(frames, nx).map_err(Problem::Map)?;
    layout.map_into(&mut mapper).map_err(Problem::Map)?;
    Ok(Built {
        root: mapper.root(),
        tables: mapper.tables(),
        ranges: layout.ranges().len(),
        devices,
    })
}
