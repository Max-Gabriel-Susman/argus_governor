//! The site's telemetry: samples kept in the core's outbox until the host
//! acknowledges them.

use governor_core::outbox::{Outbox, Outgoing};
use governor_core::ring::RingStorage;
use governor_uplink::Sample;
use tokio::sync::watch;
use tracing::warn;

/// Ten minutes of samples at one a second, in RAM. M4.3 moves them to SQLite,
/// so a restart keeps them too.
pub const CAPACITY: usize = 600;

/// Four fifths full: the store is filling up, and the outage has lasted long
/// enough to say so.
pub const HIGH_WATER: usize = CAPACITY * 4 / 5;

pub struct Telemetry {
    outbox: Outbox<Sample, RingStorage<Sample, CAPACITY>>,
    /// How many records wait for an acknowledgment, for the status line.
    waiting: watch::Sender<usize>,
    /// Whether this outage's high-water and full warnings have been logged.
    warned_high: bool,
    warned_full: bool,
}

impl Telemetry {
    pub fn new(waiting: watch::Sender<usize>) -> Self {
        Self {
            outbox: Outbox::new(RingStorage::new(), HIGH_WATER),
            waiting,
            warned_high: false,
            warned_full: false,
        }
    }

    /// Keeps a sample until the host acknowledges it. A full store refuses
    /// it, and the outbox counts it as dropped.
    pub fn record(&mut self, sample: Sample) {
        let refused = self.outbox.record(sample).is_err();
        if refused && !self.warned_full {
            warn!("the telemetry store is full: new samples are dropped, and counted");
            self.warned_full = true;
        }
        if !self.outbox.above_high_water() {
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

    /// The next record to send, oldest first. RAM never fails a read.
    pub fn next_to_send(&mut self) -> Option<Outgoing<Sample>> {
        self.outbox.next_to_send().ok().flatten()
    }

    /// Deletes the records the host has acknowledged. RAM never fails a
    /// delete.
    pub fn ack(&mut self, through: u64) {
        let _ = self.outbox.ack(through);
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
