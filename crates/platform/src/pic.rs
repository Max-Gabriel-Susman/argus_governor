//! The two 8259 interrupt controllers a PC still has, which the node keeps
//! out of the way: the I/O APIC routes the interrupts instead.
//!
//! From Intel's 8259A datasheet: a controller is set up by four
//! initialization words (ICW1 to ICW4) and then masked with OCW1. Masking
//! alone isn't enough, because a masked 8259 can still raise a spurious
//! interrupt at its base vector plus 7, and the firmware leaves the bases
//! at 0x08 and 0x70, where 0x08 is the double-fault vector. So the bases move
//! first, to vectors nothing else uses, and then both are masked.

/// The command and data ports of the first controller (IRQs 0 to 7) and the
/// second (IRQs 8 to 15), which cascades into the first's IRQ 2.
pub const MASTER_COMMAND: u16 = 0x20;
pub const MASTER_DATA: u16 = 0x21;
pub const SLAVE_COMMAND: u16 = 0xA0;
pub const SLAVE_DATA: u16 = 0xA1;

/// ICW1: initialize, edge-triggered, cascaded, ICW4 follows.
const ICW1_INIT: u8 = 0x11;
/// ICW3: the master has the slave on IRQ 2; the slave's cascade ID is 2.
const ICW3_MASTER: u8 = 1 << 2;
const ICW3_SLAVE: u8 = 2;
/// ICW4: 8086 mode, normal end of interrupt.
const ICW4_8086: u8 = 0x01;
/// OCW1: every IRQ masked.
const ALL_MASKED: u8 = 0xFF;

/// How the controllers' ports are written.
pub trait Ports {
    fn write(&mut self, port: u16, value: u8);
}

/// The real ports.
pub struct PortIo(());

impl PortIo {
    /// # Safety
    ///
    /// Only on a PC, which has the two 8259s at these ports, and with
    /// interrupts masked in the CPU while the controllers are reprogrammed.
    pub unsafe fn new() -> Self {
        Self(())
    }
}

impl Ports for PortIo {
    fn write(&mut self, port: u16, value: u8) {
        // SAFETY: new()'s contract: the ports are the 8259s'.
        unsafe { crate::port::outb(port, value) }
    }
}

/// Moves the controllers' vectors to `base` (IRQs 0 to 7) and `base + 8`
/// (IRQs 8 to 15), then masks every IRQ on both. `base` must be a multiple
/// of 8, as the 8259 takes only the top five bits.
pub fn remap_and_mask(ports: &mut impl Ports, base: u8) {
    debug_assert_eq!(base % 8, 0);
    ports.write(MASTER_COMMAND, ICW1_INIT);
    ports.write(SLAVE_COMMAND, ICW1_INIT);
    ports.write(MASTER_DATA, base);
    ports.write(SLAVE_DATA, base + 8);
    ports.write(MASTER_DATA, ICW3_MASTER);
    ports.write(SLAVE_DATA, ICW3_SLAVE);
    ports.write(MASTER_DATA, ICW4_8086);
    ports.write(SLAVE_DATA, ICW4_8086);
    ports.write(MASTER_DATA, ALL_MASKED);
    ports.write(SLAVE_DATA, ALL_MASKED);
}

/// The vectors a masked 8259 can still raise, as spurious interrupts, after
/// [`remap_and_mask`] with `base`: IRQ 7's and IRQ 15's.
pub fn spurious_vectors(base: u8) -> [u8; 2] {
    [base + 7, base + 15]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake(Vec<(u16, u8)>);

    impl Ports for Fake {
        fn write(&mut self, port: u16, value: u8) {
            self.0.push((port, value));
        }
    }

    #[test]
    fn the_init_sequence_ends_with_both_masked() {
        let mut ports = Fake::default();
        remap_and_mask(&mut ports, 0xE0);
        assert_eq!(
            ports.0,
            [
                (0x20, 0x11),
                (0xA0, 0x11),
                (0x21, 0xE0),
                (0xA1, 0xE8),
                (0x21, 0x04),
                (0xA1, 0x02),
                (0x21, 0x01),
                (0xA1, 0x01),
                (0x21, 0xFF),
                (0xA1, 0xFF),
            ]
        );
        assert_eq!(spurious_vectors(0xE0), [0xE7, 0xEF]);
    }
}
