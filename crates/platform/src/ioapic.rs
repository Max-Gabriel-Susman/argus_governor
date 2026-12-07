//! The I/O APIC, which turns device interrupt lines (GSIs) into interrupt
//! messages to a CPU.
//!
//! From Intel's 82093AA I/O APIC datasheet: two registers in memory, an index
//! (IOREGSEL) and a window (IOWIN), through which the ID, the version (with
//! the number of redirection entries) and one 64-bit redirection entry per
//! input are reached. Where each ISA IRQ arrives, and its polarity and
//! trigger mode, come from the MADT's interrupt source overrides (ACPI 6.5,
//! section 5.2.12.5, the MPS INTI flags).

/// The register at the I/O APIC's address that picks a register.
pub const IOREGSEL: u64 = 0x00;
/// The register 16 bytes on that reads and writes the picked one.
pub const IOWIN: u64 = 0x10;

const VERSION: u8 = 0x01;
const REDIRECTION_TABLE: u8 = 0x10;

/// Redirection entry bits.
const POLARITY_LOW: u64 = 1 << 13;
const TRIGGER_LEVEL: u64 = 1 << 15;
pub const ENTRY_MASKED: u64 = 1 << 16;

/// MPS INTI flags: polarity in bits 0 and 1, trigger mode in bits 2 and 3,
/// each 0 for "as the bus says", 1 for high or edge, 3 for low or level.
const INTI_POLARITY: u16 = 0b11;
const INTI_ACTIVE_LOW: u16 = 0b11;
const INTI_TRIGGER: u16 = 0b11 << 2;
const INTI_LEVEL: u16 = 0b11 << 2;

/// How the I/O APIC's two registers are reached.
pub trait Registers {
    fn read(&mut self, index: u8) -> u32;
    fn write(&mut self, index: u8, value: u32);
}

/// The two registers at `base`, identity-mapped and uncached.
pub struct Mmio {
    base: u64,
}

impl Mmio {
    /// # Safety
    ///
    /// `base` must be an I/O APIC's address, mapped uncached, and nothing
    /// else may use that I/O APIC while this exists.
    pub unsafe fn new(base: u64) -> Self {
        Self { base }
    }

    fn select(&mut self, index: u8) {
        // SAFETY: new()'s contract.
        unsafe {
            core::ptr::write_volatile((self.base + IOREGSEL) as usize as *mut u32, index.into())
        }
    }
}

impl Registers for Mmio {
    fn read(&mut self, index: u8) -> u32 {
        self.select(index);
        // SAFETY: new()'s contract.
        unsafe { core::ptr::read_volatile((self.base + IOWIN) as usize as *const u32) }
    }

    fn write(&mut self, index: u8, value: u32) {
        self.select(index);
        // SAFETY: new()'s contract.
        unsafe { core::ptr::write_volatile((self.base + IOWIN) as usize as *mut u32, value) }
    }
}

/// The redirection entry that delivers `vector` to the CPU with APIC ID
/// `destination` (physical mode, fixed delivery), with the polarity and
/// trigger mode the MPS INTI `flags` give. "As the bus says" is ISA's:
/// active high, edge-triggered.
pub fn redirection(vector: u8, flags: u16, destination: u8, masked: bool) -> u64 {
    let mut entry = u64::from(vector) | u64::from(destination) << 56;
    if flags & INTI_POLARITY == INTI_ACTIVE_LOW {
        entry |= POLARITY_LOW;
    }
    if flags & INTI_TRIGGER == INTI_LEVEL {
        entry |= TRIGGER_LEVEL;
    }
    if masked {
        entry |= ENTRY_MASKED;
    }
    entry
}

/// One I/O APIC.
pub struct IoApic<R: Registers> {
    regs: R,
    gsi_base: u32,
}

impl<R: Registers> IoApic<R> {
    /// The I/O APIC whose first input is GSI `gsi_base`, as the MADT says.
    pub fn new(regs: R, gsi_base: u32) -> Self {
        Self { regs, gsi_base }
    }

    /// How many inputs it has: the version register's maximum redirection
    /// entry, plus one.
    pub fn inputs(&mut self) -> u32 {
        ((self.regs.read(VERSION) >> 16) & 0xFF) + 1
    }

    /// Whether it routes `gsi`.
    pub fn routes(&mut self, gsi: u32) -> bool {
        gsi >= self.gsi_base && gsi - self.gsi_base < self.inputs()
    }

    /// Masks every input, as the node starts from.
    pub fn mask_all(&mut self) {
        for input in 0..self.inputs() {
            self.set_input(input, ENTRY_MASKED);
        }
    }

    /// Writes `entry` for `gsi`, which [`routes`](Self::routes) must
    /// accept. The high half goes first, so the entry only takes effect,
    /// whole, with the low half's mask bit.
    pub fn set(&mut self, gsi: u32, entry: u64) {
        self.set_input(gsi - self.gsi_base, entry);
    }

    /// Reads the entry for `gsi`.
    pub fn get(&mut self, gsi: u32) -> u64 {
        let index = REDIRECTION_TABLE + 2 * (gsi - self.gsi_base) as u8;
        u64::from(self.regs.read(index + 1)) << 32 | u64::from(self.regs.read(index))
    }

    fn set_input(&mut self, input: u32, entry: u64) {
        let index = REDIRECTION_TABLE + 2 * input as u8;
        self.regs.write(index + 1, (entry >> 32) as u32);
        self.regs.write(index, entry as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An I/O APIC's register file: 24 inputs, as QEMU's and the box's.
    struct Fake {
        registers: [u32; 0x40],
        writes: Vec<(u8, u32)>,
    }

    impl Fake {
        fn new() -> Self {
            let mut registers = [0; 0x40];
            registers[VERSION as usize] = 0x0017_0020;
            Self {
                registers,
                writes: Vec::new(),
            }
        }
    }

    impl Registers for Fake {
        fn read(&mut self, index: u8) -> u32 {
            self.registers[index as usize]
        }

        fn write(&mut self, index: u8, value: u32) {
            self.registers[index as usize] = value;
            self.writes.push((index, value));
        }
    }

    #[test]
    fn isa_defaults_are_edge_and_active_high() {
        assert_eq!(redirection(0x24, 0, 0, false), 0x24);
        assert_eq!(
            redirection(0x24, 0b0101, 0, false),
            0x24,
            "edge, high said outright"
        );
        assert_eq!(
            redirection(0x29, 0b1111, 0, false),
            0x29 | POLARITY_LOW | TRIGGER_LEVEL,
            "level, low, as PCI interrupts are"
        );
        assert_eq!(
            redirection(0x24, 0b1101, 0, false),
            0x24 | TRIGGER_LEVEL,
            "level, high, as QEMU's MADT has for IRQs 5, 9, 10 and 11"
        );
        assert_eq!(redirection(0x24, 0, 3, true), 0x24 | ENTRY_MASKED | 3 << 56);
    }

    #[test]
    fn inputs_and_ranges() {
        let mut ioapic = IoApic::new(Fake::new(), 24);
        assert_eq!(ioapic.inputs(), 24);
        assert!(!ioapic.routes(23));
        assert!(ioapic.routes(24));
        assert!(ioapic.routes(47));
        assert!(!ioapic.routes(48));
    }

    #[test]
    fn an_entry_goes_in_high_half_first() {
        let mut ioapic = IoApic::new(Fake::new(), 0);
        let entry = redirection(0x24, 0, 2, false);
        ioapic.set(4, entry);
        assert_eq!(ioapic.regs.writes, [(0x19, 0x0200_0000), (0x18, 0x24)]);
        assert_eq!(ioapic.get(4), entry);
    }

    #[test]
    fn mask_all_masks_every_input() {
        let mut ioapic = IoApic::new(Fake::new(), 0);
        ioapic.mask_all();
        for gsi in 0..24 {
            assert_eq!(ioapic.get(gsi), ENTRY_MASKED, "GSI {gsi}");
        }
    }
}
