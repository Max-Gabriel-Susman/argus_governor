//! Who owns which descriptor, with no I/O: the counting a ring of N
//! descriptors needs, shared by the receive and transmit sides.
//!
//! The device owns the descriptors from its head up to, not including, the
//! tail the driver writes. One descriptor always stays out of its hands, so
//! a full ring (head one past the tail) and an empty one (head at the tail)
//! read differently.

/// The receive side: every descriptor but one is the device's from the
/// start; the driver takes them back in order as the device fills them, and
/// gives each back at once with a fresh buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxRing {
    size: u16,
    next: u16,
}

impl RxRing {
    /// A ring of `size` descriptors, at least 8 and a multiple of 8 (the
    /// length register counts 128-byte blocks).
    pub const fn new(size: u16) -> Self {
        assert!(size >= 8 && size.is_multiple_of(8));
        RxRing { size, next: 0 }
    }

    /// The tail to write once every descriptor holds a buffer.
    pub const fn first_tail(&self) -> u16 {
        self.size - 1
    }

    /// The descriptor the device fills next, which the driver checks.
    pub const fn next(&self) -> u16 {
        self.next
    }

    /// The driver has taken the frame out of `next()` and given the
    /// descriptor its buffer again: the new tail, which hands it back.
    pub fn recycle(&mut self) -> u16 {
        let given_back = self.next;
        self.next = (self.next + 1) % self.size;
        given_back
    }
}

/// The transmit side: the driver fills descriptors at its tail and the
/// device sends them; a descriptor is the driver's again once the device
/// has set its done bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxRing {
    size: u16,
    /// Where the next frame goes; the tail.
    next: u16,
    /// The oldest descriptor not yet seen done.
    oldest: u16,
    in_flight: u16,
}

impl TxRing {
    pub const fn new(size: u16) -> Self {
        assert!(size >= 8 && size.is_multiple_of(8));
        TxRing {
            size,
            next: 0,
            oldest: 0,
            in_flight: 0,
        }
    }

    /// How many descriptors can be filled now.
    pub const fn free(&self) -> u16 {
        self.size - 1 - self.in_flight
    }

    pub const fn in_flight(&self) -> u16 {
        self.in_flight
    }

    /// Takes `count` descriptors in a row (1 for a frame, 2 with a launch
    /// context): the first one's index, or `None` when there aren't enough.
    pub fn claim(&mut self, count: u16) -> Option<u16> {
        if count == 0 || count > self.free() {
            return None;
        }
        let first = self.next;
        self.next = (self.next + count) % self.size;
        self.in_flight += count;
        Some(first)
    }

    /// The tail to write after claiming: one past the last claimed.
    pub const fn tail(&self) -> u16 {
        self.next
    }

    /// The oldest descriptor still in flight, to check for its done bit.
    pub const fn oldest(&self) -> Option<u16> {
        if self.in_flight == 0 {
            None
        } else {
            Some(self.oldest)
        }
    }

    /// The oldest descriptor in flight is done: it's the driver's again.
    pub fn retire(&mut self) {
        assert!(
            self.in_flight > 0,
            "retired a descriptor that wasn't in flight"
        );
        self.oldest = (self.oldest + 1) % self.size;
        self.in_flight -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::VecDeque;

    #[test]
    fn a_receive_ring_hands_back_each_descriptor_in_turn() {
        let mut ring = RxRing::new(8);
        assert_eq!(ring.first_tail(), 7);
        for want in [0, 1, 2, 3, 4, 5, 6, 7, 0] {
            assert_eq!(ring.next(), want);
            assert_eq!(ring.recycle(), want);
        }
    }

    #[test]
    fn a_transmit_ring_keeps_one_descriptor_back() {
        let mut ring = TxRing::new(8);
        assert_eq!(ring.free(), 7);
        assert_eq!(ring.claim(7), Some(0));
        assert_eq!(ring.claim(1), None);
        assert_eq!(ring.tail(), 7);
        ring.retire();
        assert_eq!(ring.claim(1), Some(7));
        assert_eq!(ring.tail(), 0);
        assert_eq!(ring.claim(0), None);
    }

    /// The device's side of a transmit ring: it owns head..tail and finishes
    /// descriptors in order, some at a time.
    #[derive(Clone, Debug)]
    enum TxOp {
        Send(u16),
        DeviceFinishes(u16),
        Reclaim,
    }

    fn tx_op() -> impl Strategy<Value = TxOp> {
        prop_oneof![
            (1u16..3).prop_map(TxOp::Send),
            (0u16..5).prop_map(TxOp::DeviceFinishes),
            Just(TxOp::Reclaim),
        ]
    }

    proptest! {
        /// Against a model of the device, the driver never fills a
        /// descriptor the device owns, never retires one it hasn't finished,
        /// and the tail never laps the head.
        #[test]
        fn the_transmit_ring_never_touches_the_device_s_descriptors(
            size in prop::sample::select(vec![8u16, 16, 32]),
            ops in prop::collection::vec(tx_op(), 0..300),
        ) {
            let mut ring = TxRing::new(size);
            let mut head = 0u16; // the device's next to send
            let mut done = vec![false; size as usize];
            let mut owned: VecDeque<u16> = VecDeque::new();
            for op in ops {
                match op {
                    TxOp::Send(n) => {
                        if let Some(first) = ring.claim(n) {
                            for i in 0..n {
                                let d = (first + i) % size;
                                prop_assert!(!owned.contains(&d), "filled {d}, the device's");
                                done[d as usize] = false;
                                owned.push_back(d);
                            }
                            prop_assert_eq!(ring.tail(), (first + n) % size);
                            prop_assert!(owned.len() < size as usize);
                        }
                    }
                    TxOp::DeviceFinishes(n) => {
                        for _ in 0..n {
                            if head == ring.tail() { break; }
                            done[head as usize] = true;
                            head = (head + 1) % size;
                        }
                    }
                    TxOp::Reclaim => {
                        while let Some(d) = ring.oldest() {
                            if !done[d as usize] { break; }
                            prop_assert_eq!(owned.pop_front(), Some(d));
                            ring.retire();
                        }
                    }
                }
                prop_assert_eq!(ring.in_flight() as usize, owned.len());
            }
        }

        /// The receive ring, against a device that fills descriptors from
        /// its head up to the tail: the driver reads frames in the order
        /// they came, never reads one the device hasn't filled, and the
        /// device never fills one the driver hasn't given back.
        #[test]
        fn the_receive_ring_reads_frames_in_order(
            size in prop::sample::select(vec![8u16, 16, 32]),
            ops in prop::collection::vec(prop_oneof![(0u16..6).prop_map(Some), Just(None)], 0..300),
        ) {
            let mut ring = RxRing::new(size);
            let mut tail = ring.first_tail();
            let mut head = 0u16;
            let mut filled: Vec<Option<u32>> = vec![None; size as usize];
            let (mut sent, mut read) = (0u32, 0u32);
            for op in ops {
                match op {
                    Some(n) => for _ in 0..n {
                        if head == tail { break; } // no free descriptor: dropped
                        prop_assert!(filled[head as usize].is_none());
                        filled[head as usize] = Some(sent);
                        sent += 1;
                        head = (head + 1) % size;
                    },
                    None => while let Some(frame) = filled[ring.next() as usize].take() {
                        prop_assert_eq!(frame, read);
                        read += 1;
                        tail = ring.recycle();
                    },
                }
            }
        }
    }
}
