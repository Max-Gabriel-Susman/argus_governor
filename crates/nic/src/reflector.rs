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

/// What came in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// A frame to echo.
    Echo,
    /// The end of the check, from this address.
    Stop,
    /// A PTP Sync, with its sequence number, from this address.
    Sync { sequence: u16, from: [u8; 6] },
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
        return if frame[ETHERNET_HEADER..].starts_with(STOP) {
            Seen::Stop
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
