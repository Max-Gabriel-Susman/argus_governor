//! The transport function: an application fragment split into segments
//! that each fit one link frame, and put back together. Each segment starts
//! with one octet: FIN (0x80) on the last segment of a fragment, FIR (0x40)
//! on the first, and a sequence number in the low six bits that counts up by
//! one per segment, wrapping from 63 to 0.

use crate::link::MAX_USER_DATA;

pub const FIN: u8 = 0x80;
pub const FIR: u8 = 0x40;
const SEQ: u8 = 0x3F;

/// The fragment data one segment carries, after its header octet.
pub const MAX_SEGMENT_DATA: usize = MAX_USER_DATA - 1;

/// The longest application fragment this outstation takes or sends. The
/// public descriptions give 2048 octets as the usual size, and every
/// request this outstation understands is far shorter.
pub const MAX_FRAGMENT: usize = 2048;

/// Why a segment was thrown away. Except for [`Discard::Empty`] and
/// [`Discard::NoFirst`], the fragment being put together goes with it, and
/// the next one has to start again with FIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discard {
    /// No header octet.
    Empty,
    /// A segment without FIR while no fragment is being put together.
    NoFirst,
    /// A segment without FIR whose sequence number isn't the one after the
    /// last segment's.
    Sequence { expected: u8, got: u8 },
    /// More than [`MAX_FRAGMENT`] octets.
    TooLong,
}

/// Puts fragments back together from segments.
pub struct Reassembler {
    buf: [u8; MAX_FRAGMENT],
    len: usize,
    next_seq: u8,
    active: bool,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Reassembler {
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_FRAGMENT],
            len: 0,
            next_seq: 0,
            active: false,
        }
    }

    /// Takes one segment, the user data of one link frame. Returns the
    /// fragment when the segment ends it. A segment with FIR starts a new
    /// fragment whatever its sequence number, dropping any fragment left
    /// unfinished.
    pub fn push(&mut self, segment: &[u8]) -> Result<Option<&[u8]>, Discard> {
        let (&header, data) = segment.split_first().ok_or(Discard::Empty)?;
        let seq = header & SEQ;
        if header & FIR != 0 {
            self.len = 0;
            self.active = true;
        } else if !self.active {
            return Err(Discard::NoFirst);
        } else if seq != self.next_seq {
            self.active = false;
            return Err(Discard::Sequence {
                expected: self.next_seq,
                got: seq,
            });
        }
        if self.len + data.len() > MAX_FRAGMENT {
            self.active = false;
            return Err(Discard::TooLong);
        }
        self.buf[self.len..self.len + data.len()].copy_from_slice(data);
        self.len += data.len();
        self.next_seq = (seq + 1) & SEQ;
        if header & FIN != 0 {
            self.active = false;
            return Ok(Some(&self.buf[..self.len]));
        }
        Ok(None)
    }
}

/// Splits fragments into segments, keeping the sequence number from one
/// fragment to the next.
#[derive(Default)]
pub struct Segmenter {
    seq: u8,
}

impl Segmenter {
    pub const fn new() -> Self {
        Self { seq: 0 }
    }

    /// The segments of `fragment`, in order. An empty fragment has none.
    pub fn segments<'a>(&'a mut self, fragment: &'a [u8]) -> Segments<'a> {
        Segments {
            seq: &mut self.seq,
            chunks: fragment.chunks(MAX_SEGMENT_DATA),
            first: true,
        }
    }
}

/// One segment: its header octet and the fragment's octets it carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    pub header: u8,
    pub data: &'a [u8],
}

impl Segment<'_> {
    /// Writes the segment into `out`, which must hold [`MAX_USER_DATA`]
    /// octets, and returns its length.
    pub fn write(&self, out: &mut [u8; MAX_USER_DATA]) -> usize {
        out[0] = self.header;
        out[1..=self.data.len()].copy_from_slice(self.data);
        1 + self.data.len()
    }
}

pub struct Segments<'a> {
    seq: &'a mut u8,
    chunks: core::slice::Chunks<'a, u8>,
    first: bool,
}

impl<'a> Iterator for Segments<'a> {
    type Item = Segment<'a>;

    fn next(&mut self) -> Option<Segment<'a>> {
        let data = self.chunks.next()?;
        let mut header = *self.seq;
        if self.first {
            header |= FIR;
            self.first = false;
        }
        if self.chunks.len() == 0 {
            header |= FIN;
        }
        *self.seq = (*self.seq + 1) & SEQ;
        Some(Segment { header, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::vec::Vec;

    #[test]
    fn a_short_fragment_is_one_segment_with_fir_and_fin() {
        let mut s = Segmenter::new();
        let segments: Vec<_> = s.segments(&[1, 2, 3]).collect();
        assert_eq!(
            segments,
            [Segment {
                header: 0xC0,
                data: &[1, 2, 3]
            }]
        );
        let segments: Vec<_> = s.segments(&[4]).collect();
        assert_eq!(
            segments,
            [Segment {
                header: 0xC1,
                data: &[4]
            }]
        );
    }

    #[test]
    fn a_long_fragment_is_split_at_249_octets() {
        let fragment: Vec<u8> = (0..600).map(|i| i as u8).collect();
        let mut s = Segmenter::new();
        let segments: Vec<_> = s.segments(&fragment).collect();
        let headers: Vec<u8> = segments.iter().map(|s| s.header).collect();
        let lens: Vec<usize> = segments.iter().map(|s| s.data.len()).collect();
        assert_eq!(headers, [0x40, 0x01, 0x82]);
        assert_eq!(lens, [249, 249, 102]);
    }

    #[test]
    fn the_sequence_number_wraps_from_63_to_0() {
        let mut s = Segmenter { seq: 63 };
        let headers: Vec<u8> = s.segments(&[0; 300]).map(|s| s.header).collect();
        assert_eq!(headers, [0x7F, 0x80]);
    }

    #[test]
    fn segments_are_put_back_together() {
        let mut r = Reassembler::new();
        assert_eq!(r.push(&[0x45, 1, 2]), Ok(None));
        assert_eq!(r.push(&[0x06, 3]), Ok(None));
        assert_eq!(r.push(&[0x87, 4]), Ok(Some(&[1u8, 2, 3, 4][..])));
    }

    #[test]
    fn a_segment_out_of_sequence_drops_the_fragment() {
        let mut r = Reassembler::new();
        assert_eq!(r.push(&[0x45, 1]), Ok(None));
        assert_eq!(
            r.push(&[0x87, 2]),
            Err(Discard::Sequence {
                expected: 6,
                got: 7
            })
        );
        assert_eq!(r.push(&[0x86, 2]), Err(Discard::NoFirst));
    }

    #[test]
    fn a_segment_without_fir_needs_one_before_it() {
        let mut r = Reassembler::new();
        assert_eq!(r.push(&[0x80, 1]), Err(Discard::NoFirst));
        assert_eq!(r.push(&[]), Err(Discard::Empty));
    }

    #[test]
    fn fir_starts_again_whatever_came_before() {
        let mut r = Reassembler::new();
        assert_eq!(r.push(&[0x40, 1]), Ok(None));
        assert_eq!(r.push(&[0xE0, 9]), Ok(Some(&[9u8][..])));
    }

    #[test]
    fn a_fragment_longer_than_2048_is_dropped() {
        let mut r = Reassembler::new();
        let mut seq = 0u8;
        let mut segment = [0u8; MAX_USER_DATA];
        let mut result = Ok(None);
        for i in 0..9 {
            segment[0] = seq | if i == 0 { FIR } else { 0 };
            seq = (seq + 1) & SEQ;
            result = r.push(&segment);
        }
        assert_eq!(result, Err(Discard::TooLong));
    }

    proptest! {
        #[test]
        fn fragments_round_trip(
            fragments in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..=MAX_FRAGMENT), 1..4),
            start in 0u8..64,
        ) {
            let mut s = Segmenter { seq: start };
            let mut r = Reassembler::new();
            let mut buf = [0u8; MAX_USER_DATA];
            for fragment in &fragments {
                let mut got = None;
                for segment in s.segments(fragment) {
                    prop_assert!(got.is_none());
                    let n = segment.write(&mut buf);
                    got = r.push(&buf[..n]).unwrap().map(|f| f.to_vec());
                }
                prop_assert_eq!(got.as_ref(), Some(fragment));
            }
        }

        #[test]
        fn arbitrary_segments_never_panic(segments in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..=MAX_USER_DATA), 0..40)) {
            let mut r = Reassembler::new();
            for segment in segments {
                if let Ok(Some(fragment)) = r.push(&segment) {
                    prop_assert!(fragment.len() <= MAX_FRAGMENT);
                }
            }
        }
    }
}
