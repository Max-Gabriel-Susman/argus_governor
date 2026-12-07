//! The event buffer: every event kept, oldest first, until the master
//! confirms a response that carried it.
//!
//! The buffer has a fixed capacity and never deletes an event to make room:
//! a record that doesn't fit is refused, and its owner keeps it (the
//! gateway's store does) and offers it again once confirmations have made
//! room. An event can come from a record, a number its owner gives it, and
//! [`Buffer::released_below`] says which records have none of their events
//! left, so the owner can delete them in turn.
//!
//! While a response that carries an event waits for its confirmation, the
//! event is marked with that response, solicited or unsolicited, so the
//! other kind of response doesn't send it too. A confirmation deletes the
//! events its response marked; a timeout or a new request unmarks them, and
//! they go out again in a later response.

use crate::points::{Class, Point};

/// Which response, if any, carries an event while its confirmation is
/// awaited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Free,
    Solicited,
    Unsolicited,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Event {
    pub index: u16,
    pub point: Point,
    pub class: Class,
    /// When the value was taken, which goes out with it.
    pub time_ms: u64,
    /// When the event entered the buffer, on the outstation's clock, for
    /// the hold time of unsolicited responses. A replayed record's time can
    /// be hours old; how long it has waited here is what counts.
    pub queued_ms: u64,
    pub record: Option<u64>,
    pub mark: Mark,
}

impl Event {
    /// The events of one record sit next to each other in the buffer, and
    /// an event with no record is a group of its own.
    pub fn same_group(&self, other: &Event) -> bool {
        self.record.is_some() && self.record == other.record
    }
}

pub struct Buffer<const E: usize> {
    events: [Option<Event>; E],
    len: usize,
    /// The record after the last one pushed.
    next_record: u64,
}

impl<const E: usize> Default for Buffer<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const E: usize> Buffer<E> {
    pub const fn new() -> Self {
        Self {
            events: [None; E],
            len: 0,
            next_record: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn room(&self) -> usize {
        E - self.len
    }

    /// The record numbers already used: a new record must be at least this.
    pub fn next_record(&self) -> u64 {
        self.next_record
    }

    /// Adds events, all or none. The caller has checked [`Buffer::room`]
    /// and the record's number.
    pub fn push(&mut self, events: impl Iterator<Item = Event>) {
        for event in events {
            assert!(self.len < E, "push past the room checked");
            if let Some(record) = event.record {
                debug_assert!(record >= self.next_record || Some(record) == self.last_record());
                self.next_record = self.next_record.max(record + 1);
            }
            self.events[self.len] = Some(event);
            self.len += 1;
        }
    }

    fn last_record(&self) -> Option<u64> {
        self.iter().last().and_then(|e| e.record)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Event> {
        self.events[..self.len].iter().flatten()
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut Event> {
        self.events[..self.len].get_mut(i).and_then(Option::as_mut)
    }

    pub fn get(&self, i: usize) -> Option<&Event> {
        self.events[..self.len].get(i).and_then(Option::as_ref)
    }

    /// Unmarks the events marked `mark`, after a timeout or a new request.
    pub fn unmark(&mut self, mark: Mark) {
        for event in self.events[..self.len].iter_mut().flatten() {
            if event.mark == mark {
                event.mark = Mark::Free;
            }
        }
    }

    /// Deletes the events marked `mark`, after a confirmation, keeping the
    /// rest in order. Returns how many went.
    pub fn remove(&mut self, mark: Mark) -> usize {
        let mut kept = 0;
        for i in 0..self.len {
            let event = self.events[i].take();
            match event {
                Some(event) if event.mark == mark => {}
                other => {
                    self.events[kept] = other;
                    kept += 1;
                }
            }
        }
        let removed = self.len - kept;
        self.len = kept;
        removed
    }

    /// Whether any unmarked event of `class` is waiting.
    pub fn waiting(&self, class: Class) -> bool {
        self.iter()
            .any(|e| e.class == class && e.mark == Mark::Free)
    }

    /// The unmarked events of `class`, and when the oldest of them was
    /// queued.
    pub fn waiting_count(&self, class: Class) -> (usize, Option<u64>) {
        let mut oldest = None;
        let mut count = 0;
        for e in self.iter() {
            if e.class == class && e.mark == Mark::Free {
                count += 1;
                oldest.get_or_insert(e.queued_ms);
            }
        }
        (count, oldest)
    }

    /// Every record numbered below this has none of its events left in the
    /// buffer. A record still in it holds the number back, even if later
    /// ones have gone, so the owner can delete through the number, as the
    /// site's store deletes through an acknowledged sequence number.
    pub fn released_below(&self) -> u64 {
        self.iter()
            .filter_map(|e| e.record)
            .min()
            .unwrap_or(self.next_record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::points::{Value, flags};
    use std::vec::Vec;

    fn event(record: Option<u64>, class: Class, index: u16) -> Event {
        Event {
            index,
            point: Point {
                value: Value::Counter(index.into()),
                flags: flags::ONLINE,
            },
            class,
            time_ms: 0,
            queued_ms: u64::from(index),
            record,
            mark: Mark::Free,
        }
    }

    #[test]
    fn a_confirmation_deletes_only_what_its_response_carried() {
        let mut b = Buffer::<8>::new();
        b.push(
            [
                event(Some(1), Class::Two, 0),
                event(Some(1), Class::Two, 1),
                event(Some(2), Class::Two, 2),
            ]
            .into_iter(),
        );
        b.get_mut(0).unwrap().mark = Mark::Solicited;
        b.get_mut(1).unwrap().mark = Mark::Solicited;
        b.get_mut(2).unwrap().mark = Mark::Unsolicited;
        assert_eq!(b.remove(Mark::Solicited), 2);
        let left: Vec<u16> = b.iter().map(|e| e.index).collect();
        assert_eq!(left, [2]);
        assert_eq!(b.released_below(), 2);
    }

    #[test]
    fn a_timeout_unmarks_and_the_events_wait_again() {
        let mut b = Buffer::<4>::new();
        b.push([event(None, Class::One, 0)].into_iter());
        b.get_mut(0).unwrap().mark = Mark::Unsolicited;
        assert!(!b.waiting(Class::One));
        b.unmark(Mark::Unsolicited);
        assert!(b.waiting(Class::One));
        assert_eq!(b.waiting_count(Class::One), (1, Some(0)));
        assert_eq!(b.waiting_count(Class::Two), (0, None));
    }

    #[test]
    fn an_older_record_still_held_holds_back_the_release() {
        let mut b = Buffer::<8>::new();
        b.push(
            [
                event(Some(5), Class::Two, 0),
                event(Some(6), Class::Two, 1),
                event(Some(7), Class::Two, 2),
            ]
            .into_iter(),
        );
        b.get_mut(1).unwrap().mark = Mark::Solicited;
        b.remove(Mark::Solicited);
        assert_eq!(b.released_below(), 5);
        b.get_mut(0).unwrap().mark = Mark::Solicited;
        b.remove(Mark::Solicited);
        assert_eq!(b.released_below(), 7);
        b.get_mut(0).unwrap().mark = Mark::Solicited;
        b.remove(Mark::Solicited);
        assert_eq!(b.released_below(), 8);
        assert!(b.is_empty());
    }

    #[test]
    fn events_with_no_record_hold_nothing_back() {
        let mut b = Buffer::<8>::new();
        b.push([event(Some(3), Class::Two, 0), event(None, Class::One, 1)].into_iter());
        b.get_mut(0).unwrap().mark = Mark::Solicited;
        b.remove(Mark::Solicited);
        assert_eq!(b.released_below(), 4);
        assert_eq!(b.room(), 7);
    }

    #[test]
    fn only_a_record_groups_events() {
        let a = event(Some(1), Class::Two, 0);
        assert!(a.same_group(&event(Some(1), Class::Two, 1)));
        assert!(!a.same_group(&event(Some(2), Class::Two, 1)));
        assert!(!event(None, Class::Two, 0).same_group(&event(None, Class::Two, 1)));
    }
}
