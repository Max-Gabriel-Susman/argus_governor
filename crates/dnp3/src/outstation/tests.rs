//! The outstation against requests written out as octets, with a small
//! decoder of its responses standing in for a master, and a property test
//! that runs a master which confirms some responses and loses others, and
//! checks that every event reaches it once, in order, in whole records.

use std::vec;
use std::vec::Vec;

use proptest::prelude::*;

use super::*;
use crate::points::flags;

type Station = Outstation<2, 3, 1, 32>;

const CONFIRM_MS: u64 = 5000;

fn config(unsolicited: Option<Unsolicited>) -> Config {
    Config {
        confirm_timeout_ms: CONFIRM_MS,
        unsolicited,
    }
}

fn unsol(count: u16, hold_ms: u64) -> Option<Unsolicited> {
    Some(Unsolicited {
        count: [count; 3],
        hold_ms: [hold_ms; 3],
    })
}

/// One object out of a response: its group, variation, index and octets.
#[derive(Clone, Debug, PartialEq)]
struct Obj {
    group: u8,
    variation: u8,
    index: u16,
    data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
struct Response {
    control: app::Control,
    function: u8,
    iin: Iin,
    objects: Vec<Obj>,
    /// How many object headers the objects came under.
    headers: usize,
}

fn object_size(group: u8, variation: u8) -> usize {
    match (group, variation) {
        (1, 2) => 1,
        (30, 5) | (20, 1) => 5,
        (2, 2) => 7,
        (32, 7) | (22, 5) => 11,
        other => panic!("no size for {other:?}"),
    }
}

/// Decodes a response as a master would, panicking on anything this
/// outstation should never send.
fn decode(bytes: &[u8]) -> Response {
    assert!(bytes.len() >= 4 && bytes.len() <= MAX_FRAGMENT);
    let mut objects = Vec::new();
    let mut headers = 0;
    let mut at = 4;
    while at < bytes.len() {
        let (group, variation, q) = (bytes[at], bytes[at + 1], bytes[at + 2]);
        at += 3;
        headers += 1;
        let size = object_size(group, variation);
        match q {
            0x00 | 0x01 => {
                let (start, stop) = if q == 0x00 {
                    at += 2;
                    (u16::from(bytes[at - 2]), u16::from(bytes[at - 1]))
                } else {
                    at += 4;
                    (
                        u16::from_le_bytes([bytes[at - 4], bytes[at - 3]]),
                        u16::from_le_bytes([bytes[at - 2], bytes[at - 1]]),
                    )
                };
                for index in start..=stop {
                    objects.push(Obj {
                        group,
                        variation,
                        index,
                        data: bytes[at..at + size].to_vec(),
                    });
                    at += size;
                }
            }
            0x28 => {
                let count = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
                at += 2;
                assert!(count > 0);
                for _ in 0..count {
                    let index = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
                    at += 2;
                    objects.push(Obj {
                        group,
                        variation,
                        index,
                        data: bytes[at..at + size].to_vec(),
                    });
                    at += size;
                }
            }
            other => panic!("qualifier {other:#04x}"),
        }
    }
    assert_eq!(at, bytes.len());
    Response {
        control: app::Control::from_byte(bytes[0]),
        function: bytes[1],
        iin: Iin(u16::from_le_bytes([bytes[2], bytes[3]])),
        objects,
        headers,
    }
}

fn request(seq: u8, function: u8, objects: &[u8]) -> Vec<u8> {
    let mut r = vec![0xC0 | (seq & 0x0F), function];
    r.extend_from_slice(objects);
    r
}

fn confirm(seq: u8, uns: bool) -> Vec<u8> {
    vec![
        0xC0 | if uns { 0x10 } else { 0 } | (seq & 0x0F),
        function::CONFIRM,
    ]
}

const CLASS_0: [u8; 3] = [60, 1, 6];
const CLASS_1: [u8; 3] = [60, 2, 6];
const CLASS_2: [u8; 3] = [60, 3, 6];
const CLASS_3: [u8; 3] = [60, 4, 6];
const CLEAR_RESTART: [u8; 6] = [80, 1, 0x00, 7, 7, 0x00];

fn integrity() -> Vec<u8> {
    [CLASS_1, CLASS_2, CLASS_3, CLASS_0].concat()
}

fn ask(o: &mut Station, fragment: &[u8], now: u64) -> Response {
    decode(o.on_fragment(fragment, false, now).expect("a response"))
}

fn analog(index: u16, value: f32, class: Option<Class>) -> Update {
    Update {
        index,
        value: Value::Analog(value),
        flags: flags::ONLINE,
        class,
    }
}

/// A record of two analog values, as the site's telemetry would be.
fn record(o: &mut Station, now: u64, seq: u64, class: Class) -> Result<(), PushError> {
    o.push_record(
        now,
        Some(seq),
        1_000_000 + seq,
        &[
            analog(0, seq as f32, Some(class)),
            analog(1, -(seq as f32), Some(class)),
        ],
    )
}

/// A started outstation with its restart cleared, so IIN is quiet.
fn started(unsolicited: Option<Unsolicited>) -> Station {
    let mut o = Station::new(config(unsolicited), 0);
    if unsolicited.is_some() {
        let null = decode(o.poll(0).unwrap());
        o.on_fragment(&confirm(null.control.seq, true), false, 0);
    }
    ask(&mut o, &request(0, function::WRITE, &CLEAR_RESTART), 0);
    o
}

fn event_values(r: &Response) -> Vec<f32> {
    r.objects
        .iter()
        .filter(|o| (o.group, o.variation) == (32, 7))
        .map(|o| f32::from_le_bytes(o.data[1..5].try_into().unwrap()))
        .collect()
}

#[test]
fn a_new_outstation_sends_a_null_unsolicited_response_with_restart() {
    let mut o = Station::new(config(unsol(1, 0)), 100);
    assert_eq!(o.next_deadline(), Some(100));
    assert!(o.poll(99).is_none());
    let bytes = o.poll(100).unwrap().to_vec();
    let r = decode(&bytes);
    assert_eq!(
        r.control,
        app::Control {
            fir: true,
            fin: true,
            con: true,
            uns: true,
            seq: 0
        }
    );
    assert_eq!(r.function, function::UNSOLICITED_RESPONSE);
    assert_eq!(r.iin, Iin::RESTART);
    assert!(r.objects.is_empty());
    // Unconfirmed, it goes again after the timeout, unchanged.
    assert!(o.poll(100 + CONFIRM_MS - 1).is_none());
    assert_eq!(o.poll(100 + CONFIRM_MS).unwrap(), &bytes[..]);
    // A confirmation of the wrong sequence number, or a solicited one,
    // doesn't count.
    o.on_fragment(&confirm(1, true), false, 200);
    o.on_fragment(&confirm(0, false), false, 200);
    assert!(o.poll(100 + 2 * CONFIRM_MS).is_some());
    o.on_fragment(&confirm(0, true), false, 300);
    assert!(o.poll(1_000_000).is_none());
    assert_eq!(o.next_deadline(), None);
}

#[test]
fn an_outstation_without_unsolicited_responses_stays_quiet() {
    let mut o = Station::new(config(None), 0);
    assert!(o.poll(1_000_000).is_none());
    let r = ask(
        &mut o,
        &request(0, function::ENABLE_UNSOLICITED, &CLASS_2),
        0,
    );
    assert_eq!(r.iin, Iin::RESTART | Iin::NO_FUNCTION);
}

#[test]
fn class_0_is_every_current_value_and_starts_with_restart_flags() {
    let mut o = Station::new(config(None), 0);
    let r = ask(&mut o, &request(3, function::READ, &CLASS_0), 0);
    assert_eq!(
        r.control,
        app::Control {
            fir: true,
            fin: true,
            con: false,
            uns: false,
            seq: 3
        }
    );
    assert_eq!(r.function, function::RESPONSE);
    assert_eq!(r.iin, Iin::RESTART);
    let kinds: Vec<(u8, u8, u16)> = r
        .objects
        .iter()
        .map(|o| (o.group, o.variation, o.index))
        .collect();
    assert_eq!(
        kinds,
        [
            (1, 2, 0),
            (1, 2, 1),
            (20, 1, 0),
            (30, 5, 0),
            (30, 5, 1),
            (30, 5, 2)
        ]
    );
    assert!(r.objects.iter().all(|o| o.data[0] == flags::RESTART));
}

#[test]
fn writing_iin1_7_to_0_clears_the_restart_indication() {
    let mut o = Station::new(config(None), 0);
    let r = ask(&mut o, &request(0, function::WRITE, &CLEAR_RESTART), 0);
    assert_eq!(r.iin, Iin::default());
    assert!(r.objects.is_empty());
    assert!(o.restart_cleared());
    // The same with a two-octet range.
    let mut o = Station::new(config(None), 0);
    ask(
        &mut o,
        &request(0, function::WRITE, &[80, 1, 0x01, 7, 0, 7, 0, 0x00]),
        0,
    );
    assert!(o.restart_cleared());
}

#[test]
fn nothing_else_can_be_written() {
    let mut o = Station::new(config(None), 0);
    let cases: [(&[u8], Iin); 5] = [
        (&[80, 1, 0x00, 7, 7, 0x01], Iin::PARAMETER_ERROR),
        (&[80, 1, 0x00, 4, 4, 0x00], Iin::PARAMETER_ERROR),
        (&[80, 1, 0x00, 0, 7, 0x00], Iin::PARAMETER_ERROR),
        (&[80, 1, 0x06], Iin::PARAMETER_ERROR),
        (&[50, 1, 0x07, 1, 0, 0, 0, 0, 0, 0], Iin::OBJECT_UNKNOWN),
    ];
    for (i, (objects, error)) in cases.into_iter().enumerate() {
        let r = ask(&mut o, &request(i as u8, function::WRITE, objects), 0);
        assert_eq!(r.iin, Iin::RESTART | error, "{objects:?}");
        assert!(!o.restart_cleared());
    }
    let r = ask(
        &mut o,
        &request(9, function::WRITE, &[80, 1, 0x00, 7, 7]),
        0,
    );
    assert_eq!(r.iin, Iin::RESTART | Iin::PARAMETER_ERROR);
}

#[test]
fn an_unsupported_function_gets_iin2_0_and_nothing_else() {
    let mut o = started(None);
    for function in [0x03, 0x05, 0x0D, 0x17, 0x81] {
        let r = ask(&mut o, &request(1, function, &[]), 0);
        assert_eq!(r.iin, Iin::NO_FUNCTION, "{function:#04x}");
        assert!(r.objects.is_empty());
    }
}

#[test]
fn a_class_read_carries_events_until_they_are_confirmed() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    record(&mut o, 0, 1, Class::Two).unwrap();
    let r = ask(&mut o, &request(1, function::READ, &CLASS_0), 0);
    assert_eq!(
        r.iin,
        Iin::CLASS_2,
        "class 0 alone leaves the events waiting"
    );
    let r = ask(&mut o, &request(2, function::READ, &CLASS_2), 0);
    assert!(
        r.control.con,
        "a response with events asks for a confirmation"
    );
    assert_eq!(event_values(&r), [0.0, -0.0, 1.0, -1.0]);
    assert_eq!(r.headers, 1);
    assert_eq!(r.iin, Iin::default());
    // Each event's time is its record's.
    assert_eq!(&r.objects[2].data[5..11], &crate::points::time48(1_000_001));
    assert_eq!(o.released_below(), 0);
    o.on_fragment(&confirm(2, false), false, 10);
    assert_eq!(o.released_below(), 2);
    assert_eq!(o.events().count(), 0);
    let r = ask(&mut o, &request(3, function::READ, &CLASS_2), 20);
    assert!(r.objects.is_empty() && !r.control.con);
}

#[test]
fn events_go_out_again_after_a_confirmation_times_out() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    let first = ask(&mut o, &request(1, function::READ, &CLASS_2), 0);
    assert_eq!(o.next_deadline(), Some(CONFIRM_MS));
    o.poll(CONFIRM_MS);
    o.on_fragment(&confirm(1, false), false, CONFIRM_MS + 1);
    assert_eq!(
        o.released_below(),
        0,
        "a late confirmation counts for nothing"
    );
    let r = ask(
        &mut o,
        &request(2, function::READ, &[60, 1, 6]),
        CONFIRM_MS + 2,
    );
    assert_eq!(r.iin, Iin::CLASS_2);
    let again = ask(
        &mut o,
        &request(3, function::READ, &CLASS_2),
        CONFIRM_MS + 3,
    );
    assert_eq!(event_values(&again), event_values(&first));
}

#[test]
fn a_new_request_before_the_confirmation_puts_the_events_back() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    ask(&mut o, &request(1, function::READ, &CLASS_2), 0);
    let r = ask(&mut o, &request(2, function::READ, &integrity()), 1);
    assert_eq!(event_values(&r), [0.0, -0.0]);
    // The first response's confirmation no longer counts.
    o.on_fragment(&confirm(1, false), false, 2);
    assert_eq!(o.released_below(), 0);
    o.on_fragment(&confirm(2, false), false, 3);
    assert_eq!(o.released_below(), 1);
}

#[test]
fn an_integrity_poll_gets_events_then_every_current_value() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    o.push_record(
        0,
        None,
        5,
        &[Update {
            index: 0,
            value: Value::Counter(3),
            flags: flags::ONLINE,
            class: Some(Class::Three),
        }],
    )
    .unwrap();
    let r = ask(&mut o, &request(1, function::READ, &integrity()), 0);
    let groups: Vec<u8> = r.objects.iter().map(|o| o.group).collect();
    assert_eq!(groups, [32, 32, 22, 1, 1, 20, 30, 30, 30]);
    // The record's values are now the current ones.
    let current = &r.objects[6];
    assert_eq!(current.data, [flags::ONLINE, 0, 0, 0, 0]);
}

#[test]
fn a_count_limit_takes_whole_records_oldest_first() {
    let mut o = started(None);
    for seq in 0..3 {
        record(&mut o, 0, seq, Class::Two).unwrap();
    }
    // Three events allowed: the first record (two) fits, the second would
    // make four, so it and everything after wait.
    let r = ask(&mut o, &request(1, function::READ, &[60, 3, 0x07, 3]), 0);
    assert_eq!(event_values(&r), [0.0, -0.0]);
    assert_eq!(r.iin, Iin::CLASS_2);
    o.on_fragment(&confirm(1, false), false, 0);
    let r = ask(&mut o, &request(2, function::READ, &[60, 3, 0x08, 4, 0]), 0);
    assert_eq!(event_values(&r), [1.0, -1.0, 2.0, -2.0]);
}

#[test]
fn events_keep_their_order_across_kinds_under_new_headers() {
    let mut o = started(None);
    let binary = |v| Update {
        index: 1,
        value: Value::Binary(v),
        flags: flags::ONLINE,
        class: Some(Class::One),
    };
    o.push_record(0, None, 1, &[binary(true)]).unwrap();
    o.push_record(0, None, 2, &[analog(2, 7.0, Some(Class::One))])
        .unwrap();
    o.push_record(0, None, 3, &[binary(false)]).unwrap();
    o.push_record(0, None, 4, &[binary(true)]).unwrap();
    let r = ask(&mut o, &request(1, function::READ, &CLASS_1), 0);
    let got: Vec<(u8, u16, u8)> = r
        .objects
        .iter()
        .map(|o| (o.group, o.index, o.data[0]))
        .collect();
    assert_eq!(
        got,
        [(2, 1, 0x81), (32, 2, 0x01), (2, 1, 0x01), (2, 1, 0x81)]
    );
    assert_eq!(r.headers, 3);
}

#[test]
fn only_the_classes_read_are_carried() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    o.push_record(0, None, 1, &[analog(2, 9.0, Some(Class::One))])
        .unwrap();
    let r = ask(&mut o, &request(1, function::READ, &CLASS_1), 0);
    assert_eq!(event_values(&r), [9.0]);
    assert_eq!(r.iin, Iin::CLASS_2);
}

#[test]
fn a_full_response_splits_no_record_and_says_more_are_waiting() {
    // A response has room for 156 events of 13 octets: records of two fill
    // it exactly, and records of five, the gateway's, leave room for one
    // event of the next record.
    full_responses_take_whole_records::<2, 300>();
    full_responses_take_whole_records::<5, 750>();
}

/// 150 records of `A` events each, read and confirmed until none is left:
/// every response holds whole records, oldest first, and says when more
/// are waiting.
fn full_responses_take_whole_records<const A: usize, const E: usize>() {
    // Room for every event: far more than one fragment holds.
    let mut o = Outstation::<0, A, 0, E>::new(config(None), 0);
    ask_any(&mut o, &request(0, function::WRITE, &CLEAR_RESTART));
    for seq in 0..150u64 {
        let changes: Vec<Update> = (0..A)
            .map(|i| analog(i as u16, seq as f32, Some(Class::Two)))
            .collect();
        o.push_record(0, Some(seq), seq, &changes).unwrap();
    }
    let mut seen = Vec::new();
    for seq in 1..20u8 {
        let r = decode(
            o.on_fragment(&request(seq, function::READ, &CLASS_2), false, 0)
                .unwrap(),
        );
        let values = event_values(&r);
        assert!(
            values.len().is_multiple_of(A),
            "a record split across responses"
        );
        for record in values.chunks(A) {
            assert!(record.iter().all(|v| *v == record[0]));
        }
        if values.is_empty() {
            assert!(!r.iin.contains(Iin::CLASS_2));
            break;
        }
        assert!(r.iin.contains(Iin::CLASS_2) || seen.len() + values.len() == 150 * A);
        seen.extend(values);
        o.on_fragment(&confirm(seq, false), false, 0);
    }
    let expected: Vec<f32> = (0..150)
        .flat_map(|s| core::iter::repeat_n(s as f32, A))
        .collect();
    assert_eq!(seen, expected);
    assert_eq!(o.released_below(), 150);
}

fn ask_any<const B: usize, const A: usize, const C: usize, const E: usize>(
    o: &mut Outstation<B, A, C, E>,
    fragment: &[u8],
) -> Response {
    decode(o.on_fragment(fragment, false, 0).unwrap())
}

#[test]
fn a_repeated_request_gets_the_same_response_without_acting_again() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    let read = request(1, function::READ, &CLASS_2);
    let first = o.on_fragment(&read, false, 0).unwrap().to_vec();
    record(&mut o, 0, 1, Class::Two).unwrap();
    let second = o.on_fragment(&read, false, 1).unwrap().to_vec();
    assert_eq!(first, second, "the repeat isn't a new read");
    o.on_fragment(&confirm(1, false), false, 2);
    assert_eq!(o.released_below(), 1);
    // Confirmed, the same octets are a new read.
    let third = ask(&mut o, &read, 3);
    assert_eq!(event_values(&third), [1.0, -1.0]);
}

#[test]
fn a_repeat_of_a_request_with_no_events_is_answered_again_unchanged() {
    let mut o = Station::new(config(None), 0);
    let write = request(4, function::WRITE, &CLEAR_RESTART);
    let first = o.on_fragment(&write, false, 0).unwrap().to_vec();
    let second = o.on_fragment(&write, false, 0).unwrap().to_vec();
    assert_eq!(first, second);
}

#[test]
fn static_values_can_be_read_by_kind_and_range() {
    let mut o = started(None);
    o.push_record(0, None, 0, &[analog(1, 2.5, None), analog(2, 3.5, None)])
        .unwrap();
    assert_eq!(
        o.events().count(),
        0,
        "a change with no class makes no event"
    );
    let r = ask(&mut o, &request(1, function::READ, &[30, 0, 0x00, 1, 2]), 0);
    let values: Vec<(u16, Vec<u8>)> = r
        .objects
        .iter()
        .map(|o| (o.index, o.data.clone()))
        .collect();
    assert_eq!(
        values[0],
        (
            1,
            [vec![flags::ONLINE], 2.5f32.to_le_bytes().to_vec()].concat()
        )
    );
    assert_eq!(values[1].0, 2);
    let r = ask(&mut o, &request(2, function::READ, &[30, 5, 0x06]), 0);
    assert_eq!(r.objects.len(), 3);
    let r = ask(
        &mut o,
        &request(3, function::READ, &[1, 0, 0x01, 0, 0, 1, 0]),
        0,
    );
    assert_eq!(r.objects.len(), 2);
}

#[test]
fn bad_reads_get_the_iin_the_descriptions_give() {
    let mut o = started(None);
    record(&mut o, 0, 0, Class::Two).unwrap();
    let cases: [(&[u8], Iin); 9] = [
        (&[30, 0, 0x00, 0, 3], Iin::PARAMETER_ERROR),
        (&[30, 1, 0x06], Iin::OBJECT_UNKNOWN),
        (&[40, 1, 0x06], Iin::OBJECT_UNKNOWN),
        (&[60, 1, 0x07, 1], Iin::PARAMETER_ERROR),
        (&[60, 3, 0x00, 0, 1], Iin::PARAMETER_ERROR),
        (&[60, 5, 0x06], Iin::OBJECT_UNKNOWN),
        (&[1, 2, 0x07, 1], Iin::PARAMETER_ERROR),
        (&[60, 3, 0x17, 1, 0], Iin::PARAMETER_ERROR),
        (&[60, 3], Iin::PARAMETER_ERROR),
    ];
    for (i, (objects, error)) in cases.into_iter().enumerate() {
        let r = ask(&mut o, &request(i as u8, function::READ, objects), 0);
        assert_eq!(r.iin, Iin::CLASS_2 | error, "{objects:?}");
        assert!(r.objects.is_empty(), "{objects:?}");
    }
    // A good header before a bad one doesn't send its events either.
    let r = ask(
        &mut o,
        &request(
            10,
            function::READ,
            &[CLASS_2.as_slice(), &[40, 1, 6]].concat(),
        ),
        0,
    );
    assert!(r.objects.is_empty());
    assert!(o.events().all(|e| e.mark == Mark::Free));
    // More than 16 headers.
    let many: Vec<u8> = std::iter::repeat_n(CLASS_0, 17).flatten().collect();
    let r = ask(&mut o, &request(11, function::READ, &many), 0);
    assert!(r.iin.contains(Iin::PARAMETER_ERROR));
}

#[test]
fn malformed_and_multi_fragment_requests_are_ignored() {
    let mut o = started(None);
    assert!(o.on_fragment(&[], false, 0).is_none());
    assert!(o.on_fragment(&[0xC0], false, 0).is_none());
    assert!(
        o.on_fragment(&[0x80, 1, 60, 1, 6], false, 0).is_none(),
        "FIR without FIN"
    );
    assert!(
        o.on_fragment(&[0x40, 1, 60, 1, 6], false, 0).is_none(),
        "FIN without FIR"
    );
    assert!(
        o.on_fragment(&[0xD0, 1, 60, 1, 6], false, 0).is_none(),
        "UNS on a read"
    );
}

#[test]
fn a_broadcast_is_acted_on_unanswered_and_reported_once() {
    let mut o = Station::new(config(None), 0);
    assert!(
        o.on_fragment(&request(0, function::WRITE, &CLEAR_RESTART), true, 0)
            .is_none()
    );
    assert!(o.restart_cleared());
    assert!(
        o.on_fragment(&request(1, function::READ, &CLASS_0), true, 0)
            .is_none()
    );
    let r = ask(&mut o, &request(2, function::READ, &CLASS_1), 0);
    assert_eq!(r.iin, Iin::BROADCAST);
    let r = ask(&mut o, &request(3, function::READ, &CLASS_1), 0);
    assert_eq!(r.iin, Iin::default());
}

#[test]
fn an_overflow_is_reported_until_a_response_reporting_it_is_confirmed() {
    let mut o = started(None);
    o.mark_overflow();
    let r = ask(&mut o, &request(1, function::READ, &CLASS_0), 0);
    assert_eq!(r.iin, Iin::EVENT_BUFFER_OVERFLOW);
    // A response with no events asks for no confirmation, so the flag stays.
    let r = ask(&mut o, &request(2, function::READ, &CLASS_0), 0);
    assert_eq!(r.iin, Iin::EVENT_BUFFER_OVERFLOW);
    record(&mut o, 0, 0, Class::Two).unwrap();
    ask(&mut o, &request(3, function::READ, &CLASS_2), 0);
    // A new overflow before the confirmation keeps the flag.
    o.mark_overflow();
    o.on_fragment(&confirm(3, false), false, 0);
    let r = ask(&mut o, &request(4, function::READ, &CLASS_0), 0);
    assert_eq!(r.iin, Iin::EVENT_BUFFER_OVERFLOW);
    record(&mut o, 0, 1, Class::Two).unwrap();
    ask(&mut o, &request(5, function::READ, &CLASS_2), 0);
    o.on_fragment(&confirm(5, false), false, 0);
    let r = ask(&mut o, &request(6, function::READ, &CLASS_0), 0);
    assert_eq!(r.iin, Iin::default());
}

#[test]
fn records_are_checked_before_anything_is_taken() {
    let mut o = Outstation::<1, 3, 1, 4>::new(config(None), 0);
    assert_eq!(
        o.push_record(0, Some(0), 0, &[analog(3, 0.0, Some(Class::Two))]),
        Err(PushError::Index {
            kind: Kind::Analog,
            index: 3
        })
    );
    let binary = Update {
        index: 1,
        value: Value::Binary(true),
        flags: 0,
        class: None,
    };
    assert_eq!(
        o.push_record(0, Some(0), 0, &[binary]),
        Err(PushError::Index {
            kind: Kind::Binary,
            index: 1
        })
    );
    assert_eq!(
        o.push_record(
            0,
            Some(0),
            0,
            &[
                analog(0, 0.0, Some(Class::One)),
                analog(1, 0.0, Some(Class::Two))
            ]
        ),
        Err(PushError::MixedClasses)
    );
    let five = [analog(0, 0.0, Some(Class::Two)); 5];
    assert_eq!(o.push_record(0, Some(0), 0, &five), Err(PushError::TooBig));
    o.push_record(0, Some(4), 10, &five[..3]).unwrap();
    assert_eq!(
        o.push_record(0, Some(3), 10, &five[..1]),
        Err(PushError::Order { record: 3, next: 5 })
    );
    assert_eq!(
        o.push_record(0, Some(5), 10, &five[..2]),
        Err(PushError::Full)
    );
    assert_eq!(o.events().count(), 3);
    assert_eq!(o.room(), 1);
}

#[test]
fn an_older_record_adds_its_events_but_leaves_current_values_alone() {
    let mut o = started(None);
    o.push_record(0, Some(0), 2000, &[analog(0, 1.0, Some(Class::Two))])
        .unwrap();
    o.push_record(0, Some(1), 1000, &[analog(0, 9.0, Some(Class::Two))])
        .unwrap();
    assert_eq!(o.point(Kind::Analog, 0).unwrap().value, Value::Analog(1.0));
    assert_eq!(o.events().count(), 2);
}

// Unsolicited responses.

fn enable(o: &mut Station, seq: u8, class: [u8; 3]) {
    let r = ask(o, &request(seq, function::ENABLE_UNSOLICITED, &class), 0);
    assert!(!r.iin.contains(Iin::NO_FUNCTION) && !r.iin.contains(Iin::OBJECT_UNKNOWN));
}

#[test]
fn unsolicited_responses_wait_for_the_master_to_enable_their_class() {
    let mut o = started(unsol(1, 0));
    record(&mut o, 0, 0, Class::Two).unwrap();
    assert!(o.poll(10).is_none());
    enable(&mut o, 1, CLASS_1);
    assert!(o.poll(10).is_none(), "class 2 isn't enabled");
    enable(&mut o, 2, CLASS_2);
    assert!(o.unsolicited_enabled(Class::Two));
    let r = decode(o.poll(10).unwrap());
    assert_eq!(r.function, function::UNSOLICITED_RESPONSE);
    assert!(r.control.uns && r.control.con);
    assert_eq!(event_values(&r), [0.0, -0.0]);
    o.on_fragment(&confirm(r.control.seq, true), false, 11);
    assert_eq!(o.released_below(), 1);
    // Disabled again, nothing more goes unasked.
    ask(
        &mut o,
        &request(3, function::DISABLE_UNSOLICITED, &CLASS_2),
        12,
    );
    record(&mut o, 12, 1, Class::Two).unwrap();
    assert!(o.poll(13).is_none());
}

#[test]
fn a_class_not_enabled_triggers_nothing_for_the_others() {
    let mut o = started(Some(Unsolicited {
        count: [1, 4, 1],
        hold_ms: [0, 1000, 0],
    }));
    enable(&mut o, 1, CLASS_2);
    record(&mut o, 0, 0, Class::Two).unwrap();
    o.push_record(0, None, 0, &[analog(2, 9.0, Some(Class::One))])
        .unwrap();
    // Class 1's event would trigger at once, but class 1 isn't enabled, so
    // class 2's two events wait for its own count or hold time.
    assert!(o.poll(10).is_none());
    let r = decode(o.poll(1000).unwrap());
    assert_eq!(event_values(&r), [0.0, -0.0]);
}

#[test]
fn no_events_go_unsolicited_before_the_null_response_is_confirmed() {
    let mut o = Station::new(config(unsol(1, 0)), 0);
    enable(&mut o, 0, CLASS_2);
    record(&mut o, 0, 0, Class::Two).unwrap();
    let null = decode(o.poll(0).unwrap());
    assert!(null.objects.is_empty());
    assert!(o.poll(1).is_none());
    o.on_fragment(&confirm(null.control.seq, true), false, 2);
    let r = decode(o.poll(3).unwrap());
    assert_eq!(
        r.control.seq, 1,
        "the sequence number moves on after a confirmation"
    );
    assert_eq!(event_values(&r).len(), 2);
}

#[test]
fn a_count_or_a_hold_time_triggers_an_unsolicited_response() {
    let mut o = started(unsol(4, 1000));
    enable(&mut o, 1, CLASS_2);
    record(&mut o, 100, 0, Class::Two).unwrap();
    assert!(o.poll(100).is_none());
    assert_eq!(o.next_deadline(), Some(1100));
    record(&mut o, 200, 1, Class::Two).unwrap();
    // Four events now: the count triggers.
    let r = decode(o.poll(200).unwrap());
    assert_eq!(event_values(&r).len(), 4);
    o.on_fragment(&confirm(r.control.seq, true), false, 201);
    record(&mut o, 300, 2, Class::Two).unwrap();
    assert!(o.poll(1299).is_none());
    let r = decode(o.poll(1300).unwrap());
    assert_eq!(event_values(&r), [2.0, -2.0]);
}

#[test]
fn an_unconfirmed_unsolicited_response_is_sent_again_unchanged() {
    let mut o = started(unsol(1, 0));
    enable(&mut o, 1, CLASS_2);
    record(&mut o, 0, 0, Class::Two).unwrap();
    let first = o.poll(0).unwrap().to_vec();
    record(&mut o, 1, 1, Class::Two).unwrap();
    assert!(o.poll(CONFIRM_MS - 1).is_none());
    let second = o.poll(CONFIRM_MS).unwrap().to_vec();
    assert_eq!(first, second);
    let seq = decode(&first).control.seq;
    o.on_fragment(&confirm(seq, true), false, CONFIRM_MS + 1);
    assert_eq!(o.released_below(), 1);
    let third = decode(o.poll(CONFIRM_MS + 2).unwrap());
    assert_eq!(event_values(&third), [1.0, -1.0]);
}

#[test]
fn a_class_out_unsolicited_waits_for_its_confirmation_before_a_read_takes_more() {
    let mut o = started(unsol(1, 0));
    enable(&mut o, 1, CLASS_2);
    record(&mut o, 0, 0, Class::Two).unwrap();
    let u = decode(o.poll(0).unwrap());
    record(&mut o, 1, 1, Class::Two).unwrap();
    o.push_record(1, None, 1, &[analog(2, 9.0, Some(Class::One))])
        .unwrap();
    // Record 0 is out unsolicited: a read takes neither it nor record 1
    // after it, so class 2 still arrives oldest first. Class 1 isn't held.
    let r = ask(
        &mut o,
        &request(2, function::READ, &[CLASS_1, CLASS_2].concat()),
        1,
    );
    assert_eq!(event_values(&r), [9.0]);
    assert_eq!(r.iin, Iin::CLASS_2);
    // While the solicited response waits, no new unsolicited one goes, but
    // the confirmations of both count.
    o.on_fragment(&confirm(u.control.seq, true), false, 2);
    assert!(o.poll(2).is_none());
    o.on_fragment(&confirm(2, false), false, 3);
    assert_eq!(o.released_below(), 1);
    let next = decode(o.poll(3).unwrap());
    assert_eq!(event_values(&next), [1.0, -1.0]);
}

#[test]
fn enable_and_disable_take_only_classes_1_to_3() {
    let mut o = started(unsol(1, 0));
    let r = ask(
        &mut o,
        &request(1, function::ENABLE_UNSOLICITED, &CLASS_0),
        0,
    );
    assert_eq!(r.iin, Iin::PARAMETER_ERROR);
    let r = ask(
        &mut o,
        &request(2, function::ENABLE_UNSOLICITED, &[1, 0, 6]),
        0,
    );
    assert_eq!(r.iin, Iin::OBJECT_UNKNOWN);
    let r = ask(
        &mut o,
        &request(3, function::ENABLE_UNSOLICITED, &[60, 2, 0x07, 1]),
        0,
    );
    assert_eq!(r.iin, Iin::PARAMETER_ERROR);
    let r = ask(
        &mut o,
        &request(
            4,
            function::ENABLE_UNSOLICITED,
            &[CLASS_1, CLASS_2, CLASS_3].concat(),
        ),
        0,
    );
    assert_eq!(r.iin, Iin::default());
    assert!(Class::ALL.iter().all(|c| o.unsolicited_enabled(*c)));
}

// A master that loses and confirms at random.

#[derive(Clone, Debug)]
enum Step {
    /// Push a record of `n` events in class 2, or `n` lone class 1 events.
    Push { class_one: bool, n: usize },
    /// Read the classes, with an optional count limit, and confirm or not.
    Read { count: Option<u8>, confirm: bool },
    /// Let time pass, past the confirmation timeout or not.
    Wait { ms: u64 },
    /// Enable or disable unsolicited responses for classes 1 and 2.
    Unsolicited { on: bool },
    /// Poll, confirming any unsolicited response or not.
    Poll { confirm: bool },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (any::<bool>(), 1usize..5).prop_map(|(class_one, n)| Step::Push { class_one, n }),
        (proptest::option::of(1u8..8), any::<bool>())
            .prop_map(|(count, confirm)| Step::Read { count, confirm }),
        prop_oneof![Just(10u64), Just(CONFIRM_MS)].prop_map(|ms| Step::Wait { ms }),
        any::<bool>().prop_map(|on| Step::Unsolicited { on }),
        any::<bool>().prop_map(|confirm| Step::Poll { confirm }),
    ]
}

/// Events a confirmed response carried, as (class one?, record, value).
type Seen = Vec<(bool, Option<u64>, i32)>;

fn take_events(r: &Response, seen: &mut Seen) {
    // Values encode (record or lone number) * 10 + position.
    for o in r.objects.iter().filter(|o| o.group == 32) {
        let v = f32::from_le_bytes(o.data[1..5].try_into().unwrap()) as i32;
        let class_one = o.index == 2;
        let record = (!class_one).then_some((v / 10) as u64);
        seen.push((class_one, record, v));
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn every_event_reaches_the_master_once_in_order_and_in_whole_records(steps in proptest::collection::vec(step(), 1..80)) {
        let mut o = Outstation::<0, 3, 0, 16>::new(config(unsol(3, 50)), 0);
        let mut now = 0u64;
        let mut seq = 0u8;
        let mut next_record = 0u64;
        let mut next_lone = 0i32;
        let mut pushed: Seen = Vec::new();
        let mut seen: Seen = Vec::new();
        for step in steps {
            match step {
                Step::Push { class_one, n } => {
                    let (record, updates): (Option<u64>, Vec<Update>) = if class_one {
                        let base = 100_000 + next_lone;
                        (None, (0..n).map(|i| analog(2, (base + i as i32 * 10) as f32, Some(Class::One))).collect())
                    } else {
                        (Some(next_record), (0..n).map(|i| analog(i as u16 % 2, (next_record as i32 * 10 + i as i32) as f32, Some(Class::Two))).collect())
                    };
                    if o.push_record(now, record, now, &updates).is_ok() {
                        for u in &updates {
                            let Value::Analog(v) = u.value else { unreachable!() };
                            pushed.push((class_one, record, v as i32));
                        }
                        if class_one { next_lone += n as i32 * 10; } else { next_record += 1; }
                    }
                }
                Step::Read { count, confirm: c } => {
                    seq = (seq + 1) & 0x0F;
                    let objects: Vec<u8> = match count {
                        Some(n) => vec![60, 2, 0x07, n, 60, 3, 0x07, n],
                        None => [CLASS_1, CLASS_2].concat(),
                    };
                    let r = decode(o.on_fragment(&request(seq, function::READ, &objects), false, now).unwrap());
                    prop_assert_eq!(r.control.con, !r.objects.is_empty());
                    if c && r.control.con {
                        o.on_fragment(&confirm(seq, false), false, now);
                        take_events(&r, &mut seen);
                    }
                }
                Step::Wait { ms } => now += ms,
                Step::Unsolicited { on } => {
                    seq = (seq + 1) & 0x0F;
                    let f = if on { function::ENABLE_UNSOLICITED } else { function::DISABLE_UNSOLICITED };
                    o.on_fragment(&request(seq, f, &[CLASS_1, CLASS_2].concat()), false, now);
                }
                Step::Poll { confirm: c } => {
                    if let Some(bytes) = o.poll(now) {
                        let r = decode(bytes);
                        prop_assert!(r.control.uns && r.control.con);
                        if c {
                            o.on_fragment(&confirm(r.control.seq, true), false, now);
                            take_events(&r, &mut seen);
                        }
                    }
                }
            }
            // Released records are exactly those whose events were all seen.
            let released = o.released_below();
            let all_seen = |rec: u64| pushed.iter().filter(|p| p.1 == Some(rec)).all(|p| seen.contains(p));
            prop_assert!((0..released).all(all_seen));
            if released < next_record {
                prop_assert!(!all_seen(released) || o.events().any(|e| e.record == Some(released)));
            }
        }
        // Drain: read and confirm until nothing is left.
        for _ in 0..40 {
            now += CONFIRM_MS;
            if let Some(bytes) = o.poll(now) {
                let r = decode(bytes);
                o.on_fragment(&confirm(r.control.seq, true), false, now);
                take_events(&r, &mut seen);
            }
            seq = (seq + 1) & 0x0F;
            let r = decode(o.on_fragment(&request(seq, function::READ, &[CLASS_1, CLASS_2].concat()), false, now).unwrap());
            if r.control.con {
                o.on_fragment(&confirm(seq, false), false, now);
                take_events(&r, &mut seen);
            }
            if o.events().count() == 0 { break; }
        }
        prop_assert_eq!(o.events().count(), 0);
        // Once each, and in order within each class.
        for class_one in [true, false] {
            let p: Vec<_> = pushed.iter().filter(|e| e.0 == class_one).collect();
            let s: Vec<_> = seen.iter().filter(|e| e.0 == class_one).collect();
            prop_assert_eq!(p, s);
        }
        prop_assert_eq!(o.released_below(), next_record);
    }

    #[test]
    fn arbitrary_fragments_never_panic(fragments in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..64), 0..30)) {
        let mut o = Outstation::<2, 3, 1, 8>::new(config(unsol(1, 0)), 0);
        let _ = record_any(&mut o);
        for (i, f) in fragments.iter().enumerate() {
            if let Some(r) = o.on_fragment(f, i % 5 == 0, i as u64) {
                decode(r);
            }
            if let Some(r) = o.poll(i as u64 * 1000) {
                decode(r);
            }
        }
    }
}

fn record_any(o: &mut Outstation<2, 3, 1, 8>) -> Result<(), PushError> {
    o.push_record(0, Some(0), 0, &[analog(0, 1.0, Some(Class::Two))])
}
