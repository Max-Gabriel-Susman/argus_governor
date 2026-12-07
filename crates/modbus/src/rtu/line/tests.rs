use std::vec;
use std::vec::Vec;

use proptest::prelude::*;

use super::*;
use crate::Request;
use crate::rtu::encode;

/// 19200 baud, 8E1: the bench's line.
const BENCH: Format = Format::rtu(19_200);

fn frame(address: u8, register: u16) -> Vec<u8> {
    let mut buf = [0; MAX_ADU];
    let request = Request::ReadHoldingRegisters {
        address: register,
        quantity: 2,
    };
    let n = encode(&mut buf, address, &request).unwrap();
    buf[..n].to_vec()
}

/// Feeds `bytes` a character apart from `start_ns`, and returns when the
/// last one arrived.
fn feed(rx: &mut Receiver, bytes: &[u8], start_ns: u64) -> u64 {
    let char_ns = rx.timing().char_ns;
    let mut at = start_ns;
    for (i, &byte) in bytes.iter().enumerate() {
        at = start_ns + i as u64 * char_ns;
        rx.push(byte, at);
    }
    at
}

fn owned(event: Option<Event<'_>>) -> Option<Result<(u8, Vec<u8>), Dropped>> {
    event.map(|event| match event {
        Event::Frame { address, pdu, .. } => Ok((address, pdu.to_vec())),
        Event::Dropped(why) => Err(why),
    })
}

#[test]
fn a_character_is_11_bits_in_rtu_and_the_gaps_follow_from_the_rate() {
    assert_eq!(BENCH.bits(), 11);
    assert!(BENCH.is_rtu());
    let two_stop = Format {
        baud: 9_600,
        parity: Parity::None,
        stop_bits: 2,
    };
    assert!(two_stop.is_rtu());
    let eight_n_one = Format {
        stop_bits: 1,
        ..two_stop
    };
    assert_eq!(eight_n_one.bits(), 10);
    assert!(!eight_n_one.is_rtu());

    // 11 bits at 19200 baud: 572.917 us, rounded up to the nanosecond.
    let t = Timing::new(BENCH);
    assert_eq!(t.char_ns, 572_917);
    assert_eq!(t.inter_char_ns, 859_376);
    assert_eq!(t.inter_frame_ns, 2_005_210);
    // At 9600, twice as long.
    let t = Timing::new(Format::rtu(9_600));
    assert_eq!(t.char_ns, 1_145_834);
    assert_eq!(t.inter_frame_ns, 4_010_419);
    // Above 19200, the specification's fixed values.
    for baud in [19_201, 38_400, 115_200] {
        let t = Timing::new(Format::rtu(baud));
        assert_eq!((t.inter_char_ns, t.inter_frame_ns), (750_000, 1_750_000));
    }
    assert_eq!(Timing::new(Format::rtu(115_200)).char_ns, 95_487);
}

#[test]
fn a_frame_ends_after_three_and_a_half_characters_of_silence() {
    let mut rx = Receiver::new(Timing::new(BENCH));
    let bytes = frame(7, 100);
    let last = feed(&mut rx, &bytes, 1_000_000);
    let end = last + rx.timing().inter_frame_ns;
    assert_eq!(rx.deadline(), Some(end));
    assert_eq!(owned(rx.poll(end - 1)), None);
    assert_eq!(
        owned(rx.poll(end)),
        Some(Ok((7, bytes[1..bytes.len() - 2].to_vec())))
    );
    assert_eq!(owned(rx.poll(end + 10_000_000)), None);
    assert_eq!(rx.deadline(), None);
    assert_eq!(rx.counts().frames, 1);
}

#[test]
fn a_frame_starting_ends_the_one_before_it_when_nobody_polled_between() {
    let mut rx = Receiver::new(Timing::new(BENCH));
    let a = frame(1, 1);
    let b = frame(2, 2);
    let last = feed(&mut rx, &a, 0);
    let gap = rx.timing().inter_frame_ns;
    feed(&mut rx, &b, last + gap);
    // The first frame ended as the second began; the second hasn't yet.
    assert_eq!(owned(rx.poll(last + gap)).map(|r| r.unwrap().0), Some(1));
    let end = rx.deadline().unwrap();
    assert_eq!(owned(rx.poll(end)).map(|r| r.unwrap().0), Some(2));
}

#[test]
fn a_silence_of_more_than_one_and_a_half_characters_inside_a_frame_drops_it() {
    let t = Timing::new(BENCH);
    let bytes = frame(7, 100);
    for (gap, kept) in [(t.inter_char_ns, true), (t.inter_char_ns + 1, false)] {
        let mut rx = Receiver::new(t);
        let mid = feed(&mut rx, &bytes[..3], 0);
        let last = feed(&mut rx, &bytes[3..], mid + gap);
        let got = owned(rx.poll(last + t.inter_frame_ns)).unwrap();
        assert_eq!(got.is_ok(), kept, "a gap of {gap} ns");
        if !kept {
            assert_eq!(got, Err(Dropped::Gap));
            assert_eq!(rx.counts().gaps, 1);
        }
    }
}

#[test]
fn a_bad_crc_a_short_frame_and_a_long_one_are_dropped() {
    let t = Timing::new(BENCH);
    let mut rx = Receiver::new(t);
    let mut bad = frame(7, 100);
    bad[3] ^= 0x01;
    let last = feed(&mut rx, &bad, 0);
    assert_eq!(
        owned(rx.poll(last + t.inter_frame_ns)),
        Some(Err(Dropped::Crc))
    );

    let last = feed(&mut rx, &[1, 3, 0], 10_000_000_000);
    assert_eq!(
        owned(rx.poll(last + t.inter_frame_ns)),
        Some(Err(Dropped::TooShort))
    );

    let last = feed(&mut rx, &[0; MAX_ADU + 1], 20_000_000_000);
    assert_eq!(
        owned(rx.poll(last + t.inter_frame_ns)),
        Some(Err(Dropped::TooLong))
    );
    // The longest frame still fits.
    let mut long = [0u8; MAX_ADU];
    long[0] = 9;
    let sum = crc(&long[..MAX_ADU - 2]);
    long[MAX_ADU - 2..].copy_from_slice(&sum.to_le_bytes());
    let last = feed(&mut rx, &long, 30_000_000_000);
    // Stamped with when its last byte came in, not when the silence ended it.
    assert!(matches!(
        rx.poll(last + t.inter_frame_ns + 1000),
        Some(Event::Frame { address: 9, last_ns, .. }) if last_ns == last
    ));
    let counts = rx.counts();
    assert_eq!((counts.crc, counts.too_short, counts.too_long), (1, 1, 1));
    assert_eq!(counts.dropped(), 3);
}

#[test]
fn a_line_error_on_any_byte_drops_the_frame() {
    let t = Timing::new(BENCH);
    let bytes = frame(7, 100);
    let mut rx = Receiver::new(t);
    rx.push(bytes[0], 0);
    rx.push_error(bytes[1], t.char_ns);
    let last = feed(&mut rx, &bytes[2..], 2 * t.char_ns);
    assert_eq!(
        owned(rx.poll(last + t.inter_frame_ns)),
        Some(Err(Dropped::LineError))
    );
    // In a batch, the error bit names the byte.
    let start = 10_000_000_000;
    rx.batch(&bytes, start, Arrival::Trigger, 1 << 5);
    assert_eq!(
        owned(rx.poll(start + t.inter_frame_ns)),
        Some(Err(Dropped::LineError))
    );
    assert_eq!(rx.counts().line_errors, 2);
}

#[test]
fn a_batch_after_the_fifos_timeout_ended_four_characters_before_the_read() {
    let t = Timing::new(BENCH);
    let bytes = frame(7, 100);
    let mut rx = Receiver::new(t);
    let read = 50_000_000;
    rx.batch(&bytes, read, Arrival::Timeout, 0);
    // The last byte came 4 characters before the read, so the frame ended
    // 3.5 characters after that, which is before the read itself.
    let last = read - 4 * t.char_ns;
    assert_eq!(rx.deadline(), Some(last + t.inter_frame_ns));
    assert!(matches!(
        rx.poll(read),
        Some(Event::Frame { address: 7, .. })
    ));
}

#[test]
fn batches_are_never_placed_before_the_bytes_before_them() {
    let t = Timing::new(BENCH);
    let bytes = frame(7, 100);
    let mut rx = Receiver::new(t);
    // Two batches read close together: the second can't have started before
    // the first ended, so the frame holds together.
    let read = 1_000_000_000;
    rx.batch(&bytes[..4], read, Arrival::Trigger, 0);
    rx.batch(&bytes[4..], read + 1, Arrival::Trigger, 0);
    let end = rx.deadline().unwrap();
    assert_eq!(end, read + 4 * t.char_ns + t.inter_frame_ns);
    assert!(matches!(
        rx.poll(end),
        Some(Event::Frame { address: 7, .. })
    ));
    // A second batch read long after the first is a gap inside the frame.
    rx.batch(&bytes[..4], 10_000_000_000, Arrival::Trigger, 0);
    rx.batch(
        &bytes[4..],
        10_000_000_000 + 3 * t.char_ns + 2 * t.char_ns,
        Arrival::Trigger,
        0,
    );
    assert_eq!(owned(rx.poll(20_000_000_000)), Some(Err(Dropped::Gap)));
}

#[test]
fn unpolled_frames_queue_two_deep_and_the_oldest_goes_first() {
    let t = Timing::new(BENCH);
    let mut rx = Receiver::new(t);
    let gap = t.inter_frame_ns + t.char_ns;
    let mut at = 0;
    for address in 1..=3 {
        at = feed(&mut rx, &frame(address, 0), at + gap);
    }
    at += gap;
    // Three frames ended with nobody polling: the first is gone, and the
    // other two come out in order.
    let mut out = Vec::new();
    while let Some(event) = owned(rx.poll(at)) {
        out.push(event.unwrap().0);
    }
    assert_eq!(out, [2, 3]);
    assert_eq!(rx.counts().frames, 3);
}

#[test]
fn a_frame_waits_for_three_and_a_half_characters_after_the_last_activity() {
    let t = Timing::new(BENCH);
    let mut rx = Receiver::new(t);
    assert!(rx.may_send(0));
    rx.sent(1_000_000);
    assert!(!rx.may_send(1_000_000 + t.inter_frame_ns - 1));
    assert!(rx.may_send(1_000_000 + t.inter_frame_ns));
    let last = feed(&mut rx, &frame(1, 1), 10_000_000);
    assert_eq!(rx.quiet_at(), Some(last + t.inter_frame_ns));
    assert!(!rx.may_send(last + t.inter_frame_ns - 1));
}

/// A frame's bytes, the gap before each, and the silence after it.
type Timed = (Vec<u8>, Vec<u64>, u64);

/// Frames whose characters come up to 1.5 characters apart, separated by at
/// least 3.5, at one of four rates.
fn frames_and_gaps() -> impl Strategy<Value = (u32, Vec<Timed>)> {
    let baud = prop_oneof![Just(9_600u32), Just(19_200), Just(38_400), Just(115_200)];
    baud.prop_flat_map(|baud| {
        let t = Timing::new(Format::rtu(baud));
        let one = (
            any::<u8>(),
            proptest::collection::vec(any::<u8>(), 1..=MAX_ADU - 3),
            proptest::collection::vec(
                t.char_ns..=t.char_ns + (t.inter_char_ns - t.char_ns),
                MAX_ADU,
            ),
            t.char_ns + t.inter_frame_ns..t.char_ns + t.inter_frame_ns + 10_000_000,
        )
            .prop_map(|(address, pdu, gaps, after)| {
                let mut bytes = vec![address];
                bytes.extend(&pdu);
                let sum = crc(&bytes);
                bytes.extend(sum.to_le_bytes());
                let n = bytes.len();
                (bytes, gaps[..n].to_vec(), after)
            });
        (Just(baud), proptest::collection::vec(one, 1..6))
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_frame_within_the_timing_comes_out_once_and_whole((baud, frames) in frames_and_gaps()) {
        let t = Timing::new(Format::rtu(baud));
        let mut rx = Receiver::new(t);
        let mut at = 0u64;
        let mut out = Vec::new();
        for (bytes, gaps, after) in &frames {
            for (byte, gap) in bytes.iter().zip(gaps) {
                at += gap;
                rx.push(*byte, at);
                // A driver polls whenever it likes; nothing ends early.
                if let Some(event) = owned(rx.poll(at)) {
                    out.push(event);
                }
            }
            at += after;
            if let Some(event) = owned(rx.poll(at)) {
                out.push(event);
            }
        }
        let want: Vec<_> = frames
            .iter()
            .map(|(bytes, _, _)| Ok((bytes[0], bytes[1..bytes.len() - 2].to_vec())))
            .collect();
        prop_assert_eq!(out, want);
    }

    #[test]
    fn whatever_arrives_every_frame_and_drop_is_handed_over_and_counted(
        baud in prop_oneof![Just(9_600u32), Just(19_200), Just(115_200)],
        bytes in proptest::collection::vec((any::<u8>(), 0u64..5_000_000, any::<bool>(), 0u8..4), 0..400),
    ) {
        let t = Timing::new(Format::rtu(baud));
        let mut rx = Receiver::new(t);
        let mut at = 0u64;
        let mut chunk = Vec::new();
        let (mut frames, mut dropped) = (0u32, 0u32);
        for (byte, gap, error, how) in bytes {
            at += gap;
            match how {
                0 if error => rx.push_error(byte, at),
                0 => rx.push(byte, at),
                1 => chunk.push(byte),
                2 => {
                    chunk.push(byte);
                    rx.batch(&chunk, at, Arrival::Timeout, u32::from(error));
                    chunk.clear();
                }
                _ => {
                    chunk.push(byte);
                    rx.batch(&chunk, at, Arrival::Trigger, 0);
                    chunk.clear();
                }
            }
            match rx.poll(at) {
                Some(Event::Frame { pdu, .. }) => {
                    prop_assert!(pdu.len() + 3 >= MIN_ADU && pdu.len() + 3 <= MAX_ADU);
                    frames += 1;
                }
                Some(Event::Dropped(_)) => dropped += 1,
                None => {}
            }
        }
        match rx.poll(u64::MAX) {
            Some(Event::Frame { .. }) => frames += 1,
            Some(Event::Dropped(_)) => dropped += 1,
            None => {}
        }
        prop_assert_eq!(rx.poll(u64::MAX), None);
        // Nothing handed over twice, and nothing lost while polled each time.
        prop_assert_eq!(frames, rx.counts().frames);
        prop_assert_eq!(dropped, rx.counts().dropped());
    }

    #[test]
    fn a_frame_with_one_byte_changed_never_comes_out(
        register in any::<u16>(),
        at in 0usize..8,
        flip in 1u8..=255,
    ) {
        let t = Timing::new(BENCH);
        let mut rx = Receiver::new(t);
        let mut bytes = frame(7, register);
        bytes[at] ^= flip;
        let last = feed(&mut rx, &bytes, 0);
        prop_assert_eq!(owned(rx.poll(last + t.inter_frame_ns)), Some(Err(Dropped::Crc)));
    }
}
