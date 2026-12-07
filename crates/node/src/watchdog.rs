//! When the node feeds its hardware watchdog, with no I/O.
//!
//! The watchdog is the backstop under the lease rules: if the node stops
//! running, its outputs stay where the last step left them until the
//! field's own limits act, so a node that hangs should be reset rather than
//! left hung. The watchdog resets the box when nothing has fed it for its
//! timeout, so the node feeds it only while both halves of itself run:
//!
//! - the control step, which runs from the local APIC timer's interrupt,
//!   is what calls [`Feeder::step`], and only that call can feed; so a dead
//!   timer, interrupts masked for good or a hung CPU stop the feeding;
//! - the tasks, which the executor runs, call [`Feeder::tasks_ran`]; the
//!   step feeds only if they did within [`Rules::task_grace`], so a task
//!   that holds the CPU forever, or an executor that stops polling, stops
//!   the feeding too, though the step itself still runs.
//!
//! Feeding at most every [`Rules::feed_every`] keeps the chip's registers
//! quiet. The timeout leaves room for both: from the last feed, the
//! tasks may be silent for the whole grace and the next feed may come a
//! feed period after that, and the step may be a period late, and all of it
//! still fits inside the timeout with a second to spare.

use core::time::Duration;

use governor_core::time::Instant;

/// How the node feeds its watchdog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    /// The watchdog's own timeout: how long it waits for a feed before it
    /// resets the box.
    pub timeout: Duration,
    /// How long the tasks may go without running before the step stops
    /// feeding.
    pub task_grace: Duration,
    /// The shortest time between feeds.
    pub feed_every: Duration,
}

/// The node's rules: an 8 s timeout, which the Super I/O counts in
/// seconds and the firmware's table in its own periods; 3 s for the tasks,
/// whose status task runs every second; a feed a second.
pub const RULES: Rules = Rules {
    timeout: Duration::from_secs(8),
    task_grace: Duration::from_secs(3),
    feed_every: Duration::from_secs(1),
};

/// The margin the timeout must keep over the grace, a feed period and the
/// step's own lateness.
pub const MARGIN: Duration = Duration::from_secs(1);

impl Rules {
    /// Whether, with steps every `period`, a node whose tasks run within
    /// the grace is always fed with [`MARGIN`] to spare.
    pub const fn fit(&self, period: Duration) -> bool {
        let need = self.task_grace.as_millis()
            + self.feed_every.as_millis()
            + period.as_millis()
            + MARGIN.as_millis();
        self.feed_every.as_millis() > 0
            && period.as_millis() > 0
            && need <= self.timeout.as_millis()
    }
}

const _: () = assert!(RULES.fit(crate::site::PERIOD));

/// The node's side of the watchdog: when the tasks last ran, when it last
/// fed, and whether it's holding back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feeder {
    rules: Rules,
    /// When the watchdog was armed: the tasks' grace runs from here until
    /// they first run.
    armed: Instant,
    tasks: Option<Instant>,
    fed: Instant,
}

/// What [`Feeder::step`] says to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Feed,
    /// Not yet: the last feed was less than a feed period ago.
    Wait,
    /// The tasks haven't run within the grace, so the step stops feeding
    /// and the watchdog will reset the box. `since` is how long they've
    /// been silent.
    Starve {
        since: Duration,
    },
}

impl Feeder {
    /// A feeder for a watchdog armed at `now`, which arming fed.
    pub fn armed(rules: Rules, now: Instant) -> Self {
        Self {
            rules,
            armed: now,
            tasks: None,
            fed: now,
        }
    }

    /// The tasks ran at `now`.
    pub fn tasks_ran(&mut self, now: Instant) {
        self.tasks = Some(now);
    }

    /// The control step at `now`: whether to feed. A [`Decision::Feed`]
    /// counts as fed; the caller feeds the chip.
    pub fn step(&mut self, now: Instant) -> Decision {
        let since = now.saturating_duration_since(self.tasks.unwrap_or(self.armed));
        if since > self.rules.task_grace {
            return Decision::Starve { since };
        }
        if now.saturating_duration_since(self.fed) < self.rules.feed_every {
            return Decision::Wait;
        }
        self.fed = now;
        Decision::Feed
    }

    /// How long ago the watchdog was last fed.
    pub fn fed_ago(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.fed)
    }

    pub fn rules(&self) -> &Rules {
        &self.rules
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const PERIOD: Duration = crate::site::PERIOD;

    fn at(ms: u64) -> Instant {
        Instant::from_millis(ms)
    }

    #[test]
    fn the_node_s_rules_fit_its_step() {
        assert!(RULES.fit(PERIOD));
        // A timeout a millisecond short of what they need doesn't.
        let tight = Rules {
            timeout: Duration::from_millis(3000 + 1000 + 100 + 1000 - 1),
            ..RULES
        };
        assert!(!tight.fit(PERIOD));
        assert!(
            !Rules {
                feed_every: Duration::ZERO,
                ..RULES
            }
            .fit(PERIOD)
        );
    }

    #[test]
    fn it_feeds_a_second_apart_while_the_tasks_run() {
        let mut f = Feeder::armed(RULES, at(0));
        let mut fed = std::vec::Vec::new();
        for ms in (100..=5000).step_by(100) {
            if ms % 1000 == 0 {
                f.tasks_ran(at(ms));
            }
            if f.step(at(ms)) == Decision::Feed {
                fed.push(ms);
            }
        }
        assert_eq!(fed, [1000, 2000, 3000, 4000, 5000]);
        assert_eq!(f.fed_ago(at(5400)), Duration::from_millis(400));
    }

    #[test]
    fn it_stops_feeding_once_the_tasks_are_silent_past_the_grace() {
        let mut f = Feeder::armed(RULES, at(0));
        f.tasks_ran(at(1000));
        assert_eq!(f.step(at(1000)), Decision::Feed);
        assert_eq!(
            f.step(at(4000)),
            Decision::Feed,
            "3 s is still within the grace"
        );
        assert_eq!(
            f.step(at(4001)),
            Decision::Starve {
                since: Duration::from_millis(3001)
            }
        );
        // The tasks run again: feeding starts again.
        f.tasks_ran(at(4500));
        assert_eq!(f.step(at(5000)), Decision::Feed);
    }

    #[test]
    fn the_grace_runs_from_arming_until_the_tasks_first_run() {
        let mut f = Feeder::armed(RULES, at(10_000));
        assert_eq!(f.step(at(11_000)), Decision::Feed);
        assert_eq!(f.step(at(13_000)), Decision::Feed);
        assert!(matches!(f.step(at(13_100)), Decision::Starve { .. }));
    }

    #[test]
    fn a_clock_that_goes_backwards_feeds_nothing_early() {
        let mut f = Feeder::armed(RULES, at(5000));
        f.tasks_ran(at(5000));
        assert_eq!(f.step(at(4000)), Decision::Wait);
        assert_eq!(f.step(at(6000)), Decision::Feed);
    }

    proptest! {
        /// While the tasks run at least every grace and the step runs every
        /// period, possibly a period late, the gap between feeds stays a
        /// margin inside the timeout, and no two feeds come closer than a
        /// feed period.
        #[test]
        fn a_running_node_is_always_fed_in_time(
            task_gaps in proptest::collection::vec(1u64..=3000, 1..60),
            late in proptest::collection::vec(0u64..=100, 600),
        ) {
            let mut f = Feeder::armed(RULES, at(0));
            let mut next_task = 0;
            let mut gaps = task_gaps.iter().cycle();
            let mut last_feed = 0;
            for (i, late) in late.iter().enumerate() {
                let now = (i as u64 + 1) * 100 + late;
                while next_task <= now {
                    f.tasks_ran(at(next_task));
                    next_task += gaps.next().unwrap();
                }
                if f.step(at(now)) == Decision::Feed {
                    prop_assert!(now - last_feed >= 1000);
                    last_feed = now;
                }
                prop_assert!(now - last_feed + MARGIN.as_millis() as u64 <= RULES.timeout.as_millis() as u64,
                    "unfed for {} ms at {}", now - last_feed, now);
            }
        }

        /// Once the tasks stop, nothing is fed past the grace, whatever the
        /// steps do, so the watchdog fires within the grace and its timeout.
        #[test]
        fn silent_tasks_starve_the_watchdog(
            stop in 0u64..20_000,
            steps in proptest::collection::vec(1u64..=500, 1..200),
        ) {
            let mut f = Feeder::armed(RULES, at(0));
            let mut now = 0;
            let mut ran = 0;
            while ran + 1000 <= stop {
                ran += 1000;
                f.tasks_ran(at(ran));
            }
            for step in steps {
                now += step;
                if f.step(at(now)) == Decision::Feed {
                    prop_assert!(now <= ran + RULES.task_grace.as_millis() as u64);
                }
            }
        }
    }
}
