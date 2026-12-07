//! Reading physical memory: the firmware's ACPI tables and PCI configuration
//! space, which sit at physical addresses the firmware chooses.
//!
//! Everything that reads them goes through the [`Physical`] trait, so the
//! decoding can be unit tested on the host against tables built in memory.
//! On the machine, [`IdentityMapped`] reads the addresses directly: UEFI
//! maps all of physical memory one to one, virtual address equal to physical,
//! and the loader keeps the firmware's page tables until the kernel brings
//! its own.

/// Physical memory, or something standing in for it.
///
/// A read outside what the accessor can reach returns `None` (or `false`)
/// instead of faulting, so a firmware table with a wild address shows up as
/// a line in the inventory, not as a reset.
pub trait Physical {
    /// Copies `out.len()` bytes from `address` on, as ordinary memory.
    fn read(&self, address: u64, out: &mut [u8]) -> bool;

    /// One aligned 32-bit read, as a device register: PCI configuration space
    /// answers only reads of the size it was asked for.
    fn read_u32(&self, address: u64) -> Option<u32>;

    /// One aligned 32-bit write, as a device register.
    fn write_u32(&self, address: u64, value: u32) -> bool;
}

/// Physical memory under the firmware's identity map.
pub struct IdentityMapped {
    /// One past the highest address the CPU can put on its bus.
    limit: u64,
}

impl IdentityMapped {
    /// An accessor for addresses below `2^address_bits`, the CPU's physical
    /// address width (CPUID leaf 0x8000_0008).
    ///
    /// # Safety
    ///
    /// Every address below the limit must be mapped one to one, as UEFI maps
    /// memory until the kernel replaces the page tables, and nothing else may
    /// be using a device whose registers this writes. Ordinary memory is only
    /// read.
    pub unsafe fn new(address_bits: u8) -> Self {
        Self {
            limit: 1u64.checked_shl(address_bits.into()).unwrap_or(u64::MAX),
        }
    }

    fn reaches(&self, address: u64, len: u64) -> bool {
        address
            .checked_add(len)
            .is_some_and(|end| address != 0 && end <= self.limit)
    }
}

impl Physical for IdentityMapped {
    fn read(&self, address: u64, out: &mut [u8]) -> bool {
        if !self.reaches(address, out.len() as u64) {
            return false;
        }
        for (i, byte) in out.iter_mut().enumerate() {
            // SAFETY: `new`'s caller guarantees the identity map below the
            // limit, and `reaches` kept the whole range below it. Firmware
            // tables are ordinary memory, so reading them has no effect, and
            // byte reads have no alignment to keep.
            *byte = unsafe { core::ptr::read_volatile((address as usize + i) as *const u8) };
        }
        true
    }

    fn read_u32(&self, address: u64) -> Option<u32> {
        if !address.is_multiple_of(4) || !self.reaches(address, 4) {
            return None;
        }
        // SAFETY: as in `read`, and the address is aligned. A volatile read is
        // exactly one 32-bit load, which a device register needs.
        Some(unsafe { core::ptr::read_volatile(address as usize as *const u32) })
    }

    fn write_u32(&self, address: u64, value: u32) -> bool {
        if !address.is_multiple_of(4) || !self.reaches(address, 4) {
            return false;
        }
        // SAFETY: as in `read_u32`; `new`'s caller guarantees nothing else
        // uses the device.
        unsafe { core::ptr::write_volatile(address as usize as *mut u32, value) };
        true
    }
}

#[cfg(test)]
pub mod fake {
    //! Physical memory for tests: regions of bytes at chosen addresses, and
    //! nothing in between.

    use super::Physical;
    use std::cell::RefCell;

    #[derive(Default)]
    pub struct Memory {
        regions: RefCell<Vec<(u64, Vec<u8>)>>,
    }

    impl Memory {
        /// Puts `bytes` at `address`.
        pub fn place(&self, address: u64, bytes: &[u8]) {
            self.regions.borrow_mut().push((address, bytes.to_vec()));
        }

        fn with<T>(&self, address: u64, len: usize, f: impl FnOnce(&mut [u8]) -> T) -> Option<T> {
            let mut regions = self.regions.borrow_mut();
            let (start, bytes) = regions.iter_mut().find(|(start, bytes)| {
                address >= *start && address - *start + len as u64 <= bytes.len() as u64
            })?;
            let at = (address - *start) as usize;
            Some(f(&mut bytes[at..at + len]))
        }
    }

    impl Physical for Memory {
        fn read(&self, address: u64, out: &mut [u8]) -> bool {
            self.with(address, out.len(), |bytes| out.copy_from_slice(bytes))
                .is_some()
        }

        fn read_u32(&self, address: u64) -> Option<u32> {
            if !address.is_multiple_of(4) {
                return None;
            }
            self.with(address, 4, |bytes| {
                u32::from_le_bytes(bytes.try_into().unwrap())
            })
        }

        fn write_u32(&self, address: u64, value: u32) -> bool {
            address.is_multiple_of(4)
                && self
                    .with(address, 4, |bytes| {
                        bytes.copy_from_slice(&value.to_le_bytes())
                    })
                    .is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_keeps_reads_below_the_address_width() {
        // SAFETY: only `reaches` is called; nothing is read.
        let memory = unsafe { IdentityMapped::new(39) };
        assert!(memory.reaches(0x7fb7_d014, 36));
        assert!(memory.reaches((1 << 39) - 36, 36));
        assert!(!memory.reaches((1 << 39) - 35, 36));
        // Address zero is never a table, and an overflow is never reachable.
        assert!(!memory.reaches(0, 4));
        assert!(!memory.reaches(u64::MAX - 1, 4));
    }

    #[test]
    fn unaligned_register_access_is_refused_before_any_access() {
        // SAFETY: the addresses are refused before any access.
        let memory = unsafe { IdentityMapped::new(39) };
        assert_eq!(memory.read_u32(0xb000_0002), None);
        assert!(!memory.write_u32(0xb000_0001, 0));
        assert!(!memory.read(1 << 39, &mut [0; 4]));
    }

    #[test]
    fn a_wide_address_width_doesnt_overflow() {
        // SAFETY: nothing is read.
        let memory = unsafe { IdentityMapped::new(64) };
        assert_eq!(memory.limit, u64::MAX);
    }

    #[test]
    fn the_fake_reads_only_what_was_placed() {
        let memory = fake::Memory::default();
        memory.place(0x1000, &[1, 2, 3, 4, 5]);
        let mut out = [0; 3];
        assert!(memory.read(0x1002, &mut out));
        assert_eq!(out, [3, 4, 5]);
        assert!(!memory.read(0x1003, &mut out));
        assert_eq!(memory.read_u32(0x1000), Some(0x0403_0201));
        assert!(memory.write_u32(0x1000, 0xdead_beef));
        assert_eq!(memory.read_u32(0x1000), Some(0xdead_beef));
    }
}
