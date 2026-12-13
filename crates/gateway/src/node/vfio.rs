//! A PCI function's first memory region through VFIO, for the PSE's IPC
//! mailbox: the device opened the way Linux 5.15's group and container
//! interface has it (`Documentation/driver-api/vfio.rst`, "VFIO Usage
//! Example"), and its registers read and written with `pread` and `pwrite`
//! on the device's file descriptor, four bytes at a time. Nothing is
//! mapped, and nothing is mapped for DMA: the link only reads and writes
//! registers, so the container's IOMMU holds no mappings.
//!
//! The ioctl numbers and the structs are written out by hand from
//! `include/uapi/linux/vfio.h` as Linux 5.15 has it, Ubuntu 22.04's kernel,
//! and the tests check each struct's size and each field's offset against
//! that layout. Every VFIO ioctl is `_IO(VFIO_TYPE, VFIO_BASE + n)`, with
//! `VFIO_TYPE` the character `';'` and `VFIO_BASE` 100, and takes its
//! argument as a pointer or a plain integer.
//!
//! Opening the device makes `vfio-pci` reset it, and closing it resets it
//! again (`drivers/vfio/pci/vfio_pci_core.c`), unless the prepare step has
//! turned resets off. So the gateway opens it once, at its start, and keeps
//! it open: a read or write that fails is logged, not retried by opening
//! the device again.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

/// `VFIO_TYPE`, the ioctls' type: the character `';'`.
const VFIO_TYPE: u32 = b';' as u32;
/// `VFIO_BASE`, the first ioctl's number.
const VFIO_BASE: u32 = 100;

/// `_IO(type, nr)` on x86-64: no direction and no size, so the type in
/// bits 15 to 8 and the number in bits 7 to 0.
const fn io(nr: u32) -> u32 {
    (VFIO_TYPE << 8) | (VFIO_BASE + nr)
}

const VFIO_GET_API_VERSION: u32 = io(0);
const VFIO_CHECK_EXTENSION: u32 = io(1);
const VFIO_SET_IOMMU: u32 = io(2);
const VFIO_GROUP_GET_STATUS: u32 = io(3);
const VFIO_GROUP_SET_CONTAINER: u32 = io(4);
const VFIO_GROUP_GET_DEVICE_FD: u32 = io(6);
const VFIO_DEVICE_GET_INFO: u32 = io(7);
const VFIO_DEVICE_GET_REGION_INFO: u32 = io(8);

/// The API version `VFIO_GET_API_VERSION` returns.
const VFIO_API_VERSION: libc::c_int = 0;
/// The type 1 IOMMU, x86's.
const VFIO_TYPE1_IOMMU: libc::c_ulong = 1;
const VFIO_GROUP_FLAGS_VIABLE: u32 = 1 << 0;
const VFIO_DEVICE_FLAGS_PCI: u32 = 1 << 1;
const VFIO_REGION_INFO_FLAG_READ: u32 = 1 << 0;
const VFIO_REGION_INFO_FLAG_WRITE: u32 = 1 << 1;
/// `VFIO_PCI_BAR0_REGION_INDEX`: a PCI device's regions start with its
/// BARs, BAR0 first.
const BAR0: u32 = 0;

/// `struct vfio_group_status`.
#[repr(C)]
#[derive(Default)]
struct GroupStatus {
    argsz: u32,
    flags: u32,
}

/// `struct vfio_device_info`.
#[repr(C)]
#[derive(Default)]
struct DeviceInfo {
    argsz: u32,
    flags: u32,
    num_regions: u32,
    num_irqs: u32,
    cap_offset: u32,
}

/// `struct vfio_region_info`.
#[repr(C)]
#[derive(Default)]
struct RegionInfo {
    argsz: u32,
    flags: u32,
    index: u32,
    cap_offset: u32,
    size: u64,
    offset: u64,
}

/// How the link reaches the mailbox's registers, by their offset in the
/// block. The real one is [`Device`]; the tests use a fake.
pub trait Registers: Send {
    fn read(&mut self, offset: u64) -> io::Result<u32>;
    fn write(&mut self, offset: u64, value: u32) -> io::Result<()>;
}

/// A PCI function opened through VFIO, with its BAR0 region's place in the
/// device file. The container and the group stay open as long as the
/// device does: closing the group's file would end the device's.
pub struct Device {
    device: OwnedFd,
    /// Where BAR0 starts in the device's file.
    base: u64,
    /// BAR0's size.
    size: u64,
    _group: File,
    _container: File,
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn refused(message: String) -> io::Error {
    io::Error::other(message)
}

/// The IOMMU group of the PCI function at `sysfs`
/// (`/sys/bus/pci/devices/DDDD:BB:DD.F`): the number its `iommu_group`
/// link ends in.
pub fn group_of(sysfs: &Path) -> io::Result<u32> {
    let link = std::fs::read_link(sysfs.join("iommu_group"))?;
    link.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse().ok())
        .ok_or_else(|| refused(format!("{} isn't an IOMMU group", link.display())))
}

impl Device {
    /// Opens the PCI function `name` (`DDDD:BB:DD.F`), which must already
    /// be bound to `vfio-pci`, and finds its BAR0. `need` is how far into
    /// BAR0 the caller reads and writes, so a smaller region is refused
    /// here, not at the first access past its end.
    pub fn open(name: &str, need: u64) -> io::Result<Self> {
        let sysfs = Path::new("/sys/bus/pci/devices").join(name);
        let group = group_of(&sysfs)?;
        let container = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/vfio/vfio")?;
        let fd = container.as_raw_fd();
        // SAFETY: an ioctl with no argument, on a descriptor that's open.
        let version = check(unsafe { libc::ioctl(fd, VFIO_GET_API_VERSION as _) })?;
        if version != VFIO_API_VERSION {
            return Err(refused(format!("VFIO's API is version {version}, not 0")));
        }
        // SAFETY: as above, with an integer argument.
        if check(unsafe { libc::ioctl(fd, VFIO_CHECK_EXTENSION as _, VFIO_TYPE1_IOMMU) })? != 1 {
            return Err(refused("this kernel's VFIO has no type 1 IOMMU".into()));
        }

        let group_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/vfio/{group}"))?;
        let mut status = GroupStatus {
            argsz: size_of::<GroupStatus>() as u32,
            ..GroupStatus::default()
        };
        // SAFETY: `status` is a vfio_group_status with argsz set, and lives
        // through the call.
        check(unsafe {
            libc::ioctl(
                group_file.as_raw_fd(),
                VFIO_GROUP_GET_STATUS as _,
                &mut status as *mut GroupStatus,
            )
        })?;
        if status.flags & VFIO_GROUP_FLAGS_VIABLE == 0 {
            return Err(refused(format!(
                "IOMMU group {group} isn't viable: a device in it isn't bound to vfio-pci"
            )));
        }
        // SAFETY: the argument points to the container's descriptor, which
        // lives through the call.
        check(unsafe {
            libc::ioctl(
                group_file.as_raw_fd(),
                VFIO_GROUP_SET_CONTAINER as _,
                &fd as *const libc::c_int,
            )
        })?;
        // SAFETY: an integer argument, on a container with a group in it.
        check(unsafe { libc::ioctl(fd, VFIO_SET_IOMMU as _, VFIO_TYPE1_IOMMU) })?;

        let c_name =
            CString::new(name).map_err(|_| refused("a NUL in the device's name".into()))?;
        // SAFETY: the argument is a NUL-terminated string that outlives the
        // call. The ioctl returns a new descriptor, or a negative errno.
        let raw = check(unsafe {
            libc::ioctl(
                group_file.as_raw_fd(),
                VFIO_GROUP_GET_DEVICE_FD as _,
                c_name.as_ptr(),
            )
        })?;
        // SAFETY: the ioctl just returned this descriptor, and nothing else
        // owns it.
        let device = unsafe { OwnedFd::from_raw_fd(raw) };

        let mut info = DeviceInfo {
            argsz: size_of::<DeviceInfo>() as u32,
            ..DeviceInfo::default()
        };
        // SAFETY: `info` is a vfio_device_info with argsz set.
        check(unsafe {
            libc::ioctl(
                device.as_raw_fd(),
                VFIO_DEVICE_GET_INFO as _,
                &mut info as *mut DeviceInfo,
            )
        })?;
        if info.flags & VFIO_DEVICE_FLAGS_PCI == 0 || info.num_regions == 0 {
            return Err(refused(format!("{name} isn't a PCI device with a BAR0")));
        }
        let mut region = RegionInfo {
            argsz: size_of::<RegionInfo>() as u32,
            index: BAR0,
            ..RegionInfo::default()
        };
        // SAFETY: `region` is a vfio_region_info with argsz and index set.
        check(unsafe {
            libc::ioctl(
                device.as_raw_fd(),
                VFIO_DEVICE_GET_REGION_INFO as _,
                &mut region as *mut RegionInfo,
            )
        })?;
        let both = VFIO_REGION_INFO_FLAG_READ | VFIO_REGION_INFO_FLAG_WRITE;
        if region.flags & both != both {
            return Err(refused(format!(
                "{name}'s BAR0 can't be both read and written"
            )));
        }
        if region.size < need {
            return Err(refused(format!(
                "{name}'s BAR0 is {:#x} bytes; the link needs {need:#x}",
                region.size
            )));
        }
        Ok(Self {
            device,
            base: region.offset,
            size: region.size,
            _group: group_file,
            _container: container,
        })
    }

    /// The file offset of the register at `offset` in BAR0, if it's a
    /// whole aligned register inside it.
    fn at(&self, offset: u64) -> io::Result<libc::off_t> {
        if !offset.is_multiple_of(4) || offset + 4 > self.size {
            return Err(refused(format!("register {offset:#x} isn't in BAR0")));
        }
        libc::off_t::try_from(self.base + offset)
            .map_err(|_| refused(format!("register {offset:#x} is past a file offset")))
    }
}

impl Registers for Device {
    fn read(&mut self, offset: u64) -> io::Result<u32> {
        let at = self.at(offset)?;
        let mut bytes = [0u8; 4];
        // SAFETY: the buffer is 4 bytes and lives through the call.
        let n = unsafe { libc::pread(self.device.as_raw_fd(), bytes.as_mut_ptr().cast(), 4, at) };
        match n {
            4 => Ok(u32::from_ne_bytes(bytes)),
            n if n < 0 => Err(io::Error::last_os_error()),
            n => Err(refused(format!("read {n} of 4 bytes at {offset:#x}"))),
        }
    }

    fn write(&mut self, offset: u64, value: u32) -> io::Result<()> {
        let at = self.at(offset)?;
        let bytes = value.to_ne_bytes();
        // SAFETY: the buffer is 4 bytes and lives through the call.
        let n = unsafe { libc::pwrite(self.device.as_raw_fd(), bytes.as_ptr().cast(), 4, at) };
        match n {
            4 => Ok(()),
            n if n < 0 => Err(io::Error::last_os_error()),
            n => Err(refused(format!("wrote {n} of 4 bytes at {offset:#x}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    // The numbers below are Linux 5.15's include/uapi/linux/vfio.h, as
    // Ubuntu 22.04's linux-libc-dev installs it at /usr/include/linux/vfio.h.

    #[test]
    fn the_ioctl_numbers_are_the_uapi_headers() {
        assert_eq!(VFIO_GET_API_VERSION, 0x3B64);
        assert_eq!(VFIO_CHECK_EXTENSION, 0x3B65);
        assert_eq!(VFIO_SET_IOMMU, 0x3B66);
        assert_eq!(VFIO_GROUP_GET_STATUS, 0x3B67);
        assert_eq!(VFIO_GROUP_SET_CONTAINER, 0x3B68);
        assert_eq!(VFIO_GROUP_GET_DEVICE_FD, 0x3B6A);
        assert_eq!(VFIO_DEVICE_GET_INFO, 0x3B6B);
        assert_eq!(VFIO_DEVICE_GET_REGION_INFO, 0x3B6C);
    }

    #[test]
    fn vfio_group_status_has_the_uapi_layout() {
        assert_eq!(size_of::<GroupStatus>(), 8);
        assert_eq!(offset_of!(GroupStatus, argsz), 0);
        assert_eq!(offset_of!(GroupStatus, flags), 4);
    }

    #[test]
    fn vfio_device_info_has_the_uapi_layout() {
        assert_eq!(size_of::<DeviceInfo>(), 20);
        assert_eq!(offset_of!(DeviceInfo, argsz), 0);
        assert_eq!(offset_of!(DeviceInfo, flags), 4);
        assert_eq!(offset_of!(DeviceInfo, num_regions), 8);
        assert_eq!(offset_of!(DeviceInfo, num_irqs), 12);
        assert_eq!(offset_of!(DeviceInfo, cap_offset), 16);
    }

    #[test]
    fn vfio_region_info_has_the_uapi_layout() {
        assert_eq!(size_of::<RegionInfo>(), 32);
        assert_eq!(offset_of!(RegionInfo, argsz), 0);
        assert_eq!(offset_of!(RegionInfo, flags), 4);
        assert_eq!(offset_of!(RegionInfo, index), 8);
        assert_eq!(offset_of!(RegionInfo, cap_offset), 12);
        assert_eq!(offset_of!(RegionInfo, size), 16);
        assert_eq!(offset_of!(RegionInfo, offset), 24);
    }

    #[test]
    fn the_group_is_the_number_the_iommu_group_link_ends_in() {
        let dir = std::env::temp_dir().join(format!("governor-vfio-{}", std::process::id()));
        let device = dir.join("0000:00:1d.0");
        std::fs::create_dir_all(&device).unwrap();
        let link = device.join("iommu_group");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("../../../kernel/iommu_groups/14", &link).unwrap();
        assert_eq!(group_of(&device).unwrap(), 14);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("../../../kernel/iommu_groups/none", &link).unwrap();
        assert!(group_of(&device).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
