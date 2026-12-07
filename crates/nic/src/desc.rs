//! The igb family's advanced descriptors, 16 bytes each, as two
//! little-endian 64-bit words. QEMU's 82576 takes only advanced descriptors
//! for transmit, and the I210 takes them too, so the driver uses nothing
//! else.

/// One descriptor: two 64-bit words.
pub type Desc = [u64; 2];

/// A receive descriptor as the driver hands it over: the buffer's address,
/// and no header buffer.
pub fn rx_ready(buffer: u64) -> Desc {
    [buffer, 0]
}

/// What the device wrote back into a receive descriptor it filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxDone {
    pub length: u16,
    /// The packet ends in this descriptor (always, with buffers as big as
    /// the largest frame the receiver takes).
    pub end_of_packet: bool,
    /// The extended error bits, 0 for a good frame.
    pub errors: u16,
}

const RX_DD: u64 = 1 << 0;
const RX_EOP: u64 = 1 << 1;

/// The write-back, once the device has set the descriptor-done bit; `None`
/// while the descriptor is still the device's. The second word holds the
/// status and errors in bits 0 to 31 and the length in bits 32 to 47.
pub fn rx_done(desc: Desc) -> Option<RxDone> {
    let word = desc[1];
    if word & RX_DD == 0 {
        return None;
    }
    Some(RxDone {
        length: (word >> 32) as u16,
        end_of_packet: word & RX_EOP != 0,
        errors: ((word >> 20) & 0xFFF) as u16,
    })
}

/// The data descriptor's type and commands (cmd_type_len, bits 20 to 31).
pub const DTYP_DATA: u32 = 0x3 << 20;
pub const DTYP_CONTEXT: u32 = 0x2 << 20;
pub const DCMD_EOP: u32 = 1 << 24;
pub const DCMD_IFCS: u32 = 1 << 25;
pub const DCMD_RS: u32 = 1 << 27;
pub const DCMD_DEXT: u32 = 1 << 29;
/// Timestamp this frame when it leaves (IEEE 1588).
pub const MAC_TSTAMP: u32 = 1 << 19;
/// PAYLEN's place in olinfo_status.
pub const PAYLEN_SHIFT: u32 = 14;

/// A transmit data descriptor for one whole frame in one buffer: insert the
/// FCS, report status (the done bit), and timestamp it when `timestamp`.
pub fn tx_frame(buffer: u64, length: u16, timestamp: bool) -> Desc {
    let mut cmd_type_len =
        u32::from(length) | DTYP_DATA | DCMD_EOP | DCMD_IFCS | DCMD_RS | DCMD_DEXT;
    if timestamp {
        cmd_type_len |= MAC_TSTAMP;
    }
    let olinfo_status = u32::from(length) << PAYLEN_SHIFT;
    [
        buffer,
        u64::from(cmd_type_len) | (u64::from(olinfo_status) << 32),
    ]
}

/// A transmit context descriptor carrying a LaunchTime (the I210's), for
/// the data descriptor after it: the launch time sits where the 82576 keeps
/// its IPsec sequence seed, in the first word's high half.
pub fn tx_launch_context(launch: u32) -> Desc {
    [
        u64::from(launch & crate::ptp::LAUNCH_MASK) << 32,
        u64::from(DTYP_CONTEXT | DCMD_DEXT),
    ]
}

const TX_DD: u64 = 1 << 32;

/// Whether the device is done with a transmit descriptor: its status, in the
/// second word's high half, has the done bit.
pub fn tx_done(desc: Desc) -> bool {
    desc[1] & TX_DD != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_descriptor_says_its_length_twice_and_asks_for_status() {
        let [address, word] = tx_frame(0x1234_5000, 60, false);
        assert_eq!(address, 0x1234_5000);
        let cmd = word as u32;
        assert_eq!(cmd & 0xFFFF, 60);
        assert_eq!(cmd & (0xF << 20), DTYP_DATA);
        for bit in [DCMD_EOP, DCMD_IFCS, DCMD_RS, DCMD_DEXT] {
            assert_ne!(cmd & bit, 0);
        }
        assert_eq!(cmd & MAC_TSTAMP, 0);
        assert_eq!((word >> 32) as u32 >> PAYLEN_SHIFT, 60);
        assert!(!tx_done([address, word]));
        assert_ne!(tx_frame(0, 60, true)[1] as u32 & MAC_TSTAMP, 0);
    }

    #[test]
    fn a_receive_descriptor_is_the_device_s_until_its_done_bit() {
        assert_eq!(rx_done(rx_ready(0x8000)), None);
        let written = [0, (64u64 << 32) | RX_EOP | RX_DD];
        assert_eq!(
            rx_done(written),
            Some(RxDone {
                length: 64,
                end_of_packet: true,
                errors: 0
            })
        );
        let bad = [0, (64u64 << 32) | RX_EOP | RX_DD | (1 << 31)];
        assert_eq!(rx_done(bad).unwrap().errors, 0x800);
    }

    #[test]
    fn a_launch_context_keeps_the_time_to_its_25_bits() {
        let [first, second] = tx_launch_context(u32::MAX);
        assert_eq!(first >> 32, u64::from(crate::ptp::LAUNCH_MASK));
        assert_eq!(second as u32 & (0xF << 20), DTYP_CONTEXT);
    }
}
