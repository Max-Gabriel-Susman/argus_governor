//! IEEE 1588 on the igb family, with no I/O: which frames the receiver
//! timestamps, what a PTP version 2 header says, and the I210's LaunchTime,
//! which sends a frame when SYSTIM reaches a set time.
//!
//! What QEMU's 82576 models: SYSTIM from TIMINCA, a transmit timestamp for a
//! frame whose descriptor asks for one, and a receive timestamp for a layer
//! 2 PTP version 2 frame matching an ethertype filter with its 1588 bit and
//! TSYNCRXCFG's message type. It has no LaunchTime, which is the I210's
//! alone, so that part is checked here and on the box (docs/nic.md).

use crate::regs::{self, dctl, etqf, tqavcc, tqavctrl, tsync};
use crate::steps::Step;

/// PTP over Ethernet (IEEE 1588 annex F).
pub const ETHERTYPE: u16 = 0x88F7;
/// The multicast address PTP's messages go to, other than peer delay's.
pub const MULTICAST: [u8; 6] = [0x01, 0x1B, 0x19, 0x00, 0x00, 0x00];
/// An Ethernet header's length, where the PTP header starts.
pub const ETHERNET_HEADER: usize = 14;
/// A PTP version 2 header's length.
pub const HEADER: usize = 34;

/// PTP version 2 message types.
pub mod message {
    pub const SYNC: u8 = 0x0;
    pub const DELAY_REQ: u8 = 0x1;
    pub const FOLLOW_UP: u8 = 0x8;
    pub const DELAY_RESP: u8 = 0x9;
}

/// What a PTP version 2 header over Ethernet says that the driver uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub message_type: u8,
    pub sequence_id: u16,
    /// The sending port's clock identity, 8 bytes, and port number.
    pub clock_identity: [u8; 8],
    pub port: u16,
}

/// The PTP header in `frame`, if it is an untagged PTP version 2 frame.
pub fn header(frame: &[u8]) -> Option<Header> {
    if frame.len() < ETHERNET_HEADER + HEADER {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != ETHERTYPE {
        return None;
    }
    let ptp = &frame[ETHERNET_HEADER..];
    if ptp[1] & 0x0F != 2 {
        return None;
    }
    let mut clock_identity = [0u8; 8];
    clock_identity.copy_from_slice(&ptp[20..28]);
    Some(Header {
        message_type: ptp[0] & 0x0F,
        sequence_id: u16::from_be_bytes([ptp[30], ptp[31]]),
        clock_identity,
        port: u16::from_be_bytes([ptp[28], ptp[29]]),
    })
}

/// Writes a PTP version 2 header for a message of `message_type` and
/// `length` bytes (header and body) into `ptp`, which must hold at least
/// the header. The timestamps in the body are the caller's.
pub fn write_header(
    ptp: &mut [u8],
    message_type: u8,
    length: u16,
    clock_identity: [u8; 8],
    port: u16,
    sequence_id: u16,
) {
    ptp[..HEADER].fill(0);
    ptp[0] = message_type & 0x0F;
    ptp[1] = 2;
    ptp[2..4].copy_from_slice(&length.to_be_bytes());
    ptp[20..28].copy_from_slice(&clock_identity);
    ptp[28..30].copy_from_slice(&port.to_be_bytes());
    ptp[30..32].copy_from_slice(&sequence_id.to_be_bytes());
    // logMessageInterval: 0x7F, "not used", for anything but announce and
    // sync.
    ptp[33] = 0x7F;
}

/// The first octet of flagField: a two-step clock, whose Sync is followed
/// by a Follow_Up with the time it left.
pub const TWO_STEP: u8 = 0x02;
/// controlField's values (deprecated in version 2, but still set).
pub mod control {
    pub const SYNC: u8 = 0;
    pub const FOLLOW_UP: u8 = 2;
}
/// A timestamp in a message body: 48 bits of seconds and 32 of nanoseconds.
pub const TIMESTAMP: usize = 10;
/// A Sync or a Follow_Up: the header and one timestamp.
pub const SYNC_LENGTH: u16 = (HEADER + TIMESTAMP) as u16;

/// Writes `ns` as a PTP timestamp into the first ten bytes of `out`.
pub fn write_timestamp(out: &mut [u8], ns: u64) {
    let seconds = ns / 1_000_000_000;
    let nanoseconds = (ns % 1_000_000_000) as u32;
    out[..6].copy_from_slice(&seconds.to_be_bytes()[2..]);
    out[6..10].copy_from_slice(&nanoseconds.to_be_bytes());
}

/// Reads a PTP timestamp from the first ten bytes of `bytes`, as
/// nanoseconds.
pub fn read_timestamp(bytes: &[u8]) -> u64 {
    let mut seconds = [0u8; 8];
    seconds[2..].copy_from_slice(&bytes[..6]);
    let nanoseconds = u32::from_be_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
    u64::from_be_bytes(seconds) * 1_000_000_000 + u64::from(nanoseconds)
}

/// A port's clock identity from its MAC address, as IEEE 1588-2008 7.5.2.2.2
/// builds an EUI-64 from an EUI-48: FF FE in the middle.
pub fn clock_identity(mac: [u8; 6]) -> [u8; 8] {
    [mac[0], mac[1], mac[2], 0xFF, 0xFE, mac[3], mac[4], mac[5]]
}

/// The receive side's 1588 registers: timestamp layer 2 PTP version 2
/// frames of `message_type`, which ethertype filter 0 picks out.
pub fn rx_timestamp_steps(message_type: u8) -> [Step; 3] {
    [
        Step::Write {
            offset: regs::ETQF0,
            value: u32::from(ETHERTYPE) | etqf::FILTER_ENABLE | etqf::TIMESTAMP_1588,
        },
        Step::Write {
            offset: regs::TSYNCRXCFG,
            value: u32::from(message_type) << tsync::RXCFG_MSGT_SHIFT,
        },
        Step::Write {
            offset: regs::TSYNCRXCTL,
            value: tsync::ENABLED | tsync::RX_TYPE_L2_V2,
        },
    ]
}

/// The transmit side's: timestamp frames whose descriptor asks.
pub const TX_TIMESTAMP_STEPS: [Step; 1] = [Step::Write {
    offset: regs::TSYNCTXCTL,
    value: tsync::ENABLED,
}];

// ---- LaunchTime (the I210) ---------------------------------------------------

/// A launch time is the nanoseconds within SYSTIM's current second, in units
/// of 32 ns, in 25 bits: 999,999,999 / 32 fits.
pub const LAUNCH_UNIT_NS: u64 = 32;
pub const LAUNCH_MASK: u32 = (1 << 25) - 1;

/// How far ahead a launch may be set: the field holds only the time within
/// a second, so a launch more than half a second away could be taken for
/// one in the past. Our rule, kept well inside the field.
pub const LAUNCH_HORIZON_NS: u64 = 500_000_000;
/// How long before its launch time the I210 fetches a frame, in 32 ns
/// units: TQAVCTRL's fetch time delta, set to its largest, about 2.1 ms. A
/// launch closer than that can't be fetched in time.
pub const FETCH_DELTA: u32 = 0xFFFF;
pub const FETCH_DELTA_NS: u64 = FETCH_DELTA as u64 * LAUNCH_UNIT_NS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchProblem {
    /// Too soon: the frame couldn't be fetched before its time.
    TooSoon { ahead_ns: u64 },
    /// Further ahead than the horizon.
    TooFar { ahead_ns: u64 },
}

impl core::fmt::Display for LaunchProblem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            LaunchProblem::TooSoon { ahead_ns } => write!(
                f,
                "a launch {ahead_ns} ns ahead is too soon: the I210 fetches frames {FETCH_DELTA_NS} ns ahead"
            ),
            LaunchProblem::TooFar { ahead_ns } => write!(
                f,
                "a launch {ahead_ns} ns ahead is past the {LAUNCH_HORIZON_NS} ns horizon"
            ),
        }
    }
}

/// The launch field for a frame to leave at `at_ns`, SYSTIM's time in
/// nanoseconds (seconds times 10^9 plus nanoseconds), when it reads `now_ns`.
pub fn launch_field(at_ns: u64, now_ns: u64) -> Result<u32, LaunchProblem> {
    let ahead_ns = at_ns.saturating_sub(now_ns);
    if ahead_ns <= FETCH_DELTA_NS {
        return Err(LaunchProblem::TooSoon { ahead_ns });
    }
    if ahead_ns > LAUNCH_HORIZON_NS {
        return Err(LaunchProblem::TooFar { ahead_ns });
    }
    Ok(((at_ns % 1_000_000_000) / LAUNCH_UNIT_NS) as u32 & LAUNCH_MASK)
}

/// When a launch field fires, given SYSTIM's time when it was set: the first
/// time after `set_at_ns` whose part within the second, in 32 ns units,
/// equals the field. What the I210 does, as a model to check the field
/// against.
pub fn launch_moment(field: u32, set_at_ns: u64) -> u64 {
    let second = set_at_ns - set_at_ns % 1_000_000_000;
    let in_second = u64::from(field) * LAUNCH_UNIT_NS;
    let candidate = second + in_second;
    if candidate >= set_at_ns {
        candidate
    } else {
        candidate + 1_000_000_000
    }
}

/// Queue 0's idle slope at the link's full rate, in the units TQAVCC takes
/// (the I210's credit per byte time; 61034 for 1 Gb/s).
pub const FULL_RATE_IDLESLOPE: u32 = 61_034;
/// Queue 0's high credit: one largest frame, 1514 bytes, in TQAVHC's units.
pub const FULL_RATE_HICREDIT: u32 = 0x8000_0000 + 1514 * 0x7735;

/// The I210's registers for LaunchTime on queue 0, in order: Qav mode, the
/// packet buffers it needs (four 6 KiB transmit buffers, 30 KiB for receive,
/// and the largest transmit packet under 4 KiB), queue 0 as a stream
/// reservation queue at full rate (Qav mode doesn't allow queue 0 in strict
/// priority), its descriptors fetched first, and launch times on with the
/// largest fetch delta. Run with the transmitter off, before queue 0 is
/// enabled.
pub fn launch_time_steps() -> [Step; 9] {
    [
        Step::Set {
            offset: regs::TQAVCTRL_I210,
            bits: tqavctrl::XMIT_MODE | tqavctrl::SP_WAIT_SR,
        },
        Step::Clear {
            offset: regs::TQAVCTRL_I210,
            bits: tqavctrl::DATAFETCHARB,
        },
        Step::Write {
            offset: regs::TXPBS,
            value: 6 | (6 << 6) | (6 << 12) | (6 << 18),
        },
        Step::Write {
            offset: regs::RXPBS,
            value: 30,
        },
        Step::Write {
            offset: regs::DTXMXPKTSZ_I210,
            value: (4096 - 1) / 64,
        },
        Step::Write {
            offset: regs::TQAVCC0_I210,
            value: tqavcc::QUEUEMODE | FULL_RATE_IDLESLOPE,
        },
        Step::Write {
            offset: regs::TQAVHC0_I210,
            value: FULL_RATE_HICREDIT,
        },
        Step::Set {
            offset: regs::TXDCTL0,
            bits: dctl::PRIORITY_I210,
        },
        Step::Set {
            offset: regs::TQAVCTRL_I210,
            bits: tqavctrl::DATATRANARB
                | tqavctrl::DATATRANTIM
                | (FETCH_DELTA << tqavctrl::FETCHTIME_DELTA_SHIFT),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sync_frame(sequence: u16) -> Vec<u8> {
        let mut frame = vec![0u8; ETHERNET_HEADER + 44];
        frame[..6].copy_from_slice(&MULTICAST);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        frame[12..14].copy_from_slice(&ETHERTYPE.to_be_bytes());
        write_header(
            &mut frame[ETHERNET_HEADER..],
            message::SYNC,
            44,
            [1, 2, 3, 4, 5, 6, 7, 8],
            1,
            sequence,
        );
        frame
    }

    #[test]
    fn a_header_reads_back_as_written() {
        let h = header(&sync_frame(513)).unwrap();
        assert_eq!(
            h,
            Header {
                message_type: message::SYNC,
                sequence_id: 513,
                clock_identity: [1, 2, 3, 4, 5, 6, 7, 8],
                port: 1
            }
        );
    }

    #[test]
    fn only_untagged_version_2_ptp_frames_have_a_header() {
        let mut v1 = sync_frame(1);
        v1[ETHERNET_HEADER + 1] = 1;
        assert_eq!(header(&v1), None);
        let mut ipv4 = sync_frame(1);
        ipv4[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        assert_eq!(header(&ipv4), None);
        assert_eq!(header(&sync_frame(1)[..40]), None);
    }

    #[test]
    fn the_receive_steps_pick_ptp_out_with_its_1588_bit() {
        let steps = rx_timestamp_steps(message::SYNC);
        assert!(steps.contains(&Step::Write {
            offset: regs::ETQF0,
            value: 0x88F7 | (1 << 26) | (1 << 30),
        }));
        assert!(steps.contains(&Step::Write {
            offset: regs::TSYNCRXCFG,
            value: 0
        }));
        assert!(
            rx_timestamp_steps(message::DELAY_REQ).contains(&Step::Write {
                offset: regs::TSYNCRXCFG,
                value: 0x100
            })
        );
    }

    #[test]
    fn a_launch_needs_the_fetch_delta_and_stays_inside_the_horizon() {
        let now = 7_400_000_000;
        assert_eq!(
            launch_field(now + 1_000, now),
            Err(LaunchProblem::TooSoon { ahead_ns: 1_000 })
        );
        assert_eq!(
            launch_field(now, now + 5),
            Err(LaunchProblem::TooSoon { ahead_ns: 0 })
        );
        assert!(matches!(
            launch_field(now + 600_000_000, now),
            Err(LaunchProblem::TooFar { .. })
        ));
        // 10 ms ahead: 7.41 s, so 410 ms into the second.
        assert_eq!(launch_field(now + 10_000_000, now), Ok(410_000_000 / 32));
    }

    proptest! {
        /// Any launch the rule allows fires, by the I210's comparison, within
        /// one 32 ns unit before the time asked for, even across a second's
        /// end.
        #[test]
        fn an_allowed_launch_fires_at_its_time(
            now in 0u64..10_000_000_000_000,
            ahead in (FETCH_DELTA_NS + 1)..=LAUNCH_HORIZON_NS,
        ) {
            let at = now + ahead;
            let field = launch_field(at, now).unwrap();
            prop_assert!(field <= LAUNCH_MASK);
            let fires = launch_moment(field, now);
            prop_assert!(fires <= at && at - fires < LAUNCH_UNIT_NS, "asked {at}, fires {fires}");
        }
    }

    #[test]
    fn launch_time_turns_on_qav_then_the_launch_times_last() {
        let steps = launch_time_steps();
        assert_eq!(
            steps[0],
            Step::Set {
                offset: regs::TQAVCTRL_I210,
                bits: 1 | (1 << 10)
            }
        );
        let Step::Set { offset, bits } = steps[steps.len() - 1] else {
            panic!()
        };
        assert_eq!(offset, regs::TQAVCTRL_I210);
        assert_ne!(bits & tqavctrl::DATATRANTIM, 0);
        assert_eq!(bits >> 16, 0xFFFF);
    }

    #[test]
    fn timestamps_split_into_seconds_and_nanoseconds_and_back() {
        let mut out = [0u8; TIMESTAMP];
        write_timestamp(&mut out, 5_000_000_007);
        assert_eq!(out, [0, 0, 0, 0, 0, 5, 0, 0, 0, 7]);
        assert_eq!(read_timestamp(&out), 5_000_000_007);
    }

    proptest! {
        #[test]
        fn any_time_within_48_bits_of_seconds_round_trips(ns in 0u64..u64::MAX) {
            let mut out = [0u8; TIMESTAMP];
            write_timestamp(&mut out, ns);
            prop_assert_eq!(read_timestamp(&out), ns);
        }
    }

    #[test]
    fn a_clock_identity_puts_ff_fe_in_the_middle_of_the_mac() {
        assert_eq!(
            clock_identity([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]),
            [0x52, 0x54, 0x00, 0xFF, 0xFE, 0x12, 0x34, 0x56]
        );
    }

    // The idle slope fits its field.
    const _: () = assert!(FULL_RATE_IDLESLOPE <= tqavcc::IDLESLOPE_MASK);
}
