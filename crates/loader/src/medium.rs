//! The boot medium the loader came from, read for the kernel's slots
//! (docs/signed-boot.md): the disk it was loaded from (a stick, or QEMU's
//! FAT drive) through the Simple File System protocol, or the TFTP server
//! it was netbooted from through the PXE Base Code protocol, the same
//! server and the same files either way. Only before ExitBootServices.

use core::net::{IpAddr, Ipv4Addr};
use core::ptr::NonNull;

use governor_platform::paging::PAGE;
use uefi::boot::{self, AllocateType, MemoryType, ScopedProtocol};
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::file::{File, FileAttribute, FileMode, RegularFile};
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::proto::network::pxe::BaseCode;
use uefi::{CStr8, CStr16, Status};

/// The longest path the loader reads, with its terminating zero.
const PATH_MAX: usize = 64;

/// Where the loader came from.
pub enum Medium {
    Disk(ScopedProtocol<SimpleFileSystem>),
    Tftp {
        pxe: ScopedProtocol<BaseCode>,
        server: Ipv4Addr,
    },
    /// Neither: the loader's device offers no file system and no PXE.
    Neither,
}

/// What the medium was, for the lines printed after ExitBootServices.
#[derive(Clone, Copy)]
pub enum Description {
    Disk,
    Tftp(Ipv4Addr),
    Neither,
}

impl core::fmt::Display for Description {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Disk => write!(f, "the disk the loader came from"),
            Self::Tftp(ip) => write!(f, "the TFTP server at {ip}, which the loader came from"),
            Self::Neither => write!(f, "none: the loader's device has no files to read"),
        }
    }
}

/// Opens the medium the loader's own image was loaded from.
pub fn open() -> Medium {
    let Ok(image) = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()) else {
        return Medium::Neither;
    };
    let Some(device) = image.device() else {
        return Medium::Neither;
    };
    drop(image);
    if let Ok(fs) = boot::open_protocol_exclusive::<SimpleFileSystem>(device) {
        return Medium::Disk(fs);
    }
    if let Ok(pxe) = boot::open_protocol_exclusive::<BaseCode>(device) {
        let mode = pxe.mode();
        // The server that answered the DHCP request with the boot file: the
        // DHCP acknowledgement's server address, or a proxy DHCP offer's.
        // dnsmasq with TFTP on, and QEMU's user network, both fill it in.
        // An IPv6 boot isn't supported, so a packet is read as DHCPv4, and
        // only when the flags say it was received.
        let from = |received: bool, packet: &uefi::proto::network::pxe::Packet| {
            // SAFETY: every variant of the packet's union is plain bytes, so
            // any four of them are a valid address, received or not.
            let address = unsafe { packet.dhcpv4.bootp_si_addr };
            received.then_some(address).filter(|a| *a != [0; 4])
        };
        let server = from(mode.proxy_offer_received(), mode.proxy_offer())
            .or_else(|| from(mode.dhcp_ack_received(), mode.dhcp_ack()));
        if let Some(server) = server {
            return Medium::Tftp {
                pxe,
                server: Ipv4Addr::from(server),
            };
        }
    }
    Medium::Neither
}

impl Medium {
    pub fn describe(&self) -> Description {
        match self {
            Self::Disk(_) => Description::Disk,
            Self::Tftp { server, .. } => Description::Tftp(*server),
            Self::Neither => Description::Neither,
        }
    }

    /// Reads the file at `path` (with forward slashes, from the medium's
    /// root) into `buf`, and returns its length. None if it isn't there,
    /// can't be read, or is longer than `buf`.
    pub fn read_small(&mut self, path: &str, buf: &mut [u8]) -> Option<usize> {
        let size = self.size(path)?;
        let size = usize::try_from(size).ok().filter(|&s| s <= buf.len())?;
        self.read_exact(path, &mut buf[..size])?;
        Some(size)
    }

    /// Whether there's a file at `path`.
    pub fn exists(&mut self, path: &str) -> bool {
        self.size(path).is_some()
    }

    /// Reads the file at `path` into loader-data pages of its own, which
    /// nothing frees. None if it isn't there or can't be read whole.
    pub fn read_pages(&mut self, path: &str) -> Option<&'static [u8]> {
        let size = usize::try_from(self.size(path)?).ok()?;
        if size == 0 {
            return Some(&[]);
        }
        let pages = size.div_ceil(PAGE as usize);
        let base = boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
            .ok()
            .map(|p: NonNull<u8>| p.as_ptr())?;
        // SAFETY: the pages are ours, `pages` pages from base, and the
        // firmware's tables map them one to one; nothing else refers to them,
        // and nothing ever frees them, so the slice can be 'static.
        let buf = unsafe { core::slice::from_raw_parts_mut(base, size) };
        self.read_exact(path, buf)?;
        Some(buf)
    }

    fn size(&mut self, path: &str) -> Option<u64> {
        match self {
            Self::Disk(fs) => {
                let mut file = open_regular(fs, path)?;
                file.set_position(RegularFile::END_OF_FILE).ok()?;
                file.get_position().ok()
            }
            Self::Tftp { pxe, server } => {
                let mut name = [0; PATH_MAX];
                let name = tftp_name(path, &mut name)?;
                pxe.tftp_get_file_size(&IpAddr::V4(*server), name).ok()
            }
            Self::Neither => None,
        }
    }

    fn read_exact(&mut self, path: &str, buf: &mut [u8]) -> Option<()> {
        match self {
            Self::Disk(fs) => {
                let mut file = open_regular(fs, path)?;
                let mut done = 0;
                while done < buf.len() {
                    match file.read(&mut buf[done..]) {
                        Ok(0) | Err(_) => return None,
                        Ok(n) => done += n,
                    }
                }
                Some(())
            }
            Self::Tftp { pxe, server } => {
                let mut name = [0; PATH_MAX];
                let name = tftp_name(path, &mut name)?;
                let read = pxe
                    .tftp_read_file(&IpAddr::V4(*server), name, Some(buf))
                    .ok()?;
                (read == buf.len() as u64).then_some(())
            }
            Self::Neither => None,
        }
    }
}

/// Opens a regular file on the disk. A directory, or a file that isn't
/// there, is None.
fn open_regular(fs: &mut ScopedProtocol<SimpleFileSystem>, path: &str) -> Option<RegularFile> {
    let mut wide = [0_u16; PATH_MAX];
    let mut backslashed = [0_u8; PATH_MAX];
    let bytes = path.as_bytes();
    if bytes.len() >= PATH_MAX {
        return None;
    }
    for (to, &from) in backslashed.iter_mut().zip(bytes) {
        *to = if from == b'/' { b'\\' } else { from };
    }
    let text = core::str::from_utf8(&backslashed[..bytes.len()]).ok()?;
    let name = CStr16::from_str_with_buf(text, &mut wide).ok()?;
    let mut root = fs.open_volume().ok()?;
    match root.open(name, FileMode::Read, FileAttribute::empty()) {
        Ok(handle) => handle.into_regular_file(),
        Err(e) if e.status() == Status::NOT_FOUND => None,
        Err(_) => None,
    }
}

/// The path as a TFTP file name: the same bytes, zero-terminated.
fn tftp_name<'a>(path: &str, buf: &'a mut [u8; PATH_MAX]) -> Option<&'a CStr8> {
    let bytes = path.as_bytes();
    if bytes.len() >= PATH_MAX || bytes.contains(&0) {
        return None;
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    buf[bytes.len()] = 0;
    CStr8::from_bytes_with_nul(&buf[..=bytes.len()]).ok()
}
