//! The check the kernel runs on a port, with no I/O: what to send back for
//! each frame that comes in. It's our own small protocol, for QEMU and for
//! the bench (docs/nic.md):
//!
//! - A frame of ethertype 0x88B5 (IEEE 802's first local experimental
//!   ethertype) to the port's address comes back with the addresses
//!   swapped and the payload as it was; one whose payload starts with
//!   `stop` ends the check on that port instead.
//! - A PTP Sync to the PTP multicast address, which the receiver
//!   timestamps, gets three frames back: a report to its sender with the
//!   Sync's sequence number and arrival time, then a two-step Sync of the
//!   port's own, timestamped as it leaves, then its Follow_Up with that
//!   time. That's both directions of 1588 timestamping, which the checker
//!   reads off the wire.
//! - A frame of ethertype 0x88B5 whose payload starts with `lnch`, then a
//!   count and an interval, asks for that many frames launched that far
//!   apart by the I210's LaunchTime, each carrying the SYSTIM time it was
//!   set to leave at. A part without LaunchTime, or a request outside the
//!   limits below, gets a refusal saying why.

use crate::ptp::{self, ETHERNET_HEADER, HEADER};

/// IEEE 802's local experimental ethertype 1.
pub const ETHERTYPE: u16 = 0x88B5;
/// The payload that ends the check.
pub const STOP: &[u8] = b"stop";
/// What a report's payload starts with.
pub const REPORT: &[u8; 4] = b"rxts";
/// A report: the Ethernet header, the tag, the sequence number and the
/// arrival time in nanoseconds, big-endian.
pub const REPORT_LENGTH: usize = ETHERNET_HEADER + 4 + 2 + 8;
/// A Sync or Follow_Up frame.
pub const SYNC_FRAME: usize = ETHERNET_HEADER + ptp::SYNC_LENGTH as usize;

/// What a launch request's payload starts with: then the count (one byte)
/// and the interval in microseconds (four bytes, big-endian).
pub const LAUNCH: &[u8; 4] = b"lnch";
/// What a launched frame's payload starts with: then its index (one byte)
/// and the SYSTIM time it was set to leave at (eight bytes).
pub const LAUNCHED: &[u8; 4] = b"lnat";
pub const LAUNCHED_LENGTH: usize = ETHERNET_HEADER + 4 + 1 + 8;
/// What a refusal's payload starts with: then the reason (one byte).
pub const REFUSED: &[u8; 4] = b"lnno";
pub const REFUSED_LENGTH: usize = ETHERNET_HEADER + 4 + 1;

/// The most frames one request launches: two descriptors each, so ten sit
/// in the transmit ring at once with room to spare.
pub const MAX_LAUNCHES: u8 = 10;
/// The interval's limits. The longest keeps the last launch inside the
/// launch horizon: the lead plus nine intervals of 40 ms is 370 ms.
pub const MIN_INTERVAL_US: u32 = 1_000;
pub const MAX_INTERVAL_US: u32 = 40_000;
/// How far ahead of now the first launch is set, well past the I210's
/// fetch time, and rounded up to a whole millisecond so it reads easily.
pub const LAUNCH_LEAD_NS: u64 = 10_000_000;

/// Why a launch request got no launches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Refusal {
    /// The part has no LaunchTime (QEMU's igb, the 82576).
    NoLaunchTime = 1,
    /// The count or the interval is outside the limits.
    OutOfLimits = 2,
    /// The driver refused a launch: it would have been too soon or too far.
    Late = 3,
}

/// What came in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// A frame to echo.
    Echo,
    /// The end of the check, from this address.
    Stop,
    /// A PTP Sync, with its sequence number, from this address.
    Sync { sequence: u16, from: [u8; 6] },
    /// A launch request, from this address.
    Launch {
        count: u8,
        interval_us: u32,
        from: [u8; 6],
    },
    /// Anything else, which is left alone.
    Other,
}

fn addresses(frame: &[u8]) -> ([u8; 6], [u8; 6]) {
    let mut to = [0u8; 6];
    let mut from = [0u8; 6];
    to.copy_from_slice(&frame[..6]);
    from.copy_from_slice(&frame[6..12]);
    (to, from)
}

/// What `frame` is, for a port whose address is `ours`.
pub fn classify(frame: &[u8], ours: [u8; 6]) -> Seen {
    if frame.len() < ETHERNET_HEADER {
        return Seen::Other;
    }
    let (to, from) = addresses(frame);
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    if ethertype == ETHERTYPE && to == ours {
        let payload = &frame[ETHERNET_HEADER..];
        return if payload.starts_with(STOP) {
            Seen::Stop
        } else if let Some(request) = payload.strip_prefix(LAUNCH)
            && request.len() >= 5
        {
            Seen::Launch {
                count: request[0],
                interval_us: u32::from_be_bytes([request[1], request[2], request[3], request[4]]),
                from,
            }
        } else {
            Seen::Echo
        };
    }
    match ptp::header(frame) {
        Some(header) if to == ptp::MULTICAST && header.message_type == ptp::message::SYNC => {
            Seen::Sync {
                sequence: header.sequence_id,
                from,
            }
        }
        _ => Seen::Other,
    }
}

fn write_ethernet(out: &mut [u8], to: [u8; 6], from: [u8; 6], ethertype: u16) {
    out[..6].copy_from_slice(&to);
    out[6..12].copy_from_slice(&from);
    out[12..14].copy_from_slice(&ethertype.to_be_bytes());
}

/// The echo of `frame`, into `out`, which is as long as it.
pub fn write_echo(out: &mut [u8], frame: &[u8], ours: [u8; 6]) {
    let (_, from) = addresses(frame);
    out.copy_from_slice(frame);
    out[..6].copy_from_slice(&from);
    out[6..12].copy_from_slice(&ours);
}

/// The report of a Sync's arrival, into `out`, [`REPORT_LENGTH`] bytes.
pub fn write_report(out: &mut [u8], to: [u8; 6], ours: [u8; 6], sequence: u16, arrived_ns: u64) {
    write_ethernet(out, to, ours, ETHERTYPE);
    let body = &mut out[ETHERNET_HEADER..REPORT_LENGTH];
    body[..4].copy_from_slice(REPORT);
    body[4..6].copy_from_slice(&sequence.to_be_bytes());
    body[6..14].copy_from_slice(&arrived_ns.to_be_bytes());
}

/// A report's sequence number and arrival time.
pub fn read_report(frame: &[u8]) -> Option<(u16, u64)> {
    let body = frame.get(ETHERNET_HEADER..REPORT_LENGTH)?;
    if u16::from_be_bytes([frame[12], frame[13]]) != ETHERTYPE || &body[..4] != REPORT {
        return None;
    }
    let sequence = u16::from_be_bytes([body[4], body[5]]);
    let mut ns = [0u8; 8];
    ns.copy_from_slice(&body[6..14]);
    Some((sequence, u64::from_be_bytes(ns)))
}

/// When each of a request's launches is set to leave, given SYSTIM's time
/// now: the first [`LAUNCH_LEAD_NS`] ahead, rounded up to a millisecond, and
/// the rest an interval apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    pub first_ns: u64,
    pub interval_ns: u64,
    pub count: u8,
}

impl LaunchPlan {
    pub fn new(now_ns: u64, count: u8, interval_us: u32) -> Result<Self, Refusal> {
        if !(1..=MAX_LAUNCHES).contains(&count)
            || !(MIN_INTERVAL_US..=MAX_INTERVAL_US).contains(&interval_us)
        {
            return Err(Refusal::OutOfLimits);
        }
        let earliest = now_ns + LAUNCH_LEAD_NS;
        Ok(LaunchPlan {
            first_ns: earliest.div_ceil(1_000_000) * 1_000_000,
            interval_ns: u64::from(interval_us) * 1_000,
            count,
        })
    }

    /// Launch `index`'s time.
    pub fn at(&self, index: u8) -> u64 {
        self.first_ns + u64::from(index) * self.interval_ns
    }
}

/// Launched frame `index`, set to leave at `at_ns`, into `out`,
/// [`LAUNCHED_LENGTH`] bytes.
pub fn write_launched(out: &mut [u8], to: [u8; 6], ours: [u8; 6], index: u8, at_ns: u64) {
    write_ethernet(out, to, ours, ETHERTYPE);
    let body = &mut out[ETHERNET_HEADER..LAUNCHED_LENGTH];
    body[..4].copy_from_slice(LAUNCHED);
    body[4] = index;
    body[5..13].copy_from_slice(&at_ns.to_be_bytes());
}

/// A launched frame's index and launch time.
pub fn read_launched(frame: &[u8]) -> Option<(u8, u64)> {
    let body = frame.get(ETHERNET_HEADER..LAUNCHED_LENGTH)?;
    if u16::from_be_bytes([frame[12], frame[13]]) != ETHERTYPE || &body[..4] != LAUNCHED {
        return None;
    }
    let mut ns = [0u8; 8];
    ns.copy_from_slice(&body[5..13]);
    Some((body[4], u64::from_be_bytes(ns)))
}

/// A refusal, into `out`, [`REFUSED_LENGTH`] bytes.
pub fn write_refusal(out: &mut [u8], to: [u8; 6], ours: [u8; 6], why: Refusal) {
    write_ethernet(out, to, ours, ETHERTYPE);
    let body = &mut out[ETHERNET_HEADER..REFUSED_LENGTH];
    body[..4].copy_from_slice(REFUSED);
    body[4] = why as u8;
}

/// The port's two-step Sync, [`SYNC_FRAME`] bytes, with a zero origin
/// timestamp: the Follow_Up carries the real one.
pub fn write_sync(out: &mut [u8], ours: [u8; 6], sequence: u16) {
    write_ethernet(out, ptp::MULTICAST, ours, ptp::ETHERTYPE);
    let message = &mut out[ETHERNET_HEADER..SYNC_FRAME];
    ptp::write_header(
        message,
        ptp::message::SYNC,
        ptp::SYNC_LENGTH,
        ptp::clock_identity(ours),
        1,
        sequence,
    );
    message[6] |= ptp::TWO_STEP;
    message[32] = ptp::control::SYNC;
    // logMessageInterval: one a second.
    message[33] = 0;
    message[HEADER..].fill(0);
}

/// The Follow_Up to the Sync with `sequence`, which left at `left_ns`.
pub fn write_follow_up(out: &mut [u8], ours: [u8; 6], sequence: u16, left_ns: u64) {
    write_ethernet(out, ptp::MULTICAST, ours, ptp::ETHERTYPE);
    let message = &mut out[ETHERNET_HEADER..SYNC_FRAME];
    ptp::write_header(
        message,
        ptp::message::FOLLOW_UP,
        ptp::SYNC_LENGTH,
        ptp::clock_identity(ours),
        1,
        sequence,
    );
    message[32] = ptp::control::FOLLOW_UP;
    message[33] = 0;
    ptp::write_timestamp(&mut message[HEADER..], left_ns);
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const THEIRS: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];

    fn frame(to: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; ETHERNET_HEADER];
        write_ethernet(&mut f, to, THEIRS, ethertype);
        f.extend_from_slice(payload);
        f
    }

    fn sync(sequence: u16) -> Vec<u8> {
        let mut f = vec![0u8; SYNC_FRAME];
        write_sync(&mut f, THEIRS, sequence);
        f
    }

    #[test]
    fn only_the_test_ethertype_to_our_address_is_echoed() {
        assert_eq!(
            classify(&frame(OURS, ETHERTYPE, b"hello"), OURS),
            Seen::Echo
        );
        assert_eq!(classify(&frame(OURS, ETHERTYPE, b"stop"), OURS), Seen::Stop);
        assert_eq!(classify(&frame(OURS, 0x0800, b"hello"), OURS), Seen::Other);
        assert_eq!(
            classify(&frame([0xFF; 6], ETHERTYPE, b"x"), OURS),
            Seen::Other
        );
        assert_eq!(classify(&[0u8; 10], OURS), Seen::Other);
    }

    #[test]
    fn an_echo_swaps_the_addresses_and_keeps_the_rest() {
        let f = frame(OURS, ETHERTYPE, b"payload");
        let mut out = vec![0u8; f.len()];
        write_echo(&mut out, &f, OURS);
        assert_eq!(&out[..6], &THEIRS);
        assert_eq!(&out[6..12], &OURS);
        assert_eq!(&out[12..], &f[12..]);
    }

    #[test]
    fn a_sync_to_the_ptp_address_is_seen_with_its_sequence_and_sender() {
        assert_eq!(
            classify(&sync(77), OURS),
            Seen::Sync {
                sequence: 77,
                from: THEIRS
            }
        );
        // A Follow_Up isn't a Sync.
        let mut f = vec![0u8; SYNC_FRAME];
        write_follow_up(&mut f, THEIRS, 77, 1);
        assert_eq!(classify(&f, OURS), Seen::Other);
    }

    #[test]
    fn a_report_reads_back() {
        let mut out = [0u8; REPORT_LENGTH];
        write_report(&mut out, THEIRS, OURS, 513, 12_345_678_901);
        assert_eq!(&out[..6], &THEIRS);
        assert_eq!(read_report(&out), Some((513, 12_345_678_901)));
        assert_eq!(
            read_report(&frame(OURS, ETHERTYPE, b"rxtx0000000000")),
            None
        );
    }

    fn launch(count: u8, interval_us: u32) -> Vec<u8> {
        let mut payload = LAUNCH.to_vec();
        payload.push(count);
        payload.extend_from_slice(&interval_us.to_be_bytes());
        frame(OURS, ETHERTYPE, &payload)
    }

    #[test]
    fn a_launch_request_is_seen_with_its_count_interval_and_sender() {
        assert_eq!(
            classify(&launch(10, 20_000), OURS),
            Seen::Launch {
                count: 10,
                interval_us: 20_000,
                from: THEIRS
            }
        );
        // Cut short, it's only a frame to echo.
        let short = launch(10, 20_000);
        assert_eq!(classify(&short[..short.len() - 1], OURS), Seen::Echo);
        // To another address, it's left alone.
        let mut other = launch(10, 20_000);
        other[5] ^= 1;
        assert_eq!(classify(&other, OURS), Seen::Other);
    }

    #[test]
    fn a_plan_starts_a_lead_ahead_on_a_millisecond_and_keeps_its_interval() {
        let now = 7_999_123_456;
        let plan = LaunchPlan::new(now, 10, 20_000).unwrap();
        assert_eq!(plan.first_ns, 8_010_000_000);
        assert_eq!(plan.at(0), plan.first_ns);
        assert_eq!(plan.at(9) - plan.at(8), 20_000_000);
        // On a millisecond already, the lead isn't rounded further.
        assert_eq!(
            LaunchPlan::new(5_000_000, 1, 1_000).unwrap().first_ns,
            15_000_000
        );
    }

    #[test]
    fn requests_outside_the_limits_are_refused() {
        for (count, interval) in [(0, 20_000), (11, 20_000), (5, 999), (5, 40_001)] {
            assert_eq!(
                LaunchPlan::new(0, count, interval),
                Err(Refusal::OutOfLimits),
                "{count} launches {interval} us apart"
            );
        }
        assert!(LaunchPlan::new(0, MAX_LAUNCHES, MAX_INTERVAL_US).is_ok());
        assert!(LaunchPlan::new(0, 1, MIN_INTERVAL_US).is_ok());
    }

    #[test]
    fn launched_frames_and_refusals_read_back() {
        let mut out = [0u8; LAUNCHED_LENGTH];
        write_launched(&mut out, THEIRS, OURS, 7, 8_150_000_000);
        assert_eq!(&out[..6], &THEIRS);
        assert_eq!(&out[6..12], &OURS);
        assert_eq!(read_launched(&out), Some((7, 8_150_000_000)));
        let mut refused = [0u8; REFUSED_LENGTH];
        write_refusal(&mut refused, THEIRS, OURS, Refusal::NoLaunchTime);
        assert_eq!(&refused[ETHERNET_HEADER..], b"lnno\x01");
        assert_eq!(read_launched(&refused), None);
    }

    proptest::proptest! {
        /// Every plan the limits allow has each launch inside the window the
        /// driver accepts when the launches are queued at once, and an
        /// interval apart.
        #[test]
        fn every_allowed_plan_fits_the_launch_window(
            now in 0u64..u64::MAX / 4,
            count in 1..=MAX_LAUNCHES,
            interval in MIN_INTERVAL_US..=MAX_INTERVAL_US,
        ) {
            let plan = LaunchPlan::new(now, count, interval).unwrap();
            for index in 0..count {
                proptest::prop_assert!(ptp::launch_field(plan.at(index), now).is_ok());
                if index > 0 {
                    proptest::prop_assert_eq!(plan.at(index) - plan.at(index - 1), u64::from(interval) * 1_000);
                }
            }
        }
    }

    #[test]
    fn our_sync_is_two_step_and_its_follow_up_carries_the_time() {
        let mut s = [0u8; SYNC_FRAME];
        write_sync(&mut s, OURS, 9);
        let header = ptp::header(&s).unwrap();
        assert_eq!(header.message_type, ptp::message::SYNC);
        assert_eq!(header.clock_identity, ptp::clock_identity(OURS));
        assert_ne!(s[ETHERNET_HEADER + 6] & ptp::TWO_STEP, 0);
        assert_eq!(&s[..6], &ptp::MULTICAST);
        let mut f = [0u8; SYNC_FRAME];
        write_follow_up(&mut f, OURS, 9, 3_000_000_042);
        let header = ptp::header(&f).unwrap();
        assert_eq!(header.message_type, ptp::message::FOLLOW_UP);
        assert_eq!(header.sequence_id, 9);
        assert_eq!(f[ETHERNET_HEADER + 32], ptp::control::FOLLOW_UP);
        assert_eq!(
            ptp::read_timestamp(&f[ETHERNET_HEADER + HEADER..]),
            3_000_000_042
        );
    }
}
