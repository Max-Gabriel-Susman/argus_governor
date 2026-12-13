//! The site's telemetry: samples kept in the core's outbox, over the SQLite
//! store, until the host acknowledges them, and a count of the ones lost.
//! As the store fills, the core's thinning policy keeps one new sample in
//! two, four and so on, so a long outage still leaves samples throughout it
//! instead of a store that stopped taking them.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use governor_core::outbox::{Outbox, Outgoing, Storage};
use governor_core::thinning::Thinning;
use governor_uplink::Sample;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::store::{self, Store};

/// A week of samples at one a second, about 17 MB on disk, as the store's
/// `sizing` test measures it. An outage that lasts longer needs someone at
/// the site anyway.
pub const CAPACITY: usize = 7 * 24 * 60 * 60;

/// Samples the control loop couldn't hand to the link, because the channel
/// between them was full. The control loop counts them, and the telemetry
/// adds them to the stream's loss count.
#[derive(Clone, Debug, Default)]
pub struct Behind(Arc<AtomicU64>);

impl Behind {
    /// One more sample that didn't fit.
    pub fn count(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn total(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Where the telemetry stands, for the status line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backlog {
    /// Records waiting for an acknowledgment.
    pub waiting: usize,
    /// Samples the stream has lost, as `Telemetry::lost` counts them.
    pub lost: u64,
}

pub struct Telemetry {
    outbox: Outbox<Sample, Store>,
    /// Which new samples to keep as the store fills.
    thinning: Thinning,
    /// The interval last logged, so each change is logged once.
    interval_logged: u32,
    /// The store's stream ID, which never changes while it's open.
    stream: u64,
    /// Samples the stream lost before this start, from the store.
    lost_before: u64,
    /// Samples the control loop couldn't hand over since this start.
    behind: Behind,
    /// The loss count the store holds.
    lost_saved: u64,
    /// The backlog, published for the status line.
    backlog: watch::Sender<Backlog>,
    /// Whether this outage's high-water and full warnings have been logged.
    warned_high: bool,
    warned_full: bool,
    /// Whether the store's last write, read, delete and save of the loss
    /// count failed. A failing disk fails every second, so each is logged
    /// when it starts failing and when it works again, not every time.
    writes_failing: bool,
    reads_failing: bool,
    deletes_failing: bool,
    counts_failing: bool,
}

impl Telemetry {
    pub fn new(store: Store, backlog: watch::Sender<Backlog>, behind: Behind) -> Self {
        // Four fifths full: the store is filling up, and the outage has
        // lasted long enough to say so.
        let high_water = store.capacity() * 4 / 5;
        let stream = store.stream();
        let lost_before = store.lost_at_open();
        let thinning = Thinning::new(store.capacity(), high_water);
        let telemetry = Self {
            outbox: Outbox::new(store, high_water),
            thinning,
            interval_logged: 1,
            stream,
            lost_before,
            behind,
            lost_saved: lost_before,
            backlog,
            warned_high: false,
            warned_full: false,
            writes_failing: false,
            reads_failing: false,
            deletes_failing: false,
            counts_failing: false,
        };
        // The store may hold records and losses from before a restart.
        telemetry.publish();
        telemetry
    }

    /// The ID of the stream the records belong to.
    pub fn stream(&self) -> u64 {
        self.stream
    }

    /// How many samples the stream has lost: thinned as the store filled,
    /// refused by a full or failing store, or never handed to the link
    /// because it had fallen behind. A lost sample never gets a sequence
    /// number, so the host can't see a gap where it would have been; this
    /// count goes in each birth and with each record instead.
    pub fn lost(&self) -> u64 {
        self.lost_before + self.thinning.thinned() + self.outbox.dropped() + self.behind.total()
    }

    /// One new sample is kept in this many, as full as the store is now.
    pub fn keep_one_in(&self) -> u32 {
        self.thinning.interval(self.outbox.pending())
    }

    /// The time of the oldest record waiting for an acknowledgment, if any
    /// is waiting and the store can read it.
    pub fn oldest_waiting_ms(&mut self) -> Option<u64> {
        let oldest = self.outbox.storage().first_after(None);
        checked(&mut self.reads_failing, "read samples", oldest)
            .flatten()
            .map(|record| record.payload.time_ms)
    }

    /// Keeps a sample until the host acknowledges it, unless the store is
    /// filling and the thinning policy turns it away. A full store refuses
    /// it, and so does a failing one. Any of these counts it as lost.
    pub fn record(&mut self, sample: Sample) {
        let stored = self.outbox.pending();
        let interval = self.thinning.interval(stored);
        if interval != self.interval_logged {
            if interval > self.interval_logged {
                warn!(
                    waiting = stored,
                    "the telemetry store is filling: keeping 1 new sample in {interval}"
                );
            } else {
                info!(
                    waiting = stored,
                    "the telemetry store has more room: keeping 1 new sample in {interval}"
                );
            }
            self.interval_logged = interval;
        }
        if !self.thinning.admit(stored) {
            self.save_lost();
            self.publish();
            return;
        }
        match self.outbox.record(sample) {
            Err(store::Error::Full) => {
                if !self.warned_full {
                    warn!("the telemetry store is full: new samples are lost, and counted");
                    self.warned_full = true;
                }
            }
            stored => {
                checked(&mut self.writes_failing, "store samples", stored);
            }
        }
        if !self.outbox.above_high_water() {
            if self.warned_full {
                info!(lost = self.lost(), "the telemetry store has room again");
            }
            self.warned_high = false;
            self.warned_full = false;
        } else if !self.warned_high {
            warn!(
                waiting = self.outbox.pending(),
                "the telemetry store is filling up"
            );
            self.warned_high = true;
        }
        self.save_lost();
        self.publish();
    }

    /// The next record to send, oldest first, if there is one and it can be
    /// read.
    pub fn next_to_send(&mut self) -> Option<Outgoing<Sample>> {
        let next = self.outbox.next_to_send();
        checked(&mut self.reads_failing, "read samples", next).flatten()
    }

    /// Deletes the records the host has acknowledged. If the delete fails,
    /// they stay, and the next acknowledgment tries again.
    pub fn ack(&mut self, through: u64) {
        let deleted = self.outbox.ack(through);
        checked(&mut self.deletes_failing, "delete samples", deleted);
        self.save_lost();
        self.publish();
    }

    /// The link came back: send everything unacknowledged again.
    pub fn reconnected(&mut self) {
        self.outbox.reconnected();
    }

    #[cfg(test)]
    pub fn acked(&self) -> Option<u64> {
        self.outbox.acked()
    }

    pub fn pending(&self) -> usize {
        self.outbox.pending()
    }

    /// Saves the loss count when it has changed, so it outlasts a restart.
    /// It's written whole, so a save that fails is made good by the next.
    fn save_lost(&mut self) {
        let lost = self.lost();
        if lost == self.lost_saved {
            return;
        }
        let saved = self.outbox.storage().save_lost(lost);
        let what = "save the count of lost samples";
        if checked(&mut self.counts_failing, what, saved).is_some() {
            self.lost_saved = lost;
        }
    }

    fn publish(&self) {
        self.backlog.send_replace(Backlog {
            waiting: self.outbox.pending(),
            lost: self.lost(),
        });
    }
}

/// `result`'s value, if it has one. `failing` says whether the last attempt
/// failed, so the error is logged when the store starts failing, and the
/// success when it stops.
fn checked<T>(failing: &mut bool, action: &str, result: Result<T, store::Error>) -> Option<T> {
    match result {
        Ok(value) => {
            if std::mem::take(failing) {
                info!("the telemetry store can {action} again");
            }
            Some(value)
        }
        Err(e) => {
            if !std::mem::replace(failing, true) {
                warn!("the telemetry store can't {action}: {e}");
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(output_w: i32) -> Sample {
        Sample {
            time_ms: 0,
            output_w,
            output_var: 0,
            soc_permille: 500,
            lease_w: None,
            lease_var: None,
        }
    }

    /// Telemetry over a store in RAM with room for `capacity` samples, the
    /// control loop's counter, and the published backlog.
    fn telemetry(capacity: usize) -> (Telemetry, Behind, watch::Receiver<Backlog>) {
        let (backlog, backlog_rx) = watch::channel(Backlog::default());
        let behind = Behind::default();
        let telemetry = Telemetry::new(Store::in_memory(capacity, 9), backlog, behind.clone());
        (telemetry, behind, backlog_rx)
    }

    #[test]
    fn samples_a_tiny_store_turns_away_are_lost_counted_and_saved() {
        let (mut telemetry, _behind, backlog) = telemetry(2);
        for output_w in [1, 2, 3, 4] {
            telemetry.record(sample(output_w));
        }
        assert_eq!(telemetry.pending(), 2);
        assert_eq!(telemetry.lost(), 2);
        assert_eq!(telemetry.outbox.storage().saved_lost(), 2);
        let Backlog { waiting, lost } = *backlog.borrow();
        assert_eq!((waiting, lost), (2, 2), "for the status line");
    }

    #[test]
    fn a_filling_store_thins_new_samples_before_it_refuses_any() {
        // Ten places, thinning from eight: the headroom is two.
        let (mut telemetry, _behind, backlog) = telemetry(10);
        for output_w in 1..=8 {
            telemetry.record(sample(output_w));
        }
        assert_eq!((telemetry.pending(), telemetry.lost()), (8, 0));
        assert_eq!(telemetry.keep_one_in(), 2);
        // One in two, then one in four with a single place left.
        for output_w in 9..=14 {
            telemetry.record(sample(output_w));
        }
        assert_eq!((telemetry.pending(), telemetry.lost()), (10, 4));
        assert_eq!(telemetry.keep_one_in(), 4);
        // Full: the policy lets one in four through, and the store refuses it.
        for output_w in 15..=18 {
            telemetry.record(sample(output_w));
        }
        assert_eq!(telemetry.pending(), 10);
        assert_eq!(telemetry.lost(), 8);
        assert_eq!(telemetry.outbox.storage().saved_lost(), 8);
        // The ones kept are every sample to the high-water mark, then 10 and 14.
        let mut kept = Vec::new();
        while let Some(out) = telemetry.next_to_send() {
            kept.push(out.record.payload.output_w);
        }
        assert_eq!(kept, [1, 2, 3, 4, 5, 6, 7, 8, 10, 14]);
        let Backlog { waiting, lost } = *backlog.borrow();
        assert_eq!((waiting, lost), (10, 8), "for the status line");
        // An ack that drains it below the high-water mark keeps every sample
        // again.
        telemetry.ack(10);
        assert_eq!(telemetry.keep_one_in(), 1);
        telemetry.record(sample(19));
        assert_eq!((telemetry.pending(), telemetry.lost()), (1, 8));
    }

    #[test]
    fn the_oldest_waiting_record_gives_its_time() {
        let (mut telemetry, _behind, _backlog) = telemetry(10);
        assert_eq!(telemetry.oldest_waiting_ms(), None);
        for time_ms in [5000, 6000] {
            telemetry.record(Sample {
                time_ms,
                ..sample(1)
            });
        }
        assert_eq!(telemetry.oldest_waiting_ms(), Some(5000));
        while telemetry.next_to_send().is_some() {}
        telemetry.ack(1);
        assert_eq!(telemetry.oldest_waiting_ms(), Some(6000));
    }

    #[test]
    fn samples_that_never_reached_the_link_count_as_lost() {
        let (mut telemetry, behind, _backlog) = telemetry(10);
        behind.count();
        behind.count();
        assert_eq!(telemetry.lost(), 2, "counted at once, for the next birth");
        assert_eq!(telemetry.outbox.storage().saved_lost(), 0);
        telemetry.record(sample(1));
        assert_eq!(telemetry.lost(), 2);
        assert_eq!(
            telemetry.outbox.storage().saved_lost(),
            2,
            "saved with the next sample"
        );
    }

    #[test]
    fn the_count_carries_on_after_a_restart() {
        let (mut telemetry, _behind, _backlog) = telemetry(1);
        telemetry.record(sample(1));
        telemetry.record(sample(2));
        assert_eq!(telemetry.lost(), 1);

        let store = telemetry.outbox.into_storage().reopen();
        let (backlog, backlog_rx) = watch::channel(Backlog::default());
        let mut telemetry = Telemetry::new(store, backlog, Behind::default());
        assert_eq!(telemetry.lost(), 1);
        let Backlog { waiting, lost } = *backlog_rx.borrow();
        assert_eq!((waiting, lost), (1, 1), "published at the start");
        telemetry.record(sample(3));
        assert_eq!(telemetry.lost(), 2);
    }

    #[test]
    fn a_count_the_store_couldnt_save_is_saved_once_it_can() {
        let (mut telemetry, _behind, _backlog) = telemetry(10);
        telemetry.outbox.storage().fail_writes(true);
        telemetry.record(sample(1));
        assert_eq!(telemetry.lost(), 1, "the failed write lost the sample");
        telemetry.outbox.storage().fail_writes(false);
        assert_eq!(telemetry.outbox.storage().saved_lost(), 0);
        telemetry.record(sample(2));
        assert_eq!(telemetry.outbox.storage().saved_lost(), 1);
        assert_eq!(telemetry.pending(), 1);
    }
}
