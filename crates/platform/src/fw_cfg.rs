//! QEMU's firmware configuration device (fw_cfg), read through its I/O
//! ports: how a test hands the guest a setting without rebuilding it.
//!
//! `-fw_cfg name=opt/governor/fault,string=loader:ud` on QEMU's command line
//! makes a file the guest can read by name. The QEMU image reads that one to
//! pick a fault drill. Only the QEMU image looks: on the box the ports belong
//! to nothing we know of, so the hardware image never touches them.
//!
//! The interface is QEMU's `docs/specs/fw_cfg.rst`: on x86 the selector is a
//! 16-bit register at I/O port 0x510 and the data a byte register at 0x511;
//! selector 0x0000 reads the signature "QEMU", and selector 0x0019 the file
//! directory, a big-endian count followed by 64-byte entries (size, selector,
//! reserved, then a 56-byte name ending in a NUL).

/// The selector register's I/O port.
pub const SELECTOR_PORT: u16 = 0x510;
/// The data register's I/O port.
pub const DATA_PORT: u16 = 0x511;

const SIGNATURE: u16 = 0x0000;
const FILE_DIR: u16 = 0x0019;
const NAME_LEN: usize = 56;

/// The two registers, or a stand-in for them in the tests.
pub trait Registers {
    /// Selects an item; reads then start at its first byte.
    fn select(&mut self, key: u16);
    /// Reads the next byte of the selected item. Past its end, QEMU returns
    /// zeros.
    fn read_byte(&mut self) -> u8;
}

/// The device behind its registers.
pub struct FwCfg<R: Registers>(R);

impl<R: Registers> FwCfg<R> {
    /// The device, if its signature reads "QEMU".
    pub fn probe(mut registers: R) -> Option<Self> {
        registers.select(SIGNATURE);
        let mut signature = [0u8; 4];
        for byte in &mut signature {
            *byte = registers.read_byte();
        }
        (&signature == b"QEMU").then_some(Self(registers))
    }

    fn read(&mut self, out: &mut [u8]) {
        for byte in out {
            *byte = self.0.read_byte();
        }
    }

    /// Copies the file named `name` into `out`, and returns how many bytes
    /// it has (which may be more than fit; the rest is left unread). None if
    /// there's no such file.
    pub fn read_file(&mut self, name: &str, out: &mut [u8]) -> Option<usize> {
        self.0.select(FILE_DIR);
        let mut count = [0u8; 4];
        self.read(&mut count);
        let count = u32::from_be_bytes(count);
        let mut found = None;
        for _ in 0..count {
            let mut entry = [0u8; 8 + NAME_LEN];
            self.read(&mut entry);
            let size = u32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]);
            let key = u16::from_be_bytes([entry[4], entry[5]]);
            let raw = &entry[8..];
            let len = raw.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
            if &raw[..len] == name.as_bytes() {
                found = Some((key, size as usize));
                break;
            }
        }
        let (key, size) = found?;
        self.0.select(key);
        let take = size.min(out.len());
        self.read(&mut out[..take]);
        Some(size)
    }
}

/// The registers at their I/O ports.
pub struct PortIo(());

impl PortIo {
    /// # Safety
    ///
    /// Only under QEMU, where ports 0x510 and 0x511 are fw_cfg, and with
    /// nothing else selecting items at the same time.
    pub unsafe fn new() -> Self {
        Self(())
    }
}

impl Registers for PortIo {
    fn select(&mut self, key: u16) {
        // SAFETY: `new`'s caller guarantees the device is fw_cfg.
        unsafe { crate::port::outw(SELECTOR_PORT, key) };
    }

    fn read_byte(&mut self) -> u8 {
        // SAFETY: as above.
        unsafe { crate::port::inb(DATA_PORT) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fw_cfg with a signature and some files.
    struct Fake {
        items: Vec<(u16, Vec<u8>)>,
        selected: Vec<u8>,
        at: usize,
    }

    impl Fake {
        fn new(signature: &[u8], files: &[(&str, &[u8])]) -> Self {
            let mut dir = (files.len() as u32).to_be_bytes().to_vec();
            let mut items = vec![(SIGNATURE, signature.to_vec())];
            for (i, (name, data)) in files.iter().enumerate() {
                let key = 0x20 + i as u16;
                dir.extend((data.len() as u32).to_be_bytes());
                dir.extend(key.to_be_bytes());
                dir.extend([0, 0]);
                let mut raw = [0u8; NAME_LEN];
                raw[..name.len()].copy_from_slice(name.as_bytes());
                dir.extend(raw);
                items.push((key, data.to_vec()));
            }
            items.push((FILE_DIR, dir));
            Self {
                items,
                selected: Vec::new(),
                at: 0,
            }
        }
    }

    impl Registers for Fake {
        fn select(&mut self, key: u16) {
            self.selected = self
                .items
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, data)| data.clone())
                .unwrap_or_default();
            self.at = 0;
        }

        fn read_byte(&mut self) -> u8 {
            let byte = self.selected.get(self.at).copied().unwrap_or(0);
            self.at += 1;
            byte
        }
    }

    #[test]
    fn a_file_is_found_by_its_whole_name() {
        let fake = Fake::new(
            b"QEMU",
            &[
                ("etc/boot-fail-wait", b"\0\0\0\0"),
                ("opt/governor/fault", b"loader:ud"),
            ],
        );
        let mut cfg = FwCfg::probe(fake).expect("signature");
        let mut out = [0u8; 32];
        assert_eq!(cfg.read_file("opt/governor/fault", &mut out), Some(9));
        assert_eq!(&out[..9], b"loader:ud");
        assert_eq!(
            cfg.read_file("opt/governor", &mut out),
            None,
            "a prefix isn't a match"
        );
        assert_eq!(cfg.read_file("opt/governor/other", &mut out), None);
    }

    #[test]
    fn a_long_file_is_cut_to_the_buffer_and_reports_its_size() {
        let fake = Fake::new(b"QEMU", &[("opt/big", b"0123456789")]);
        let mut cfg = FwCfg::probe(fake).unwrap();
        let mut out = [0u8; 4];
        assert_eq!(cfg.read_file("opt/big", &mut out), Some(10));
        assert_eq!(&out, b"0123");
    }

    #[test]
    fn without_the_signature_there_is_no_device() {
        // Where nothing answers, ports read 0xFF.
        let fake = Fake::new(&[0xFF; 4], &[]);
        assert!(FwCfg::probe(fake).is_none());
    }

    #[test]
    fn a_name_filling_all_56_bytes_still_matches() {
        let name = "opt/".to_string() + &"x".repeat(52);
        let fake = Fake::new(b"QEMU", &[(&name, b"y")]);
        let mut cfg = FwCfg::probe(fake).unwrap();
        assert_eq!(cfg.read_file(&name, &mut [0u8; 1]), Some(1));
    }
}
