//! Loading the kernel: a static position-independent ELF, which the loader
//! carries inside itself, copies to wherever it got pages, and relocates.
//!
//! `x86_64-unknown-none` builds a static PIE: segments at addresses from 0,
//! and a table of `R_X86_64_RELATIVE` relocations, each saying "put the load
//! address plus this addend here", for every pointer the code keeps in data.
//! That's the one relocation type a static PIE has; anything else means the
//! file isn't what the loader expects, and it refuses it.
//!
//! The format is the System V ABI's ELF (the generic gABI: the file header,
//! program headers, PT_LOAD and PT_DYNAMIC, and DT_RELA, DT_RELASZ and
//! DT_RELAENT) and its AMD64 supplement (EM_X86_64, R_X86_64_RELATIVE). Plain
//! byte work, tested on the host against files built in the tests.

use core::fmt;

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const DT_NULL: u64 = 0;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_REL: u64 = 17;
const R_X86_64_RELATIVE: u32 = 8;
const RELA_SIZE: u64 = 24;
const PAGE: u64 = 4096;

/// Why a file can't be loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    /// Not a 64-bit little-endian x86-64 ELF executable, or too short.
    NotAnExecutable,
    /// A header or segment runs past the end of the file.
    Truncated,
    /// No PT_LOAD segments.
    NothingToLoad,
    /// The segments don't fit the space given for them.
    TooBig,
    /// A relocation of a type a static PIE shouldn't have.
    Relocation { kind: u32 },
    /// The dynamic section uses REL entries, which x86-64 doesn't.
    RelEntries,
    /// A relocation or the dynamic table points outside the image.
    OutOfImage,
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnExecutable => write!(f, "not a 64-bit x86-64 ELF executable"),
            Self::Truncated => write!(f, "the file is cut short"),
            Self::NothingToLoad => write!(f, "no loadable segments"),
            Self::TooBig => write!(f, "the segments don't fit"),
            Self::Relocation { kind } => {
                write!(f, "a relocation of type {kind}, not R_X86_64_RELATIVE")
            }
            Self::RelEntries => write!(f, "REL relocations, which x86-64 doesn't use"),
            Self::OutOfImage => write!(f, "a relocation outside the image"),
        }
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// One program header, the fields this needs.
#[derive(Clone, Copy)]
struct Segment {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    file_size: u64,
    memory_size: u64,
}

/// An ELF file that passed the header checks.
pub struct Elf<'a> {
    file: &'a [u8],
    entry: u64,
    phoff: usize,
    phentsize: usize,
    phnum: usize,
}

/// What loading produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loaded {
    /// The entry point's address, at the load address.
    pub entry: u64,
    /// How many relocations were applied.
    pub relocations: usize,
}

impl<'a> Elf<'a> {
    /// Checks the file header: ELF magic, 64-bit, little-endian, x86-64, an
    /// executable or a position-independent one.
    pub fn parse(file: &'a [u8]) -> Result<Self, ElfError> {
        let bad = ElfError::NotAnExecutable;
        if file.get(..4) != Some(b"\x7fELF") || file.get(4) != Some(&2) || file.get(5) != Some(&1) {
            return Err(bad);
        }
        let kind = u16_at(file, 16).ok_or(bad)?;
        let machine = u16_at(file, 18).ok_or(bad)?;
        if !(kind == 2 || kind == 3) || machine != 0x3E {
            return Err(bad);
        }
        let elf = Self {
            file,
            entry: u64_at(file, 24).ok_or(bad)?,
            phoff: usize::try_from(u64_at(file, 32).ok_or(bad)?).map_err(|_| bad)?,
            phentsize: u16_at(file, 54).ok_or(bad)?.into(),
            phnum: u16_at(file, 56).ok_or(bad)?.into(),
        };
        if elf.phentsize < 56 {
            return Err(bad);
        }
        let end = elf
            .phnum
            .checked_mul(elf.phentsize)
            .and_then(|n| n.checked_add(elf.phoff));
        if end.is_none_or(|end| end > file.len()) {
            return Err(ElfError::Truncated);
        }
        Ok(elf)
    }

    fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        (0..self.phnum).map(move |i| {
            let at = self.phoff + i * self.phentsize;
            let f = self.file;
            // parse() checked that every header is inside the file.
            Segment {
                kind: u32_at(f, at).unwrap_or(0),
                flags: u32_at(f, at + 4).unwrap_or(0),
                offset: u64_at(f, at + 8).unwrap_or(0),
                vaddr: u64_at(f, at + 16).unwrap_or(0),
                file_size: u64_at(f, at + 32).unwrap_or(0),
                memory_size: u64_at(f, at + 40).unwrap_or(0),
            }
        })
    }

    /// How many bytes the loaded image spans: from the lowest PT_LOAD
    /// address to the end of the highest, rounded up to a 4 KiB page.
    pub fn span(&self) -> Result<u64, ElfError> {
        let (low, high) = self.bounds()?;
        Ok((high - low).next_multiple_of(PAGE))
    }

    fn bounds(&self) -> Result<(u64, u64), ElfError> {
        let mut bounds: Option<(u64, u64)> = None;
        for s in self.segments().filter(|s| s.kind == PT_LOAD) {
            let end = s.vaddr.checked_add(s.memory_size).ok_or(ElfError::TooBig)?;
            if s.file_size > s.memory_size {
                return Err(ElfError::Truncated);
            }
            bounds = Some(match bounds {
                None => (s.vaddr, end),
                Some((low, high)) => (low.min(s.vaddr), high.max(end)),
            });
        }
        // From the page the lowest segment starts in, so each segment keeps
        // its offset within its page wherever the image goes.
        bounds
            .map(|(low, high)| (low & !(PAGE - 1), high))
            .ok_or(ElfError::NothingToLoad)
    }

    /// Calls `f` with the pages, once loaded at `base`, of each segment that
    /// holds code (PF_X), so only those are mapped executable.
    pub fn code_pages(&self, base: u64, mut f: impl FnMut(u64, u64)) -> Result<(), ElfError> {
        let (low, _) = self.bounds()?;
        let bias = base.wrapping_sub(low);
        for s in self
            .segments()
            .filter(|s| s.kind == PT_LOAD && s.flags & PF_X != 0)
        {
            let start = bias.wrapping_add(s.vaddr) & !(PAGE - 1);
            let end = bias
                .wrapping_add(s.vaddr + s.memory_size)
                .next_multiple_of(PAGE);
            f(start, end);
        }
        Ok(())
    }

    /// Copies the segments into `image`, which will run at address `base`,
    /// zeroes the rest, and applies the relocations.
    pub fn load(&self, image: &mut [u8], base: u64) -> Result<Loaded, ElfError> {
        let (low, high) = self.bounds()?;
        if high - low > image.len() as u64 {
            return Err(ElfError::TooBig);
        }
        image.fill(0);
        for s in self.segments().filter(|s| s.kind == PT_LOAD) {
            let from = usize::try_from(s.offset).map_err(|_| ElfError::Truncated)?;
            let len = usize::try_from(s.file_size).map_err(|_| ElfError::Truncated)?;
            let bytes = from
                .checked_add(len)
                .and_then(|end| self.file.get(from..end))
                .ok_or(ElfError::Truncated)?;
            let to = (s.vaddr - low) as usize;
            image[to..to + len].copy_from_slice(bytes);
        }
        // The image's address for virtual address 0: what each relocation's
        // addend, and the entry point, are relative to.
        let bias = base.wrapping_sub(low);
        let relocations = match self.segments().find(|s| s.kind == PT_DYNAMIC) {
            Some(dynamic) => relocate(image, low, bias, dynamic)?,
            None => 0,
        };
        Ok(Loaded {
            entry: bias.wrapping_add(self.entry),
            relocations,
        })
    }
}

/// Applies the RELA table the dynamic section names, reading both from the
/// loaded image.
fn relocate(image: &mut [u8], low: u64, bias: u64, dynamic: Segment) -> Result<usize, ElfError> {
    let length = image.len();
    let at = |vaddr: u64| -> Result<usize, ElfError> {
        vaddr
            .checked_sub(low)
            .and_then(|o| usize::try_from(o).ok())
            .filter(|&o| o <= length)
            .ok_or(ElfError::OutOfImage)
    };
    let (mut rela, mut size, mut entry_size) = (None, 0, RELA_SIZE);
    let start = at(dynamic.vaddr)?;
    let mut i = 0;
    loop {
        let entry = start + i * 16;
        let (Some(tag), Some(value)) = (u64_at(image, entry), u64_at(image, entry + 8)) else {
            return Err(ElfError::OutOfImage);
        };
        match tag {
            DT_NULL => break,
            DT_RELA => rela = Some(value),
            DT_RELASZ => size = value,
            DT_RELAENT => entry_size = value,
            DT_REL => return Err(ElfError::RelEntries),
            _ => {}
        }
        i += 1;
    }
    let Some(rela) = rela else {
        return Ok(0);
    };
    if entry_size != RELA_SIZE {
        return Err(ElfError::OutOfImage);
    }
    let table = at(rela)?;
    let count = usize::try_from(size / RELA_SIZE).map_err(|_| ElfError::OutOfImage)?;
    for n in 0..count {
        let entry = table + n * RELA_SIZE as usize;
        let (Some(offset), Some(info), Some(addend)) = (
            u64_at(image, entry),
            u64_at(image, entry + 8),
            u64_at(image, entry + 16),
        ) else {
            return Err(ElfError::OutOfImage);
        };
        let kind = info as u32;
        if kind != R_X86_64_RELATIVE {
            return Err(ElfError::Relocation { kind });
        }
        let place = at(offset)?;
        let slot = image
            .get_mut(place..place + 8)
            .ok_or(ElfError::OutOfImage)?;
        slot.copy_from_slice(&bias.wrapping_add(addend).to_le_bytes());
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A static PIE with one code segment, one data segment holding a pointer
    /// and some .bss, a dynamic section and its RELA table.
    struct Builder {
        relocations: Vec<(u64, u32, u64)>,
        kind: u16,
    }

    impl Builder {
        fn new() -> Self {
            Self {
                relocations: vec![(0x2000, R_X86_64_RELATIVE, 0x1010)],
                kind: 3,
            }
        }

        /// Code at 0x1000 (file offset 0x1000, 16 bytes); data at 0x2000
        /// (file offset 0x2000): the pointer, then the dynamic section at
        /// 0x2010 and the RELA table at 0x2060; 0x200 bytes in memory, the
        /// rest .bss.
        fn build(&self) -> Vec<u8> {
            let mut f = vec![0u8; 0x2100];
            f[..4].copy_from_slice(b"\x7fELF");
            f[4] = 2;
            f[5] = 1;
            f[6] = 1;
            f[16..18].copy_from_slice(&self.kind.to_le_bytes());
            f[18..20].copy_from_slice(&0x3Eu16.to_le_bytes());
            f[24..32].copy_from_slice(&0x1004u64.to_le_bytes());
            f[32..40].copy_from_slice(&64u64.to_le_bytes());
            f[54..56].copy_from_slice(&56u16.to_le_bytes());
            f[56..58].copy_from_slice(&3u16.to_le_bytes());
            let mut ph = |i: usize,
                          kind: u32,
                          flags: u32,
                          offset: u64,
                          vaddr: u64,
                          file: u64,
                          memory: u64| {
                let at = 64 + i * 56;
                f[at..at + 4].copy_from_slice(&kind.to_le_bytes());
                f[at + 4..at + 8].copy_from_slice(&flags.to_le_bytes());
                f[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
                f[at + 16..at + 24].copy_from_slice(&vaddr.to_le_bytes());
                f[at + 32..at + 40].copy_from_slice(&file.to_le_bytes());
                f[at + 40..at + 48].copy_from_slice(&memory.to_le_bytes());
            };
            // Code is R and X (5), data R and W (6).
            ph(0, PT_LOAD, 5, 0x1000, 0x1000, 0x10, 0x10);
            ph(1, PT_LOAD, 6, 0x2000, 0x2000, 0x100, 0x200);
            ph(2, PT_DYNAMIC, 6, 0x2010, 0x2010, 0x50, 0x50);
            f[0x1000..0x1010].copy_from_slice(b"code code code!!");
            let dynamic = [
                (DT_RELA, 0x2060),
                (DT_RELASZ, 24 * self.relocations.len() as u64),
                (DT_RELAENT, 24),
                (DT_NULL, 0),
            ];
            for (i, (tag, value)) in dynamic.iter().enumerate() {
                let at = 0x2010 + i * 16;
                f[at..at + 8].copy_from_slice(&tag.to_le_bytes());
                f[at + 8..at + 16].copy_from_slice(&value.to_le_bytes());
            }
            for (i, &(offset, kind, addend)) in self.relocations.iter().enumerate() {
                let at = 0x2060 + i * 24;
                f[at..at + 8].copy_from_slice(&offset.to_le_bytes());
                f[at + 8..at + 16].copy_from_slice(&u64::from(kind).to_le_bytes());
                f[at + 16..at + 24].copy_from_slice(&addend.to_le_bytes());
            }
            f[0x20F0] = 0xAA; // past the segment's file size: must not load
            f
        }
    }

    #[test]
    fn segments_land_relative_to_the_lowest_and_pointers_are_moved() {
        let file = Builder::new().build();
        let elf = Elf::parse(&file).unwrap();
        assert_eq!(elf.span().unwrap(), 0x2000, "0x1000 to 0x2200, rounded up");
        let mut image = vec![0xFFu8; 0x2000];
        let base = 0x7E00_0000;
        let loaded = elf.load(&mut image, base).unwrap();
        // The lowest segment, at 0x1000, is at the base.
        assert_eq!(&image[..16], b"code code code!!");
        assert_eq!(loaded.entry, base + 4, "the entry, 0x1004, moves with it");
        assert_eq!(loaded.relocations, 1);
        let pointer = u64::from_le_bytes(image[0x1000..0x1008].try_into().unwrap());
        assert_eq!(
            pointer,
            base - 0x1000 + 0x1010,
            "the pointer now points at the code's 0x1010"
        );
        assert!(
            image[0x1100..0x1200].iter().all(|&b| b == 0),
            ".bss is zeroed"
        );
        assert!(
            image[0x10..0x1000].iter().all(|&b| b == 0),
            "the gap is zeroed"
        );
    }

    #[test]
    fn only_the_code_segment_is_executable() {
        let file = Builder::new().build();
        let mut pages = Vec::new();
        Elf::parse(&file)
            .unwrap()
            .code_pages(0x7E00_0000, |start, end| pages.push((start, end)))
            .unwrap();
        assert_eq!(
            pages,
            [(0x7E00_0000, 0x7E00_1000)],
            "the code's page, and not the data's"
        );
    }

    #[test]
    fn a_lowest_segment_off_a_page_keeps_its_place_in_the_page() {
        let mut file = Builder::new().build();
        // The code segment at 0x1800, still at file offset 0x1000.
        file[64 + 16..64 + 24].copy_from_slice(&0x1800u64.to_le_bytes());
        let elf = Elf::parse(&file).unwrap();
        let mut image = vec![0u8; 0x2000];
        elf.load(&mut image, 0x10_0000).unwrap();
        assert_eq!(&image[0x800..0x810], b"code code code!!");
    }

    #[test]
    fn another_relocation_type_is_refused() {
        let mut b = Builder::new();
        b.relocations.push((0x2008, 1, 0)); // R_X86_64_64, which needs a symbol
        let file = b.build();
        let mut image = vec![0u8; 0x2000];
        assert_eq!(
            Elf::parse(&file).unwrap().load(&mut image, 0x1000),
            Err(ElfError::Relocation { kind: 1 })
        );
    }

    #[test]
    fn a_relocation_outside_the_image_is_refused() {
        let mut b = Builder::new();
        b.relocations[0].0 = 0x9000;
        let file = b.build();
        let mut image = vec![0u8; 0x2000];
        assert_eq!(
            Elf::parse(&file).unwrap().load(&mut image, 0x1000),
            Err(ElfError::OutOfImage)
        );
    }

    #[test]
    fn a_small_image_is_refused() {
        let file = Builder::new().build();
        let mut image = vec![0u8; 0x1000];
        assert_eq!(
            Elf::parse(&file).unwrap().load(&mut image, 0x1000),
            Err(ElfError::TooBig)
        );
    }

    #[test]
    fn only_x86_64_executables_parse() {
        let good = Builder::new().build();
        let mut wrong_machine = good.clone();
        wrong_machine[18] = 0xB7; // AArch64
        assert!(Elf::parse(&wrong_machine).is_err());
        let mut object = good.clone();
        object[16] = 1; // ET_REL
        assert!(Elf::parse(&object).is_err());
        let mut b = Builder::new();
        b.kind = 2;
        assert!(Elf::parse(&b.build()).is_ok(), "ET_EXEC loads too");
        assert!(Elf::parse(&good[..40]).is_err());
        assert_eq!(Elf::parse(&good[..100]).err(), Some(ElfError::Truncated));
        assert!(Elf::parse(b"").is_err());
    }
}
