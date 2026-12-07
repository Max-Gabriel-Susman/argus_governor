//! Frames against worked examples, the parser's recovery from corrupt and
//! stray octets, the secondary station's rules case by case, and property
//! tests: round trips, arbitrary octets never panicking, and a flipped bit
//! never passing as a frame.

use std::vec::Vec;

use proptest::prelude::*;

use super::*;

fn frame(header: Header, data: &[u8]) -> Vec<u8> {
    let mut out = [0u8; MAX_FRAME];
    let n = encode(header, data, &mut out).unwrap();
    out[..n].to_vec()
}

/// Every result the parser gives for `bytes`, with each frame's user data.
fn parse_all(parser: &mut Parser, bytes: &[u8]) -> Vec<Result<(Header, Vec<u8>), Error>> {
    let mut out = Vec::new();
    for &b in bytes {
        if let Some(r) = parser.push(b) {
            out.push(r.map(|h| (h, parser.user_data().to_vec())));
        }
    }
    out
}

fn master_frame(function: u8, fcb: bool, fcv: bool, destination: u16) -> Header {
    Header {
        control: Control {
            dir: true,
            prm: true,
            fcb,
            fcv,
            function,
        },
        destination,
        source: 1024,
    }
}

#[test]
fn frame_lengths_count_a_crc_per_block() {
    assert_eq!(frame_len(0), 10);
    assert_eq!(frame_len(1), 13);
    assert_eq!(frame_len(16), 28);
    assert_eq!(frame_len(17), 31);
    assert_eq!(MAX_FRAME, 292);
}

#[test]
fn a_published_reset_link_states_frame_parses() {
    // From the worked frames in opendnp3's tests (docs/references.md): the
    // master at 1024 resets the link of the outstation at 1.
    let bytes = [0x05, 0x64, 0x05, 0xC0, 0x01, 0x00, 0x00, 0x04, 0xE9, 0x21];
    let mut parser = Parser::new();
    let got = parse_all(&mut parser, &bytes);
    let header = master_frame(primary::RESET_LINK_STATES, false, false, 1);
    assert_eq!(got, [Ok((header, Vec::new()))]);
    assert_eq!(frame(header, &[]), bytes);
}

#[test]
fn user_data_is_split_into_blocks_of_sixteen_each_with_its_crc() {
    let data: Vec<u8> = (0..20).collect();
    let header = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    let bytes = frame(header, &data);
    assert_eq!(bytes.len(), 10 + 16 + 2 + 4 + 2);
    assert_eq!(bytes[2], 25);
    assert_eq!(&bytes[10..26], &data[..16]);
    assert!(crc::check(&bytes[10..28]));
    assert_eq!(&bytes[28..32], &data[16..]);
    assert!(crc::check(&bytes[28..34]));
}

#[test]
fn more_than_250_octets_or_a_short_buffer_is_refused() {
    let header = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    let mut out = [0u8; 400];
    assert_eq!(encode(header, &[0; 251], &mut out), Err(Error::TooLong));
    assert_eq!(
        encode(header, &[0; 20], &mut out[..33]),
        Err(Error::TooLong)
    );
}

#[test]
fn stray_octets_before_a_frame_are_skipped() {
    let header = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    let good = frame(header, b"hello");
    let mut bytes = std::vec![0x00, 0x05, 0x05, 0x64];
    bytes.extend_from_slice(&good);
    // The 05 64 before the frame starts a header that fails its CRC, and the
    // parser finds the real one inside it.
    let mut parser = Parser::new();
    let got = parse_all(&mut parser, &bytes);
    assert_eq!(
        got,
        [Err(Error::HeaderCrc), Ok((header, b"hello".to_vec()))]
    );
}

#[test]
fn a_bad_header_crc_loses_only_that_frame() {
    let header = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    let mut bad = frame(header, b"one");
    bad[8] ^= 0x01;
    let good = frame(header, b"two");
    let mut bytes = bad;
    bytes.extend_from_slice(&good);
    let mut parser = Parser::new();
    let got = parse_all(&mut parser, &bytes);
    assert_eq!(got, [Err(Error::HeaderCrc), Ok((header, b"two".to_vec()))]);
}

#[test]
fn a_bad_body_crc_throws_the_frame_away() {
    let header = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    let mut bad = frame(header, &[7; 40]);
    bad[30] ^= 0x80;
    let good = frame(header, b"two");
    let mut bytes = bad;
    bytes.extend_from_slice(&good);
    let mut parser = Parser::new();
    let got = parse_all(&mut parser, &bytes);
    assert_eq!(got, [Err(Error::BodyCrc), Ok((header, b"two".to_vec()))]);
}

#[test]
fn a_length_under_five_is_refused() {
    let mut bytes = [0x05, 0x64, 0x04, 0xC0, 0x01, 0x00, 0x00, 0x04, 0, 0];
    let c = crc::crc(&bytes[..8]);
    bytes[8..].copy_from_slice(&c.to_le_bytes());
    let mut parser = Parser::new();
    assert_eq!(parse_all(&mut parser, &bytes), [Err(Error::Length(4))]);
}

#[test]
fn reserved_and_broadcast_addresses() {
    assert!(valid_destination(0));
    assert!(valid_destination(0xFFEF));
    for a in 0xFFF0..=0xFFFC {
        assert!(!valid_destination(a), "{a:04X}");
        assert!(!is_broadcast(a));
    }
    for a in 0xFFFD..=0xFFFF {
        assert!(valid_destination(a));
        assert!(is_broadcast(a));
    }
}

// The secondary station's rules.

fn ack(function: u8) -> Option<Header> {
    Some(Header {
        control: Control {
            dir: false,
            prm: false,
            fcb: false,
            fcv: false,
            function,
        },
        destination: 1024,
        source: 1,
    })
}

#[test]
fn reset_link_states_is_acknowledged() {
    let mut s = Secondary::new(1, 1024);
    assert!(!s.is_reset());
    let r = s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    assert_eq!(
        r,
        Received {
            reply: ack(secondary::ACK),
            deliver: None
        }
    );
    assert!(s.is_reset());
}

#[test]
fn confirmed_user_data_waits_for_a_reset() {
    let mut s = Secondary::new(1, 1024);
    let data = master_frame(primary::CONFIRMED_USER_DATA, true, true, 1);
    assert_eq!(s.on_frame(&data), Received::default());
    s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    let r = s.on_frame(&data);
    assert_eq!(
        r,
        Received {
            reply: ack(secondary::ACK),
            deliver: Some(Delivery::Addressed)
        }
    );
}

#[test]
fn a_repeated_frame_count_bit_is_acknowledged_but_not_delivered_again() {
    let mut s = Secondary::new(1, 1024);
    s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    let first = master_frame(primary::CONFIRMED_USER_DATA, true, true, 1);
    let second = master_frame(primary::CONFIRMED_USER_DATA, false, true, 1);
    assert_eq!(s.on_frame(&first).deliver, Some(Delivery::Addressed));
    let again = s.on_frame(&first);
    assert_eq!(
        again,
        Received {
            reply: ack(secondary::ACK),
            deliver: None
        }
    );
    assert_eq!(s.on_frame(&second).deliver, Some(Delivery::Addressed));
    // A new reset expects 1 again.
    s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    assert_eq!(s.on_frame(&first).deliver, Some(Delivery::Addressed));
}

#[test]
fn test_link_states_toggles_the_bit_only_when_it_matches() {
    let mut s = Secondary::new(1, 1024);
    let test1 = master_frame(primary::TEST_LINK_STATES, true, true, 1);
    assert_eq!(s.on_frame(&test1), Received::default());
    s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    assert_eq!(s.on_frame(&test1).reply, ack(secondary::ACK));
    // The same bit again is a repeat: acknowledged, expected bit unchanged.
    assert_eq!(s.on_frame(&test1).reply, ack(secondary::ACK));
    let data0 = master_frame(primary::CONFIRMED_USER_DATA, false, true, 1);
    assert_eq!(s.on_frame(&data0).deliver, Some(Delivery::Addressed));
}

#[test]
fn unconfirmed_user_data_is_delivered_unanswered_even_before_a_reset() {
    let mut s = Secondary::new(1, 1024);
    let r = s.on_frame(&master_frame(
        primary::UNCONFIRMED_USER_DATA,
        false,
        false,
        1,
    ));
    assert_eq!(
        r,
        Received {
            reply: None,
            deliver: Some(Delivery::Addressed)
        }
    );
}

#[test]
fn request_link_status_is_answered() {
    let mut s = Secondary::new(1, 1024);
    let r = s.on_frame(&master_frame(primary::REQUEST_LINK_STATUS, false, false, 1));
    assert_eq!(r.reply, ack(secondary::LINK_STATUS));
}

#[test]
fn an_unknown_function_is_not_supported() {
    let mut s = Secondary::new(1, 1024);
    let r = s.on_frame(&master_frame(0x7, false, false, 1));
    assert_eq!(
        r,
        Received {
            reply: ack(secondary::NOT_SUPPORTED),
            deliver: None
        }
    );
}

#[test]
fn a_wrong_fcv_is_ignored() {
    let mut s = Secondary::new(1, 1024);
    assert_eq!(
        s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, true, 1)),
        Received::default()
    );
    assert_eq!(
        s.on_frame(&master_frame(
            primary::UNCONFIRMED_USER_DATA,
            false,
            true,
            1
        )),
        Received::default()
    );
    s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    assert_eq!(
        s.on_frame(&master_frame(primary::CONFIRMED_USER_DATA, true, false, 1)),
        Received::default()
    );
}

#[test]
fn frames_for_others_from_others_or_from_outstations_are_ignored() {
    let mut s = Secondary::new(1, 1024);
    let to_other = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 2);
    assert_eq!(s.on_frame(&to_other), Received::default());
    let mut from_other = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    from_other.source = 99;
    assert_eq!(s.on_frame(&from_other), Received::default());
    let mut from_outstation = master_frame(primary::UNCONFIRMED_USER_DATA, false, false, 1);
    from_outstation.control.dir = false;
    assert_eq!(s.on_frame(&from_outstation), Received::default());
    let mut secondary_frame = master_frame(secondary::ACK, false, false, 1);
    secondary_frame.control.prm = false;
    assert_eq!(s.on_frame(&secondary_frame), Received::default());
}

#[test]
fn a_broadcast_delivers_user_data_and_answers_nothing() {
    let mut s = Secondary::new(1, 1024);
    for address in 0xFFFD..=0xFFFF {
        let r = s.on_frame(&master_frame(
            primary::UNCONFIRMED_USER_DATA,
            false,
            false,
            address,
        ));
        assert_eq!(
            r,
            Received {
                reply: None,
                deliver: Some(Delivery::Broadcast)
            }
        );
        let r = s.on_frame(&master_frame(
            primary::RESET_LINK_STATES,
            false,
            false,
            address,
        ));
        assert_eq!(r, Received::default());
        let r = s.on_frame(&master_frame(
            primary::REQUEST_LINK_STATUS,
            false,
            false,
            address,
        ));
        assert_eq!(r, Received::default());
    }
    s.on_frame(&master_frame(primary::RESET_LINK_STATES, false, false, 1));
    let r = s.on_frame(&master_frame(
        primary::CONFIRMED_USER_DATA,
        true,
        true,
        0xFFFF,
    ));
    assert_eq!(
        r,
        Received {
            reply: None,
            deliver: Some(Delivery::Broadcast)
        }
    );
}

#[test]
fn the_outstations_own_data_goes_unconfirmed_to_the_master() {
    let s = Secondary::new(1, 1024);
    let h = s.data_header();
    assert_eq!(h.control.to_byte(), 0x44);
    assert_eq!((h.destination, h.source), (1024, 1));
}

fn any_header() -> impl Strategy<Value = Header> {
    (any::<u8>(), any::<u16>(), any::<u16>()).prop_map(|(c, destination, source)| Header {
        control: Control::from_byte(c),
        destination,
        source,
    })
}

proptest! {
    #[test]
    fn the_control_octet_round_trips(b in any::<u8>()) {
        prop_assert_eq!(Control::from_byte(b).to_byte(), b);
    }

    #[test]
    fn frames_round_trip(header in any_header(), data in proptest::collection::vec(any::<u8>(), 0..=MAX_USER_DATA)) {
        let bytes = frame(header, &data);
        prop_assert_eq!(bytes.len(), frame_len(data.len()));
        let mut parser = Parser::new();
        let got = parse_all(&mut parser, &bytes);
        prop_assert_eq!(got, std::vec![Ok((header, data))]);
    }

    #[test]
    fn a_frame_is_found_after_stray_octets(
        stray in proptest::collection::vec(any::<u8>().prop_filter("no start octet", |b| *b != START[0]), 0..64),
        header in any_header(),
        data in proptest::collection::vec(any::<u8>(), 0..40),
    ) {
        let mut bytes = stray;
        bytes.extend_from_slice(&frame(header, &data));
        let mut parser = Parser::new();
        prop_assert_eq!(parse_all(&mut parser, &bytes), std::vec![Ok((header, data))]);
    }

    #[test]
    fn a_flipped_bit_never_passes_as_a_frame(
        header in any_header(),
        data in proptest::collection::vec(any::<u8>(), 0..60),
        bit in any::<usize>(),
    ) {
        let mut bytes = frame(header, &data);
        let bit = bit % (bytes.len() * 8);
        bytes[bit / 8] ^= 1 << (bit % 8);
        let mut parser = Parser::new();
        let got = parse_all(&mut parser, &bytes);
        prop_assert!(got.iter().all(|r| r.is_err()), "{:?}", got);
    }

    #[test]
    fn arbitrary_octets_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..2000)) {
        let mut parser = Parser::new();
        let mut secondary = Secondary::new(1, 1024);
        for b in bytes {
            if let Some(Ok(h)) = parser.push(b) {
                prop_assert!(parser.user_data().len() <= MAX_USER_DATA);
                secondary.on_frame(&h);
            }
        }
    }
}
