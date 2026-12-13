//! Store-and-forward: telemetry kept until the primary host acknowledges it.
//!
//! Every record gets the next sequence number when it's recorded and stays
//! stored until the host acknowledges that sequence or a later one. Records go
//! out oldest first. After a reconnect, everything unacknowledged goes out
//! again, oldest first and marked as a replay, and the host drops what it
//! already has by sequence number. That's at-least-once delivery: a record
//! can arrive twice, but no stored record is lost.
//!
//! Each record going out is also marked historical if it was recorded before
//! the connection came up: the backlog of an outage, whether or not any of it
//! went out before. Every replay is historical, but not every historical
//! record is a replay: a sample taken while the host was away has never gone
//! out, and still isn't live by the time it does.
//!
//! Two guards keep a bad acknowledgment from losing data. An ack below one
//! already taken changes nothing, and an ack above anything sent only reaches
//! as far as what was sent.
//!
//! Where the records live is up to the [`Storage`]: [`RingStorage`] keeps them
//! in RAM, and the gateway keeps them in SQLite. Either way the storage
//! keeps the last sequence number used, so numbers never repeat, even after
//! every record has been deleted.
//!
//! [`RingStorage`]: crate::ring::RingStorage

use core::marker::PhantomData;

/// One telemetry record and its sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record<P> {
    pub sequence: u64,
    pub payload: P,
}

/// Where an outbox keeps its records.
pub trait Storage<P> {
    type Error;

    /// Stores `record` after every stored record. Its sequence number is
    /// above all of theirs.
    fn push(&mut self, record: Record<P>) -> Result<(), Self::Error>;

    /// The stored record with the lowest sequence number above `after`, or
    /// the oldest record if `after` is None.
    fn first_after(&self, after: Option<u64>) -> Result<Option<Record<P>>, Self::Error>;

    /// Deletes every record numbered `through` or below.
    fn delete_through(&mut self, through: u64) -> Result<(), Self::Error>;

    /// How many records are stored.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The highest sequence number ever stored, even if that record has since
    /// been deleted. Storage that survives a restart keeps this too.
    fn last_sequence(&self) -> Option<u64>;
}

/// A record on its way out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outgoing<P> {
    pub record: Record<P>,
    /// Sent before and not acknowledged: the host may already have it.
    pub replay: bool,
    /// Recorded before the connection came up, so it's the backlog, not a
    /// current reading. Every replay is historical.
    pub historical: bool,
}

/// Records telemetry, hands it out to send, and deletes it once the host
/// acknowledges it.
#[derive(Debug)]
pub struct Outbox<P, S> {
    storage: S,
    /// The last sequence handed out since the connection came up.
    cursor: Option<u64>,
    /// The highest sequence ever handed out.
    sent: Option<u64>,
    /// The highest sequence stored when the connection came up: it and
    /// everything below it is historical.
    backlog: Option<u64>,
    /// The highest sequence the host has acknowledged.
    acked: Option<u64>,
    /// Records the storage refused, such as when it was full.
    dropped: u64,
    /// From this many stored records up, `above_high_water` says so.
    high_water: usize,
    payload: PhantomData<P>,
}

impl<P: Copy, S: Storage<P>> Outbox<P, S> {
    /// An outbox over `storage`, which may still hold records from before a
    /// restart. Those may have gone out already, so they go out again as
    /// replays, and historical.
    pub fn new(storage: S, high_water: usize) -> Self {
        let sent = storage.last_sequence();
        Self {
            storage,
            cursor: None,
            sent,
            backlog: sent,
            acked: None,
            dropped: 0,
            high_water,
            payload: PhantomData,
        }
    }

    /// Stores `payload` under the next sequence number, and returns the
    /// number. If the storage refuses it, it counts as dropped.
    pub fn record(&mut self, payload: P) -> Result<u64, S::Error> {
        let sequence = self.storage.last_sequence().map_or(1, |last| last + 1);
        match self.storage.push(Record { sequence, payload }) {
            Ok(()) => Ok(sequence),
            Err(error) => {
                self.dropped += 1;
                Err(error)
            }
        }
    }

    /// The next record to send: the oldest one not handed out since the
    /// connection came up. Handing it out counts as sending it. If the send
    /// fails, the connection is down, and `reconnected` sends it again.
    pub fn next_to_send(&mut self) -> Result<Option<Outgoing<P>>, S::Error> {
        let Some(record) = self.storage.first_after(self.cursor)? else {
            return Ok(None);
        };
        let replay = self.sent.is_some_and(|sent| record.sequence <= sent);
        let historical = self
            .backlog
            .is_some_and(|backlog| record.sequence <= backlog);
        self.cursor = Some(record.sequence);
        self.sent = self.sent.max(Some(record.sequence));
        Ok(Some(Outgoing {
            record,
            replay,
            historical,
        }))
    }

    /// The connection to the host is back: everything unacknowledged goes
    /// out again, oldest first, and everything stored now is historical.
    pub fn reconnected(&mut self) {
        self.cursor = None;
        self.backlog = self.storage.last_sequence();
    }

    /// The host has stored everything up to `through`: delete it. An ack
    /// below one already taken changes nothing, and none reaches past the
    /// highest sequence sent.
    pub fn ack(&mut self, through: u64) -> Result<(), S::Error> {
        let Some(sent) = self.sent else {
            return Ok(());
        };
        let through = through.min(sent);
        if self.acked.is_some_and(|acked| through <= acked) {
            return Ok(());
        }
        self.storage.delete_through(through)?;
        self.acked = Some(through);
        Ok(())
    }

    /// How many records are stored, sent or not.
    pub fn pending(&self) -> usize {
        self.storage.len()
    }

    pub fn above_high_water(&self) -> bool {
        self.storage.len() >= self.high_water
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn acked(&self) -> Option<u64> {
        self.acked
    }

    /// The storage, for what the outbox doesn't keep itself, such as a count
    /// the gateway stores beside the records.
    pub fn storage(&self) -> &S {
        &self.storage
    }

    /// The storage back, as at a restart.
    pub fn into_storage(self) -> S {
        self.storage
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::{Full, RingStorage};
    use std::vec::Vec;

    type Ring = RingStorage<u32, 4>;

    fn outbox() -> Outbox<u32, Ring> {
        Outbox::new(Ring::new(), 3)
    }

    /// Every record handed out until there are none, as (sequence, replay).
    fn send_all(outbox: &mut Outbox<u32, Ring>) -> Vec<(u64, bool)> {
        let mut sent = Vec::new();
        while let Some(out) = outbox.next_to_send().unwrap() {
            sent.push((out.record.sequence, out.replay));
        }
        sent
    }

    #[test]
    fn records_are_numbered_from_one() {
        let mut outbox = outbox();
        assert_eq!(outbox.record(10), Ok(1));
        assert_eq!(outbox.record(20), Ok(2));
        assert_eq!(outbox.record(30), Ok(3));
    }

    #[test]
    fn records_go_out_oldest_first_and_once() {
        let mut outbox = outbox();
        for payload in [10, 20, 30] {
            outbox.record(payload).unwrap();
        }
        let first = outbox.next_to_send().unwrap().unwrap();
        assert_eq!(first.record.payload, 10);
        assert_eq!(send_all(&mut outbox), [(2, false), (3, false)]);
        assert_eq!(outbox.next_to_send(), Ok(None));
    }

    #[test]
    fn an_ack_deletes_through_its_sequence() {
        let mut outbox = outbox();
        for payload in [10, 20, 30] {
            outbox.record(payload).unwrap();
        }
        send_all(&mut outbox);
        outbox.ack(2).unwrap();
        assert_eq!(outbox.pending(), 1);
        assert_eq!(outbox.acked(), Some(2));
    }

    #[test]
    fn an_ack_never_reaches_past_what_was_sent() {
        let mut outbox = outbox();
        for payload in [10, 20, 30] {
            outbox.record(payload).unwrap();
        }
        outbox.next_to_send().unwrap();
        // Only record 1 went out, so an ack through 3 deletes only record 1.
        outbox.ack(3).unwrap();
        assert_eq!(outbox.pending(), 2);
        assert_eq!(send_all(&mut outbox), [(2, false), (3, false)]);
    }

    #[test]
    fn a_stale_ack_changes_nothing() {
        let mut outbox = outbox();
        for payload in [10, 20, 30] {
            outbox.record(payload).unwrap();
        }
        send_all(&mut outbox);
        outbox.ack(2).unwrap();
        outbox.ack(1).unwrap();
        assert_eq!(outbox.acked(), Some(2));
        assert_eq!(outbox.pending(), 1);
    }

    #[test]
    fn a_reconnect_sends_everything_unacknowledged_again() {
        let mut outbox = outbox();
        for payload in [10, 20, 30] {
            outbox.record(payload).unwrap();
        }
        send_all(&mut outbox);
        outbox.ack(1).unwrap();
        outbox.reconnected();
        outbox.record(40).unwrap();
        // 2 and 3 went out before and weren't acknowledged; 4 is new.
        let again = [(2, true), (3, true), (4, false)];
        assert_eq!(send_all(&mut outbox), again);
    }

    /// Every record handed out until there are none, as (sequence, replay,
    /// historical).
    fn send_all_flagged(outbox: &mut Outbox<u32, Ring>) -> Vec<(u64, bool, bool)> {
        let mut sent = Vec::new();
        while let Some(out) = outbox.next_to_send().unwrap() {
            sent.push((out.record.sequence, out.replay, out.historical));
        }
        sent
    }

    #[test]
    fn a_record_taken_while_the_host_was_away_goes_out_historical_but_not_as_a_replay() {
        let mut outbox = outbox();
        outbox.record(10).unwrap();
        outbox.reconnected();
        // 1 is the backlog from before the connection; 2 is current.
        outbox.record(20).unwrap();
        assert_eq!(
            send_all_flagged(&mut outbox),
            [(1, false, true), (2, false, false)]
        );
    }

    #[test]
    fn after_a_reconnect_replays_and_the_outages_backlog_are_historical() {
        let mut outbox = outbox();
        outbox.record(10).unwrap();
        outbox.reconnected();
        send_all(&mut outbox);
        // The connection drops: 2 is recorded while it's down, and 1, sent
        // and never acknowledged, goes again.
        outbox.record(20).unwrap();
        outbox.reconnected();
        outbox.record(30).unwrap();
        let again = [(1, true, true), (2, false, true), (3, false, false)];
        assert_eq!(send_all_flagged(&mut outbox), again);
        // A record sent live on this connection is a replay on the next.
        outbox.reconnected();
        assert_eq!(
            send_all_flagged(&mut outbox),
            [(1, true, true), (2, true, true), (3, true, true)]
        );
    }

    #[test]
    fn a_full_store_keeps_its_records_and_counts_the_drop() {
        let mut outbox = outbox();
        for payload in [10, 20, 30, 40] {
            outbox.record(payload).unwrap();
        }
        assert_eq!(outbox.record(50), Err(Full));
        assert_eq!(outbox.dropped(), 1);
        assert_eq!(outbox.pending(), 4);
        // Once acks make room, numbering carries on from the last record
        // stored.
        send_all(&mut outbox);
        outbox.ack(2).unwrap();
        assert_eq!(outbox.record(60), Ok(5));
    }

    #[test]
    fn numbers_never_repeat_after_a_restart() {
        let mut outbox = outbox();
        outbox.record(10).unwrap();
        outbox.record(20).unwrap();
        send_all(&mut outbox);
        outbox.ack(2).unwrap();
        assert_eq!(outbox.pending(), 0);
        let mut restarted = Outbox::new(outbox.into_storage(), 3);
        assert_eq!(restarted.record(30), Ok(3));
    }

    #[test]
    fn records_from_before_a_restart_go_out_as_replays() {
        let mut outbox = outbox();
        outbox.record(10).unwrap();
        outbox.record(20).unwrap();
        let mut restarted = Outbox::new(outbox.into_storage(), 3);
        assert_eq!(
            send_all_flagged(&mut restarted),
            [(1, true, true), (2, true, true)]
        );
    }

    #[test]
    fn the_high_water_mark() {
        let mut outbox = outbox();
        outbox.record(10).unwrap();
        outbox.record(20).unwrap();
        assert!(!outbox.above_high_water());
        outbox.record(30).unwrap();
        assert!(outbox.above_high_water());
    }
}
