//! The layers put together over a stream of octets: octets from the master
//! go through the link layer's parser and rules, the transport function and
//! the outstation, and what comes back goes out as frames. Still no I/O: the
//! caller hands octets in and gets frames to write through a closure, the
//! same over TCP and a serial line.
//!
//! A channel's link state belongs to one connection: make a new channel for
//! each, and keep the outstation, whose events must outlast a dropped
//! connection.

use crate::link::{self, Delivery, MAX_FRAME, MAX_USER_DATA, Parser, Secondary};
use crate::outstation::Outstation;
use crate::transport::{Reassembler, Segmenter};

/// What a channel has seen, for logs and the health line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub frames: u64,
    /// Frames thrown away for a bad CRC or length.
    pub bad_frames: u64,
    /// Segments thrown away by the transport function.
    pub bad_segments: u64,
    pub fragments: u64,
}

pub struct Channel {
    parser: Parser,
    secondary: Secondary,
    reassembler: Reassembler,
    segmenter: Segmenter,
    counts: Counts,
}

impl Channel {
    /// A channel for the outstation at `address`, talking to the master at
    /// `master`.
    pub fn new(address: u16, master: u16) -> Self {
        Self {
            parser: Parser::new(),
            secondary: Secondary::new(address, master),
            reassembler: Reassembler::new(),
            segmenter: Segmenter::new(),
            counts: Counts::default(),
        }
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// Takes octets from the master, and writes each frame to send back
    /// through `send`.
    pub fn receive<const B: usize, const A: usize, const C: usize, const E: usize>(
        &mut self,
        outstation: &mut Outstation<B, A, C, E>,
        bytes: &[u8],
        now_ms: u64,
        send: &mut impl FnMut(&[u8]),
    ) {
        for &b in bytes {
            let header = match self.parser.push(b) {
                None => continue,
                Some(Err(_)) => {
                    self.counts.bad_frames += 1;
                    continue;
                }
                Some(Ok(header)) => header,
            };
            self.counts.frames += 1;
            let received = self.secondary.on_frame(&header);
            if let Some(reply) = received.reply {
                let mut frame = [0u8; MAX_FRAME];
                let n = link::encode(reply, &[], &mut frame).expect("an empty frame fits");
                send(&frame[..n]);
            }
            let Some(delivery) = received.deliver else {
                continue;
            };
            let fragment = match self.reassembler.push(self.parser.user_data()) {
                Ok(Some(fragment)) => fragment,
                Ok(None) => continue,
                Err(_) => {
                    self.counts.bad_segments += 1;
                    continue;
                }
            };
            self.counts.fragments += 1;
            let broadcast = delivery == Delivery::Broadcast;
            if let Some(response) = outstation.on_fragment(fragment, broadcast, now_ms) {
                send_fragment(&mut self.segmenter, &self.secondary, response, send);
            }
        }
    }

    /// Moves the outstation's timers on, and writes any unsolicited
    /// response through `send`.
    pub fn poll<const B: usize, const A: usize, const C: usize, const E: usize>(
        &mut self,
        outstation: &mut Outstation<B, A, C, E>,
        now_ms: u64,
        send: &mut impl FnMut(&[u8]),
    ) {
        if let Some(response) = outstation.poll(now_ms) {
            send_fragment(&mut self.segmenter, &self.secondary, response, send);
        }
    }
}

fn send_fragment(
    segmenter: &mut Segmenter,
    secondary: &Secondary,
    fragment: &[u8],
    send: &mut impl FnMut(&[u8]),
) {
    let header = secondary.data_header();
    let mut segment = [0u8; MAX_USER_DATA];
    let mut frame = [0u8; MAX_FRAME];
    for s in segmenter.segments(fragment) {
        let n = s.write(&mut segment);
        let len = link::encode(header, &segment[..n], &mut frame).expect("a segment fits a frame");
        send(&frame[..len]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{Control, Header, primary, secondary};
    use crate::outstation::{Config, Unsolicited, Update};
    use crate::points::{Class, Value, flags};
    use std::vec;
    use std::vec::Vec;

    type Station = Outstation<1, 2, 0, 16>;

    /// The master's side, as octets: frames to send and the fragments
    /// taken out of what comes back.
    struct Master {
        segmenter: Segmenter,
        parser: Parser,
        reassembler: Reassembler,
    }

    impl Master {
        fn new() -> Self {
            Self {
                segmenter: Segmenter::new(),
                parser: Parser::new(),
                reassembler: Reassembler::new(),
            }
        }

        fn frame(function: u8, fcb: bool, fcv: bool, data: &[u8]) -> Vec<u8> {
            let header = Header {
                control: Control {
                    dir: true,
                    prm: true,
                    fcb,
                    fcv,
                    function,
                },
                destination: 10,
                source: 1,
            };
            let mut out = [0u8; MAX_FRAME];
            let n = link::encode(header, data, &mut out).unwrap();
            out[..n].to_vec()
        }

        fn request(&mut self, fragment: &[u8]) -> Vec<u8> {
            let mut bytes = Vec::new();
            let mut segment = [0u8; MAX_USER_DATA];
            for s in self.segmenter.segments(fragment) {
                let n = s.write(&mut segment);
                bytes.extend(Self::frame(
                    primary::UNCONFIRMED_USER_DATA,
                    false,
                    false,
                    &segment[..n],
                ));
            }
            bytes
        }

        /// The link headers and application fragments in `bytes`.
        fn take(&mut self, bytes: &[u8]) -> (Vec<Header>, Vec<Vec<u8>>) {
            let mut headers = Vec::new();
            let mut fragments = Vec::new();
            for &b in bytes {
                if let Some(Ok(h)) = self.parser.push(b) {
                    headers.push(h);
                    if h.control.prm
                        && let Ok(Some(f)) = self.reassembler.push(self.parser.user_data())
                    {
                        fragments.push(f.to_vec());
                    }
                }
            }
            (headers, fragments)
        }
    }

    fn exchange(channel: &mut Channel, o: &mut Station, bytes: &[u8], now: u64) -> Vec<u8> {
        let mut out = Vec::new();
        channel.receive(o, bytes, now, &mut |f| out.extend_from_slice(f));
        out
    }

    fn config(unsolicited: Option<Unsolicited>) -> Config {
        Config {
            confirm_timeout_ms: 1000,
            unsolicited,
        }
    }

    #[test]
    fn a_reset_and_a_class_0_read_over_octets() {
        let mut o = Station::new(config(None), 0);
        let mut channel = Channel::new(10, 1);
        let mut master = Master::new();
        let out = exchange(
            &mut channel,
            &mut o,
            &Master::frame(primary::RESET_LINK_STATES, false, false, &[]),
            0,
        );
        let (headers, _) = master.take(&out);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].control.function, secondary::ACK);
        assert_eq!((headers[0].destination, headers[0].source), (1, 10));

        let out = exchange(
            &mut channel,
            &mut o,
            &master.request(&[0xC1, 0x01, 60, 1, 6]),
            0,
        );
        let (headers, fragments) = master.take(&out);
        assert_eq!(
            headers[0].control.to_byte(),
            0x44,
            "unconfirmed user data, from an outstation"
        );
        assert_eq!(fragments.len(), 1);
        let f = &fragments[0];
        assert_eq!(&f[..4], [0xC1, 0x81, 0x80, 0x00]);
        // g1v2 index 0, then g30v5 indexes 0 and 1.
        assert_eq!(&f[4..9], [1, 2, 0, 0, 0]);
        assert_eq!(f.len(), 4 + 6 + 5 + 2 * 5);
        assert_eq!(
            channel.counts(),
            Counts {
                frames: 2,
                bad_frames: 0,
                bad_segments: 0,
                fragments: 1
            }
        );
    }

    #[test]
    fn confirmed_user_data_is_acknowledged_and_answered() {
        let mut o = Station::new(config(None), 0);
        let mut channel = Channel::new(10, 1);
        let mut master = Master::new();
        exchange(
            &mut channel,
            &mut o,
            &Master::frame(primary::RESET_LINK_STATES, false, false, &[]),
            0,
        );
        let data = [0xC0, 0xC0, 0x01, 60, 1, 6];
        let out = exchange(
            &mut channel,
            &mut o,
            &Master::frame(primary::CONFIRMED_USER_DATA, true, true, &data),
            0,
        );
        let (headers, fragments) = master.take(&out);
        assert_eq!(headers[0].control.function, secondary::ACK);
        assert_eq!(fragments.len(), 1);
        // The same frame again: acknowledged, not answered twice.
        let out = exchange(
            &mut channel,
            &mut o,
            &Master::frame(primary::CONFIRMED_USER_DATA, true, true, &data),
            0,
        );
        let (headers, fragments) = master.take(&out);
        assert_eq!(headers.len(), 1);
        assert!(fragments.is_empty());
    }

    #[test]
    fn a_long_response_goes_out_in_several_frames() {
        let mut o = Outstation::<0, 1, 0, 200>::new(config(None), 0);
        for seq in 0..100 {
            o.push_record(
                0,
                Some(seq),
                seq,
                &[Update {
                    index: 0,
                    value: Value::Analog(seq as f32),
                    flags: flags::ONLINE,
                    class: Some(Class::Two),
                }],
            )
            .unwrap();
        }
        let mut channel = Channel::new(10, 1);
        let mut master = Master::new();
        let mut out = Vec::new();
        channel.receive(
            &mut o,
            &master.request(&[0xC2, 0x01, 60, 3, 6]),
            0,
            &mut |f| out.extend_from_slice(f),
        );
        let (headers, fragments) = master.take(&out);
        assert!(headers.len() >= 6);
        assert_eq!(fragments.len(), 1);
        // 100 analog events of 2 + 11 octets under one header.
        assert_eq!(fragments[0].len(), 4 + 5 + 100 * 13);
    }

    #[test]
    fn the_null_unsolicited_response_goes_out_on_a_poll() {
        let unsol = Unsolicited {
            count: [1; 3],
            hold_ms: [0; 3],
        };
        let mut o = Station::new(config(Some(unsol)), 0);
        let mut channel = Channel::new(10, 1);
        let mut master = Master::new();
        let mut out = Vec::new();
        channel.poll(&mut o, 0, &mut |f| out.extend_from_slice(f));
        let (_, fragments) = master.take(&out);
        assert_eq!(fragments, [vec![0xF0, 0x82, 0x80, 0x00]]);
    }

    #[test]
    fn corrupt_frames_are_counted_and_skipped() {
        let mut o = Station::new(config(None), 0);
        let mut channel = Channel::new(10, 1);
        let mut master = Master::new();
        let mut bytes = master.request(&[0xC1, 0x01, 60, 1, 6]);
        bytes[12] ^= 0xFF;
        let good = master.request(&[0xC2, 0x01, 60, 1, 6]);
        bytes.extend(good);
        let out = exchange(&mut channel, &mut o, &bytes, 0);
        let (_, fragments) = master.take(&out);
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0][0], 0xC2);
        assert_eq!(channel.counts().bad_frames, 1);
    }
}
