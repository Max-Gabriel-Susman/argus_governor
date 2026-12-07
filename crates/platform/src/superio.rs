//! The watchdog in the box's Super I/O chip, a Nuvoton NCT6106D.
//!
//! The chip's configuration registers sit behind two I/O ports, an index and
//! a data port, at 0x2E and 0x2F or at 0x4E and 0x4F, as a pin strapped on
//! the board picks. Writing 0x87 twice to the index port opens them, 0xAA
//! closes them again; register 0x07 selects a logical device, and the
//! registers from 0x30 up belong to the device selected. Registers 0x20 and
//! 0x21 hold the chip's ID, which for the NCT6106D is 0xC450 once the low
//! three bits (the revision) are masked off.
//!
//! The watchdog (WDT1) is logical device 8. Bit 0 of its register 0x30
//! enables it; register 0xF0's bit 3 picks seconds or minutes as its unit;
//! 0xF1 is the count, 4 by default, and writing it starts the countdown
//! again, while 0 stops it; 0xF2 is its status, where bit 4 says it fired,
//! and bits 6 and 7 let a keyboard or mouse interrupt reset it. When it
//! fires, the chip drives its WDTO# pin, which the board's JWD1 jumper
//! connects to the reset line (or to an NMI, or to nothing). Only power-on
//! (PWROK) or the platform reset (LRESET#, the default) resets the
//! watchdog itself.
//!
//! Sources: Nuvoton's application note for the NCT6106D, NCT6104D and
//! NCT6102D (logical device 8, CR 30h bit 0, CR F0h bit 3, CR F1h and its
//! default, the reset sources); Linux's `w83627hf_wdt` driver, which drives
//! this family under the ID 0xC4 with the same three registers and gives
//! 0xF2's bits and that clearing 0xF0's bits 2 and 3 means seconds with the
//! keyboard unable to reset it; Linux's `nct6775` driver, for the chip ID
//! and its mask; and Supermicro's A2SAN-E manual, for JWD1. Nuvoton's full
//! datasheet isn't public, so the box's first run is the check of this.
//!
//! Like the other drivers here it's plain code over [`Ports`], and the
//! host's tests run it against a model of the chip.

use core::fmt;
use core::num::NonZeroU8;

/// The index ports the chip can answer at, in the order they're tried.
pub const CONFIG_PORTS: [u16; 2] = [0x2E, 0x4E];

/// The keys that open and close the configuration registers.
const ENTER: u8 = 0x87;
const EXIT: u8 = 0xAA;

/// Global registers.
const LOGICAL_DEVICE: u8 = 0x07;
const ID_HIGH: u8 = 0x20;
const ID_LOW: u8 = 0x21;

/// The NCT6106D's ID, with its revision bits masked off.
pub const NCT6106D_ID: u16 = 0xC450;
const ID_MASK: u16 = 0xFFF8;

/// The watchdog's logical device and its registers.
pub const WDT1: u8 = 8;
pub const ACTIVATE: u8 = 0x30;
pub const CONTROL: u8 = 0xF0;
pub const COUNT: u8 = 0xF1;
pub const STATUS: u8 = 0xF2;

/// In CONTROL: minutes rather than seconds (bit 3), and what Linux clears
/// with it so the keyboard can't reset the watchdog (bit 2).
const MINUTES: u8 = 1 << 3;
const KEYBOARD_RESET: u8 = 1 << 2;
/// In STATUS: it fired (bit 4); a keyboard or mouse interrupt resets it
/// (bits 6 and 7).
pub const FIRED: u8 = 1 << 4;
const KEYBOARD_INTERRUPT: u8 = 1 << 6;
const MOUSE_INTERRUPT: u8 = 1 << 7;

/// How the driver reaches the chip's two ports.
pub trait Ports {
    fn read(&mut self, port: u16) -> u8;
    fn write(&mut self, port: u16, value: u8);
}

/// The watchdog of an NCT6106D that answered at `index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nct6106d {
    index: u16,
}

/// What [`Nct6106d::arm`] found before it armed the watchdog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Armed {
    /// The status said it fired: the last reset was the watchdog's.
    pub fired_before: bool,
    /// The count the firmware left, 0 if it had the watchdog stopped.
    pub left_by_firmware: u8,
}

impl Nct6106d {
    /// The chip, if one answers with the NCT6106D's ID at one of
    /// [`CONFIG_PORTS`]. Opening the registers where nothing answers is
    /// harmless: the writes go nowhere and the ID reads as 0xFFFF.
    pub fn probe(ports: &mut impl Ports) -> Option<Self> {
        CONFIG_PORTS.into_iter().find_map(|index| {
            let chip = Self { index };
            chip.open(ports);
            let id = u16::from(chip.get(ports, ID_HIGH)) << 8 | u16::from(chip.get(ports, ID_LOW));
            chip.close(ports);
            (id & ID_MASK == NCT6106D_ID).then_some(chip)
        })
    }

    /// The index port it answered at.
    pub fn index_port(&self) -> u16 {
        self.index
    }

    /// Arms the watchdog for `seconds`: the device enabled, the unit set to
    /// seconds, the keyboard and mouse kept from resetting it, the status of
    /// an earlier firing read and cleared, and the count written, which
    /// starts the countdown. The control register's other bits stay as the
    /// firmware set them.
    pub fn arm(&self, ports: &mut impl Ports, seconds: NonZeroU8) -> Armed {
        self.open(ports);
        self.set(ports, LOGICAL_DEVICE, WDT1);
        let active = self.get(ports, ACTIVATE);
        self.set(ports, ACTIVATE, active | 1);
        let control = self.get(ports, CONTROL);
        self.set(ports, CONTROL, control & !(MINUTES | KEYBOARD_RESET));
        let status = self.get(ports, STATUS);
        self.set(
            ports,
            STATUS,
            status & !(FIRED | KEYBOARD_INTERRUPT | MOUSE_INTERRUPT),
        );
        let left_by_firmware = self.get(ports, COUNT);
        self.set(ports, COUNT, seconds.get());
        self.close(ports);
        Armed {
            fired_before: status & FIRED != 0,
            left_by_firmware,
        }
    }

    /// Starts the countdown again from `seconds`.
    pub fn feed(&self, ports: &mut impl Ports, seconds: NonZeroU8) {
        self.open(ports);
        self.set(ports, LOGICAL_DEVICE, WDT1);
        self.set(ports, COUNT, seconds.get());
        self.close(ports);
    }

    /// Stops the watchdog.
    pub fn stop(&self, ports: &mut impl Ports) {
        self.open(ports);
        self.set(ports, LOGICAL_DEVICE, WDT1);
        self.set(ports, COUNT, 0);
        self.close(ports);
    }

    fn open(&self, ports: &mut impl Ports) {
        ports.write(self.index, ENTER);
        ports.write(self.index, ENTER);
    }

    fn close(&self, ports: &mut impl Ports) {
        ports.write(self.index, EXIT);
    }

    fn get(&self, ports: &mut impl Ports, register: u8) -> u8 {
        ports.write(self.index, register);
        ports.read(self.index + 1)
    }

    fn set(&self, ports: &mut impl Ports, register: u8, value: u8) {
        ports.write(self.index, register);
        ports.write(self.index + 1, value);
    }
}

impl fmt::Display for Nct6106d {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the Super I/O's (NCT6106D at {:#x})", self.index)
    }
}

/// The ports themselves.
pub struct PortIo;

impl Ports for PortIo {
    fn read(&mut self, port: u16) -> u8 {
        // SAFETY: only the two configuration ports are read, and only while
        // the node owns the chip's configuration; a read of an absent port
        // gives 0xFF.
        unsafe { crate::port::inb(port) }
    }

    fn write(&mut self, port: u16, value: u8) {
        // SAFETY: as for read; with the registers closed, a write to the
        // data port does nothing.
        unsafe { crate::port::outb(port, value) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    /// A model of the chip's configuration registers at `index`: closed
    /// until two 0x87s in a row, the global registers, and each logical
    /// device's own.
    struct Chip {
        index: u16,
        id: u16,
        keys: u8,
        open: bool,
        selected: u8,
        pointer: u8,
        devices: BTreeMap<u8, BTreeMap<u8, u8>>,
        /// Every write to a device register, as (device, register, value).
        changes: Vec<(u8, u8, u8)>,
    }

    impl Chip {
        fn new(index: u16, id: u16) -> Self {
            let mut devices = BTreeMap::new();
            // The firmware's values: WDT1 off with its default count, the
            // unit in minutes, the keyboard allowed to reset it, an earlier
            // firing in the status; and a UART that mustn't be touched.
            devices.insert(
                WDT1,
                BTreeMap::from([(ACTIVATE, 0), (CONTROL, 0x0E), (COUNT, 4), (STATUS, 0xD0)]),
            );
            devices.insert(
                2,
                BTreeMap::from([(ACTIVATE, 1), (0x60, 0x03), (0x61, 0xF8)]),
            );
            Self {
                index,
                id,
                keys: 0,
                open: false,
                selected: 0,
                pointer: 0,
                devices,
                changes: Vec::new(),
            }
        }

        fn reg(&self, device: u8, register: u8) -> u8 {
            self.devices[&device].get(&register).copied().unwrap_or(0)
        }
    }

    impl Ports for Chip {
        fn read(&mut self, port: u16) -> u8 {
            if port != self.index + 1 || !self.open {
                return 0xFF;
            }
            match self.pointer {
                LOGICAL_DEVICE => self.selected,
                ID_HIGH => (self.id >> 8) as u8,
                ID_LOW => self.id as u8,
                r if r >= 0x30 => self.reg(self.selected, r),
                _ => 0,
            }
        }

        fn write(&mut self, port: u16, value: u8) {
            if port == self.index {
                if !self.open {
                    self.keys = if value == ENTER { self.keys + 1 } else { 0 };
                    self.open = self.keys >= 2;
                } else if value == EXIT {
                    self.open = false;
                    self.keys = 0;
                } else {
                    self.pointer = value;
                }
            } else if port == self.index + 1 && self.open {
                match self.pointer {
                    LOGICAL_DEVICE => self.selected = value,
                    r if r >= 0x30 => {
                        self.devices
                            .entry(self.selected)
                            .or_default()
                            .insert(r, value);
                        self.changes.push((self.selected, r, value));
                    }
                    _ => {}
                }
            }
        }
    }

    const FIVE: NonZeroU8 = NonZeroU8::new(5).unwrap();

    #[test]
    fn it_is_found_at_either_port_by_its_id_and_revision() {
        assert_eq!(
            Nct6106d::probe(&mut Chip::new(0x2E, 0xC452)).map(|c| c.index),
            Some(0x2E)
        );
        assert_eq!(
            Nct6106d::probe(&mut Chip::new(0x4E, 0xC450)).map(|c| c.index),
            Some(0x4E)
        );
        // Another Nuvoton chip, and nothing at all.
        assert_eq!(Nct6106d::probe(&mut Chip::new(0x2E, 0xC562)), None);
        assert_eq!(Nct6106d::probe(&mut Chip::new(0x2E, 0xFFFF)), None);
        struct Nothing;
        impl Ports for Nothing {
            fn read(&mut self, _: u16) -> u8 {
                0xFF
            }
            fn write(&mut self, _: u16, _: u8) {}
        }
        assert_eq!(Nct6106d::probe(&mut Nothing), None);
        let mut chip = Chip::new(0x2E, 0xC450);
        Nct6106d::probe(&mut chip).unwrap();
        assert!(!chip.open, "the registers are closed again after the probe");
        assert!(chip.changes.is_empty(), "the probe changes nothing");
    }

    #[test]
    fn arming_enables_it_in_seconds_clears_the_status_and_starts_the_count() {
        let mut chip = Chip::new(0x2E, 0xC450);
        let wdt = Nct6106d::probe(&mut chip).unwrap();
        let armed = wdt.arm(&mut chip, FIVE);
        assert_eq!(
            armed,
            Armed {
                fired_before: true,
                left_by_firmware: 4
            }
        );
        assert_eq!(chip.reg(WDT1, ACTIVATE) & 1, 1);
        assert_eq!(
            chip.reg(WDT1, CONTROL),
            0x02,
            "seconds, no keyboard reset, bit 1 kept"
        );
        assert_eq!(chip.reg(WDT1, STATUS), 0x00);
        assert_eq!(chip.reg(WDT1, COUNT), 5);
        assert!(!chip.open);
        let armed = wdt.arm(&mut chip, FIVE);
        assert!(!armed.fired_before, "the status was cleared");
    }

    #[test]
    fn feeding_writes_only_the_count_and_stopping_writes_zero() {
        let mut chip = Chip::new(0x4E, 0xC450);
        let wdt = Nct6106d::probe(&mut chip).unwrap();
        wdt.arm(&mut chip, FIVE);
        chip.changes.clear();
        wdt.feed(&mut chip, NonZeroU8::new(7).unwrap());
        assert_eq!(chip.changes, vec![(WDT1, COUNT, 7)]);
        wdt.stop(&mut chip);
        assert_eq!(chip.changes, vec![(WDT1, COUNT, 7), (WDT1, COUNT, 0)]);
        assert!(!chip.open);
    }

    proptest! {
        /// Whatever the firmware left and in whatever order the node arms,
        /// feeds and stops it, only logical device 8 changes, the registers
        /// end closed, and the count is the last one asked for.
        #[test]
        fn only_the_watchdog_changes(
            control in any::<u8>(),
            status in any::<u8>(),
            ops in proptest::collection::vec((0u8..3, 1u8..=255), 1..20),
        ) {
            let mut chip = Chip::new(0x2E, 0xC451);
            chip.devices.get_mut(&WDT1).unwrap().insert(CONTROL, control);
            chip.devices.get_mut(&WDT1).unwrap().insert(STATUS, status);
            let wdt = Nct6106d::probe(&mut chip).unwrap();
            let mut last = 4;
            for (op, n) in ops {
                let n = NonZeroU8::new(n).unwrap();
                match op {
                    0 => { wdt.arm(&mut chip, n); last = n.get(); }
                    1 => { wdt.feed(&mut chip, n); last = n.get(); }
                    _ => { wdt.stop(&mut chip); last = 0; }
                }
                prop_assert!(!chip.open);
            }
            prop_assert!(chip.changes.iter().all(|(device, _, _)| *device == WDT1));
            prop_assert_eq!(chip.reg(WDT1, COUNT), last);
            prop_assert_eq!(chip.reg(2, 0x60), 0x03);
        }
    }
}
