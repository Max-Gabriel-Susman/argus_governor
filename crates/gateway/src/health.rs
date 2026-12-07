//! The site's health, as the link reports it to the host: where the lease
//! stands, how long since it was renewed, the backlog and the age of its
//! oldest record, the replay rate, how thin the store is keeping new
//! samples, and where the PLC's trip stands. The control loop says where the
//! lease and the PLC stand; the link reads the rest from the telemetry when
//! it sends a report.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use governor_core::lease::LeaseStatus;
use governor_core::time::Instant;
use governor_uplink::{Health, LeaseState, PlcState};
use tokio::sync::watch;

use crate::clock::Clock;
use crate::telemetry::Telemetry;

/// How often the link reports the site's health, after the report it sends
/// as each connection opens: the link's rules decide when
/// (`governor_core::link::Config::health_period`).
#[cfg(test)]
pub const PERIOD: Duration = crate::link::CONFIG.health_period;

/// What the control loop knows of the site's health: where the lease
/// stands, and where the PLC's trip stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlHealth {
    pub state: LeaseState,
    /// When the controller last accepted a lease, by the control loop's
    /// clock: the time the link received it.
    pub renewed: Option<Instant>,
    /// The PLC's trip, from a fresh reading; none with no PLC, or none read
    /// lately.
    pub plc: Option<PlcState>,
}

impl ControlHealth {
    /// The lease's state from the controller's status.
    pub fn state_of(status: &LeaseStatus) -> LeaseState {
        match status {
            LeaseStatus::NeverHeld => LeaseState::NeverHeld,
            LeaseStatus::Valid { .. } => LeaseState::Valid,
            LeaseStatus::Lapsed { .. } => LeaseState::Lapsed,
        }
    }
}

/// Where the link stands, for the gateway's own health file (`--health`),
/// which the updater reads while a new release is on trial.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkStatus {
    /// Born and sending: the link's rules are streaming.
    pub streaming: bool,
    /// When the host last acknowledged records, in milliseconds since the
    /// Unix epoch.
    pub acked_ms: Option<u64>,
}

/// What the link keeps to report the site's health.
pub struct Meter {
    lease: watch::Receiver<ControlHealth>,
    clock: Clock,
    /// Replays sent since the last report, and when that was.
    replays: u32,
    since: Instant,
    status: watch::Sender<LinkStatus>,
}

impl Meter {
    pub fn new(lease: watch::Receiver<ControlHealth>, clock: Clock) -> Self {
        let since = clock.now();
        Self {
            lease,
            clock,
            replays: 0,
            since,
            status: watch::Sender::new(LinkStatus::default()),
        }
    }

    /// Where the link stands, as it changes.
    pub fn status(&self) -> watch::Receiver<LinkStatus> {
        self.status.subscribe()
    }

    /// A new connection, born: the replay rate counts from here, and the
    /// link is streaming.
    pub fn connected(&mut self) {
        self.replays = 0;
        self.since = self.clock.now();
        self.status.send_modify(|s| s.streaming = true);
    }

    /// The connection is over.
    pub fn dropped(&mut self) {
        self.status.send_modify(|s| s.streaming = false);
    }

    /// The host acknowledged records.
    pub fn acked(&mut self) {
        let now = unix_ms();
        self.status.send_modify(|s| s.acked_ms = Some(now));
    }

    /// One more record sent as a replay.
    pub fn replayed(&mut self) {
        self.replays = self.replays.saturating_add(1);
    }

    /// The site's health now, and the replay count starts over.
    pub fn report(&mut self, telemetry: &mut Telemetry) -> Health {
        let now = self.clock.now();
        let lease = *self.lease.borrow();
        let elapsed = now.saturating_duration_since(self.since);
        let time_ms = unix_ms();
        let health = Health {
            time_ms,
            lease: lease.state,
            since_renewal_ms: lease
                .renewed
                .map(|at| millis(now.saturating_duration_since(at))),
            backlog: telemetry.pending() as u64,
            oldest_unacked_ms: telemetry
                .oldest_waiting_ms()
                .map(|taken| time_ms.saturating_sub(taken)),
            replay_per_s: per_second(self.replays, elapsed),
            thinning: telemetry.keep_one_in(),
            plc: lease.plc,
        };
        self.replays = 0;
        self.since = now;
        health
    }
}

/// `count` over `elapsed`, rounded, as a whole number a second. Under a
/// second counts as a second, so a report just after a connection opens
/// doesn't make a burst look faster than it was.
fn per_second(count: u32, elapsed: Duration) -> u32 {
    let ms = elapsed.as_millis().max(1000);
    ((u128::from(count) * 1000 + ms / 2) / ms) as u32
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::telemetry::{Backlog, Behind};
    use governor_core::units::{Vars, Watts};
    use governor_uplink::Sample;

    fn telemetry(capacity: usize) -> Telemetry {
        let (backlog, _) = watch::channel(Backlog::default());
        Telemetry::new(Store::in_memory(capacity, 9), backlog, Behind::default())
    }

    fn sample(time_ms: u64) -> Sample {
        Sample {
            time_ms,
            output_w: 0,
            output_var: 0,
            soc_permille: 500,
            lease_w: None,
            lease_var: None,
        }
    }

    #[test]
    fn the_lease_state_follows_the_controllers_status() {
        assert_eq!(
            ControlHealth::state_of(&LeaseStatus::NeverHeld),
            LeaseState::NeverHeld
        );
        let valid = LeaseStatus::Valid {
            setpoint: Watts(1),
            reactive: Vars(2),
            remaining: Duration::from_secs(1),
        };
        assert_eq!(ControlHealth::state_of(&valid), LeaseState::Valid);
        let lapsed = LeaseStatus::Lapsed {
            since: Duration::from_secs(1),
        };
        assert_eq!(ControlHealth::state_of(&lapsed), LeaseState::Lapsed);
    }

    #[test]
    fn rates_round_and_never_count_under_a_second() {
        assert_eq!(per_second(0, Duration::ZERO), 0);
        assert_eq!(per_second(50, Duration::from_millis(100)), 50);
        assert_eq!(per_second(500, Duration::from_secs(10)), 50);
        assert_eq!(per_second(15, Duration::from_secs(10)), 2);
        assert_eq!(per_second(14, Duration::from_secs(10)), 1);
        assert_eq!(per_second(u32::MAX, Duration::from_millis(1)), u32::MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn a_report_says_where_the_lease_and_the_backlog_stand() {
        let clock = Clock::tokio();
        let (lease_tx, lease_rx) = watch::channel(ControlHealth::default());
        let mut meter = Meter::new(lease_rx, clock);
        let mut telemetry = telemetry(10);

        let first = meter.report(&mut telemetry);
        assert_eq!(first.lease, LeaseState::NeverHeld);
        assert_eq!(first.since_renewal_ms, None);
        assert_eq!((first.backlog, first.oldest_unacked_ms), (0, None));
        assert_eq!((first.replay_per_s, first.thinning), (0, 1));
        assert_eq!(first.plc, None);

        lease_tx.send_replace(ControlHealth {
            state: LeaseState::Valid,
            renewed: Some(clock.now()),
            plc: Some(PlcState::Stopping),
        });
        let taken = unix_ms() - 3000;
        telemetry.record(sample(taken));
        telemetry.record(sample(taken + 1000));
        tokio::time::advance(Duration::from_millis(2500)).await;
        for _ in 0..25 {
            meter.replayed();
        }
        let report = meter.report(&mut telemetry);
        assert_eq!(report.lease, LeaseState::Valid);
        assert_eq!(report.since_renewal_ms, Some(2500));
        assert_eq!(report.backlog, 2);
        let age = report.oldest_unacked_ms.unwrap();
        assert!((3000..3000 + 1000).contains(&age), "{age}");
        assert_eq!(report.replay_per_s, 10);
        assert_eq!(report.plc, Some(PlcState::Stopping));
        // The count starts over at each report.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(meter.report(&mut telemetry).replay_per_s, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_filling_store_reports_how_thin_it_keeps_new_samples() {
        let (_lease_tx, lease_rx) = watch::channel(ControlHealth::default());
        let mut meter = Meter::new(lease_rx, Clock::tokio());
        let mut telemetry = telemetry(10);
        for n in 0..9 {
            telemetry.record(sample(n));
        }
        assert_eq!(meter.report(&mut telemetry).thinning, 2);
    }
}
