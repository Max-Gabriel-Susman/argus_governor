//! The site's telemetry: samples kept in the core's outbox, over the SQLite
//! store, until the host acknowledges them.

use governor_core::outbox::{Outbox, Outgoing};
use governor_uplink::Sample;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::store::{self, Store};

/// A week of samples at one a second, about 15 MB on disk. An outage that
/// lasts longer needs someone at the site anyway.
pub const CAPACITY: usize = 7 * 24 * 60 * 60;

pub struct Telemetry {
    outbox: Outbox<Sample, Store>,
    /// The store's stream ID, which never changes while it's open.
    stream: u64,
    /// How many records wait for an acknowledgment, for the status line.
    waiting: watch::Sender<usize>,
    /// Whether this outage's high-water and full warnings have been logged.
    warned_high: bool,
    warned_full: bool,
    /// Whether the store's last write, read and delete failed. A failing
    /// disk fails every second, so each is logged when it starts failing and
    /// when it works again, not every time.
    writes_failing: bool,
    reads_failing: bool,
    deletes_failing: bool,
}

impl Telemetry {
    pub fn new(store: Store, waiting: watch::Sender<usize>) -> Self {
        // Four fifths full: the store is filling up, and the outage has
        // lasted long enough to say so.
        let high_water = store.capacity() * 4 / 5;
        let stream = store.stream();
        let telemetry = Self {
            outbox: Outbox::new(store, high_water),
            stream,
            waiting,
            warned_high: false,
            warned_full: false,
            writes_failing: false,
            reads_failing: false,
            deletes_failing: false,
        };
        // The store may hold records from before a restart.
        telemetry.publish();
        telemetry
    }

    /// The ID of the stream the records belong to.
    pub fn stream(&self) -> u64 {
        self.stream
    }

    /// Keeps a sample until the host acknowledges it. A full store refuses
    /// it, and so does a failing one; either way the outbox counts it as
    /// dropped.
    pub fn record(&mut self, sample: Sample) {
        match self.outbox.record(sample) {
            Err(store::Error::Full) => {
                if !self.warned_full {
                    warn!("the telemetry store is full: new samples are dropped, and counted");
                    self.warned_full = true;
                }
            }
            stored => {
                checked(&mut self.writes_failing, "store samples", stored);
            }
        }
        if !self.outbox.above_high_water() {
            if self.warned_full {
                info!(
                    dropped = self.outbox.dropped(),
                    "the telemetry store has room again"
                );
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
        self.publish();
    }

    /// The link came back: send everything unacknowledged again.
    pub fn reconnected(&mut self) {
        self.outbox.reconnected();
    }

    pub fn acked(&self) -> Option<u64> {
        self.outbox.acked()
    }

    pub fn pending(&self) -> usize {
        self.outbox.pending()
    }

    fn publish(&self) {
        self.waiting.send_replace(self.outbox.pending());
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
