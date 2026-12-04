//! A fixed number of records in RAM, without an allocator.

use crate::outbox::{Record, Storage};

/// The storage was full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

/// Up to `N` records in a ring, oldest first. Its last sequence number lasts
/// only as long as the value does, which suits the node and the tests. The
/// gateway's storage, in SQLite, survives restarts.
#[derive(Debug)]
pub struct RingStorage<P, const N: usize> {
    slots: [Option<Record<P>>; N],
    /// Where the oldest record is.
    head: usize,
    len: usize,
    last_sequence: Option<u64>,
}

impl<P: Copy, const N: usize> RingStorage<P, N> {
    pub fn new() -> Self {
        Self {
            slots: [None; N],
            head: 0,
            len: 0,
            last_sequence: None,
        }
    }

    /// The `i`th oldest record, for `i` below `len`.
    fn get(&self, i: usize) -> Option<Record<P>> {
        self.slots[(self.head + i) % N]
    }
}

impl<P: Copy, const N: usize> Default for RingStorage<P, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Copy, const N: usize> Storage<P> for RingStorage<P, N> {
    type Error = Full;

    fn push(&mut self, record: Record<P>) -> Result<(), Full> {
        if self.len == N {
            return Err(Full);
        }
        self.slots[(self.head + self.len) % N] = Some(record);
        self.len += 1;
        self.last_sequence = Some(record.sequence);
        Ok(())
    }

    fn first_after(&self, after: Option<u64>) -> Result<Option<Record<P>>, Full> {
        let newer = |record: &Record<P>| after.is_none_or(|after| record.sequence > after);
        Ok((0..self.len).filter_map(|i| self.get(i)).find(newer))
    }

    fn delete_through(&mut self, through: u64) -> Result<(), Full> {
        while self.len > 0 {
            match self.slots[self.head] {
                Some(oldest) if oldest.sequence <= through => {
                    self.slots[self.head] = None;
                    self.head = (self.head + 1) % N;
                    self.len -= 1;
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn len(&self) -> usize {
        self.len
    }

    fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(sequence: u64) -> Record<u32> {
        Record {
            sequence,
            payload: 0,
        }
    }

    fn sequence_after(ring: &RingStorage<u32, 3>, after: Option<u64>) -> Option<u64> {
        let found = ring.first_after(after).unwrap();
        found.map(|record| record.sequence)
    }

    #[test]
    fn it_keeps_records_in_order_across_the_wrap() {
        let mut ring = RingStorage::<u32, 3>::new();
        for sequence in 1..=3 {
            ring.push(record(sequence)).unwrap();
        }
        ring.delete_through(1).unwrap();
        // The ring is full again, and record 4 sits where record 1 was.
        ring.push(record(4)).unwrap();
        assert_eq!(sequence_after(&ring, None), Some(2));
        assert_eq!(sequence_after(&ring, Some(2)), Some(3));
        assert_eq!(sequence_after(&ring, Some(3)), Some(4));
        assert_eq!(sequence_after(&ring, Some(4)), None);
    }

    #[test]
    fn it_is_empty_only_while_it_holds_no_record() {
        let mut ring = RingStorage::<u32, 3>::new();
        assert!(ring.is_empty());
        ring.push(record(1)).unwrap();
        assert!(!ring.is_empty());
        ring.delete_through(1).unwrap();
        assert!(ring.is_empty());
    }

    #[test]
    fn it_refuses_a_record_when_full() {
        let mut ring = RingStorage::<u32, 3>::new();
        for sequence in 1..=3 {
            ring.push(record(sequence)).unwrap();
        }
        assert_eq!(ring.push(record(4)), Err(Full));
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.last_sequence(), Some(3));
    }

    #[test]
    fn emptied_it_still_knows_the_last_sequence() {
        let mut ring = RingStorage::<u32, 3>::new();
        ring.push(record(1)).unwrap();
        ring.push(record(2)).unwrap();
        ring.delete_through(100).unwrap();
        assert!(ring.is_empty());
        assert_eq!(ring.last_sequence(), Some(2));
    }
}
