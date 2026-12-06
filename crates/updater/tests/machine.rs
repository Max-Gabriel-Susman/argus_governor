//! The update's states, as docs/ota.md's table gives them: each row walked
//! through, then random runs that check what must hold whatever happens.

use governor_updater::machine::{
    Action, Config, GATEWAY, HOST_OS, Input, Outcome, Phase, Slot, State, Window, step,
};
use governor_updater::metadata::Target;
use governor_updater::version;
use proptest::prelude::*;

fn target(part: &str, version: &str, security_version: u64) -> Target {
    Target {
        name: format!("{part}-{version}.tar.gz"),
        part: part.into(),
        version: version.into(),
        security_version,
        length: 100,
        sha256: format!("hash-of-{version}"),
    }
}

/// A device running gateway 0.1.0 from slot A, floor 1.
fn running() -> State {
    let mut state = State::new();
    state.gateway.active = Some("0.1.0".into());
    state.gateway.floor = 1;
    state
}

const C: Config = Config::DEFAULT;

/// Takes `target` from an offer to installed in the inactive slot, with no
/// window, so the last step is the switch.
fn install(state: &mut State, now: i64, target: &Target) {
    assert_eq!(
        step(
            state,
            &C,
            now,
            Input::Checked {
                offers: vec![target.clone()]
            }
        ),
        [Action::Download {
            target: target.clone()
        }]
    );
    assert_eq!(
        step(state, &C, now, Input::Downloaded),
        [Action::Hash {
            target: target.clone()
        }]
    );
    let slot = state.slot.other();
    assert_eq!(
        step(
            state,
            &C,
            now,
            Input::Hashed {
                length: target.length,
                sha256: target.sha256.clone()
            }
        ),
        [Action::Install {
            target: target.clone(),
            slot
        }]
    );
}

fn report(target: &Target, outcome: Outcome) -> Action {
    Action::Report {
        part: target.part.clone(),
        version: target.version.clone(),
        outcome,
    }
}

#[test]
fn idle_checks_on_its_poll() {
    let mut state = running();
    assert_eq!(step(&mut state, &C, 0, Input::Started), []);
    assert_eq!(step(&mut state, &C, 0, Input::Tick), [Action::Check]);
    assert_eq!(step(&mut state, &C, 899, Input::Tick), []);
    assert_eq!(step(&mut state, &C, 900, Input::Tick), [Action::Check]);
}

#[test]
fn a_release_that_holds_its_health_is_confirmed() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    install(&mut state, 0, &new);
    assert_eq!(
        step(&mut state, &C, 1, Input::Installed),
        [Action::Switch { slot: Slot::B }]
    );
    assert_eq!(step(&mut state, &C, 2, Input::Switched), [Action::Probe]);
    // Not healthy yet, then healthy: the hold starts when it's first healthy.
    step(
        &mut state,
        &C,
        2,
        Input::Health {
            healthy: false,
            restarts: 0,
        },
    );
    assert_eq!(step(&mut state, &C, 7, Input::Tick), [Action::Probe]);
    step(
        &mut state,
        &C,
        7,
        Input::Health {
            healthy: true,
            restarts: 0,
        },
    );
    assert!(matches!(
        state.phase,
        Phase::Trial {
            healthy_since: Some(7),
            ..
        }
    ));
    // A slip in its health starts the hold over.
    step(
        &mut state,
        &C,
        100,
        Input::Health {
            healthy: false,
            restarts: 0,
        },
    );
    step(
        &mut state,
        &C,
        110,
        Input::Health {
            healthy: true,
            restarts: 0,
        },
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            229,
            Input::Health {
                healthy: true,
                restarts: 0
            }
        ),
        []
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            230,
            Input::Health {
                healthy: true,
                restarts: 1
            }
        ),
        [Action::Discard, report(&new, Outcome::Confirmed)]
    );
    assert_eq!(state.phase, Phase::Idle);
    assert_eq!(state.slot, Slot::B);
    assert_eq!(state.gateway.active.as_deref(), Some("0.2.0"));
    assert_eq!(state.gateway.floor, 2);
}

#[test]
fn a_release_that_misses_its_deadline_rolls_back_and_is_never_tried_again() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    install(&mut state, 0, &new);
    step(&mut state, &C, 0, Input::Installed);
    step(&mut state, &C, 10, Input::Switched);
    assert_eq!(
        step(
            &mut state,
            &C,
            609,
            Input::Health {
                healthy: false,
                restarts: 0
            }
        ),
        []
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            610,
            Input::Health {
                healthy: false,
                restarts: 0
            }
        ),
        [Action::RollBack { slot: Slot::A }]
    );
    assert_eq!(
        step(&mut state, &C, 611, Input::RolledBack),
        [Action::Discard, report(&new, Outcome::RolledBack)]
    );
    assert_eq!(state.slot, Slot::A);
    assert_eq!(state.gateway.active.as_deref(), Some("0.1.0"));
    assert_eq!(state.gateway.floor, 1, "the floor rises only on a confirm");
    assert_eq!(state.gateway.bad, ["0.2.0"]);
    assert_eq!(
        step(&mut state, &C, 700, Input::Checked { offers: vec![new] }),
        []
    );
}

#[test]
fn a_third_restart_on_trial_rolls_back_at_once() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    install(&mut state, 0, &new);
    step(&mut state, &C, 0, Input::Installed);
    step(&mut state, &C, 0, Input::Switched);
    assert_eq!(
        step(
            &mut state,
            &C,
            5,
            Input::Health {
                healthy: true,
                restarts: 2
            }
        ),
        []
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            10,
            Input::Health {
                healthy: true,
                restarts: 3
            }
        ),
        [Action::RollBack { slot: Slot::A }]
    );
}

#[test]
fn a_bundle_that_isnt_what_targets_lists_is_deleted_and_marked_bad() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    step(
        &mut state,
        &C,
        0,
        Input::Checked {
            offers: vec![new.clone()],
        },
    );
    step(&mut state, &C, 0, Input::Downloaded);
    let out = step(
        &mut state,
        &C,
        0,
        Input::Hashed {
            length: 100,
            sha256: "something else".into(),
        },
    );
    assert_eq!(out[0], Action::Discard);
    assert!(matches!(
        &out[1],
        Action::Report {
            outcome: Outcome::Bad(_),
            ..
        }
    ));
    assert_eq!(state.phase, Phase::Idle);
    assert_eq!(state.gateway.bad, ["0.2.0"]);
}

#[test]
fn an_unfit_bundle_is_marked_bad() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    install(&mut state, 0, &new);
    let out = step(
        &mut state,
        &C,
        0,
        Input::InstallFailed {
            why: "layout".into(),
        },
    );
    assert_eq!(
        out,
        [Action::Discard, report(&new, Outcome::Bad("layout".into()))]
    );
    assert_eq!(state.gateway.bad, ["0.2.0"]);
}

#[test]
fn only_newer_versions_at_or_above_the_floor_are_downloaded() {
    let mut state = running();
    state.gateway.floor = 3;
    let same = target(GATEWAY, "0.1.0", 3);
    let older = target(GATEWAY, "0.0.9", 3);
    let below = target(GATEWAY, "0.3.0", 2);
    assert_eq!(
        step(
            &mut state,
            &C,
            0,
            Input::Checked {
                offers: vec![same, older]
            }
        ),
        []
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            0,
            Input::Checked {
                offers: vec![below.clone()]
            }
        ),
        [report(&below, Outcome::BelowFloor)]
    );
    assert_eq!(state.phase, Phase::Idle);
    // Versions compare by number, not as text: 0.10.0 is newer than 0.9.0.
    state.gateway.active = Some("0.9.0".into());
    let ten = target(GATEWAY, "0.10.0", 3);
    assert_eq!(
        step(
            &mut state,
            &C,
            0,
            Input::Checked {
                offers: vec![ten.clone()]
            }
        ),
        [Action::Download { target: ten }]
    );
}

#[test]
fn a_failed_download_waits_then_resumes() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    step(
        &mut state,
        &C,
        0,
        Input::Checked {
            offers: vec![new.clone()],
        },
    );
    assert_eq!(
        step(&mut state, &C, 0, Input::DownloadFailed { jitter_s: 7 }),
        []
    );
    assert_eq!(step(&mut state, &C, 36, Input::Tick), []);
    assert_eq!(
        step(&mut state, &C, 37, Input::Tick),
        [Action::Download { target: new }]
    );
}

#[test]
fn the_switch_waits_for_the_window() {
    let config = Config {
        // 02:00 to 04:00 UTC.
        window: Some(Window {
            start: 120,
            end: 240,
        }),
        ..C
    };
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    install(&mut state, 0, &new);
    let noon = 12 * 3600;
    assert_eq!(step(&mut state, &config, noon, Input::Installed), []);
    assert!(matches!(state.phase, Phase::Installed { .. }));
    assert_eq!(step(&mut state, &config, 86_400 + 3600, Input::Tick), []);
    assert_eq!(
        step(&mut state, &config, 86_400 + 2 * 3600, Input::Tick),
        [Action::Switch { slot: Slot::B }]
    );
}

#[test]
fn power_cuts_come_back_where_the_table_says() {
    let new = target(GATEWAY, "0.2.0", 2);
    let cases = [
        (
            Phase::Downloading {
                target: new.clone(),
                retry_at: Some(1000),
            },
            vec![Action::Download {
                target: new.clone(),
            }],
        ),
        (
            Phase::Verifying {
                target: new.clone(),
            },
            vec![Action::Hash {
                target: new.clone(),
            }],
        ),
        (
            Phase::Installing {
                target: new.clone(),
            },
            vec![Action::Install {
                target: new.clone(),
                slot: Slot::B,
            }],
        ),
        (
            Phase::Installed {
                target: new.clone(),
            },
            vec![],
        ),
        (
            Phase::Switching {
                target: new.clone(),
            },
            vec![Action::RollBack { slot: Slot::A }],
        ),
        (
            Phase::Trial {
                target: new.clone(),
                since: 0,
                healthy_since: Some(5),
            },
            vec![Action::RollBack { slot: Slot::A }],
        ),
        (
            Phase::RollingBack {
                target: new.clone(),
                power_cut: false,
            },
            vec![Action::RollBack { slot: Slot::A }],
        ),
    ];
    for (phase, expected) in cases {
        let mut state = running();
        state.phase = phase.clone();
        assert_eq!(
            step(&mut state, &C, 50, Input::Started),
            expected,
            "{phase:?}"
        );
    }
}

#[test]
fn a_rollback_after_a_power_cut_tries_the_release_again() {
    let mut state = running();
    let new = target(GATEWAY, "0.2.0", 2);
    state.phase = Phase::Trial {
        target: new.clone(),
        since: 0,
        healthy_since: None,
    };
    step(&mut state, &C, 50, Input::Started);
    assert_eq!(
        step(&mut state, &C, 51, Input::RolledBack),
        [Action::Discard, report(&new, Outcome::Interrupted)]
    );
    assert!(state.gateway.bad.is_empty());
    assert_eq!(
        step(
            &mut state,
            &C,
            52,
            Input::Checked {
                offers: vec![new.clone()]
            }
        ),
        [Action::Download { target: new }]
    );
}

#[test]
fn a_host_os_snapshot_is_confirmed_once_applied_and_never_moves_the_gateway() {
    let mut state = running();
    let snapshot = target(HOST_OS, "20261201T000000Z", 0);
    let gateway = target(GATEWAY, "0.1.0", 1);
    install(&mut state, 0, &snapshot);
    assert_eq!(
        step(&mut state, &C, 0, Input::Installed),
        [Action::Discard, report(&snapshot, Outcome::Confirmed)]
    );
    assert_eq!(state.host_os.active.as_deref(), Some("20261201T000000Z"));
    assert_eq!(state.slot, Slot::A);
    // The gateway offer that's already running is passed over; the snapshot,
    // now active, is too.
    assert_eq!(
        step(
            &mut state,
            &C,
            0,
            Input::Checked {
                offers: vec![gateway, snapshot]
            }
        ),
        []
    );
}

#[test]
fn metadata_refused_is_reported() {
    let mut state = running();
    assert_eq!(
        step(
            &mut state,
            &C,
            0,
            Input::CheckFailed {
                why: "expired".into()
            }
        ),
        [Action::Report {
            part: String::new(),
            version: String::new(),
            outcome: Outcome::Refused("expired".into())
        }]
    );
}

#[test]
fn results_that_dont_fit_the_state_change_nothing() {
    let mut state = running();
    let before = state.clone();
    for input in [
        Input::Downloaded,
        Input::Hashed {
            length: 1,
            sha256: "x".into(),
        },
        Input::Installed,
        Input::Switched,
        Input::Health {
            healthy: true,
            restarts: 0,
        },
        Input::RolledBack,
    ] {
        assert_eq!(step(&mut state, &C, 0, input), []);
        assert_eq!(state, before);
    }
}

// Random runs.

fn pool() -> Vec<Target> {
    let mut out = Vec::new();
    for (i, v) in ["0.0.5", "0.1.0", "0.2.0", "0.3.0", "0.10.0"]
        .into_iter()
        .enumerate()
    {
        out.push(target(GATEWAY, v, (i % 4) as u64));
    }
    out.push(target(HOST_OS, "20261101T000000Z", 0));
    out.push(target(HOST_OS, "20261201T000000Z", 0));
    out
}

#[derive(Clone, Debug)]
enum Event {
    Started,
    Tick(u16),
    Checked(Vec<usize>),
    CheckFailed,
    Downloaded,
    DownloadFailed(u8),
    /// Whether the hash matches the target in hand.
    Hashed(bool),
    Installed,
    InstallFailed,
    Switched,
    Health(bool, u8),
    RolledBack,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        Just(Event::Started),
        any::<u16>().prop_map(|s| Event::Tick(s % 700)),
        prop::collection::vec(0..7usize, 0..3).prop_map(Event::Checked),
        Just(Event::CheckFailed),
        Just(Event::Downloaded),
        any::<u8>().prop_map(|j| Event::DownloadFailed(j % 16)),
        any::<bool>().prop_map(Event::Hashed),
        Just(Event::Installed),
        Just(Event::InstallFailed),
        Just(Event::Switched),
        (any::<bool>(), 0..5u8).prop_map(|(h, r)| Event::Health(h, r)),
        Just(Event::RolledBack),
    ]
}

fn in_hand(phase: &Phase) -> Option<&Target> {
    match phase {
        Phase::Idle => None,
        Phase::Downloading { target, .. }
        | Phase::Verifying { target }
        | Phase::Installing { target }
        | Phase::Installed { target }
        | Phase::Switching { target }
        | Phase::Trial { target, .. }
        | Phase::RollingBack { target, .. } => Some(target),
    }
}

fn not_older(new: &Option<String>, old: &Option<String>) -> bool {
    match (old, new) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(old), Some(new)) => !version::compare(new, old).is_lt(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn what_must_hold_whatever_happens(events in prop::collection::vec(event(), 1..80), window in any::<bool>()) {
        let config = Config {
            window: window.then_some(Window { start: 0, end: 600 }),
            ..C
        };
        let pool = pool();
        let mut state = running();
        let mut now = 0i64;
        for event in events {
            let input = match event {
                Event::Started => Input::Started,
                Event::Tick(s) => {
                    now += s as i64;
                    Input::Tick
                }
                Event::Checked(picks) => Input::Checked {
                    offers: picks.into_iter().map(|i| pool[i].clone()).collect(),
                },
                Event::CheckFailed => Input::CheckFailed { why: "x".into() },
                Event::Downloaded => Input::Downloaded,
                Event::DownloadFailed(j) => Input::DownloadFailed { jitter_s: j as u64 },
                Event::Hashed(good) => match (in_hand(&state.phase), good) {
                    (Some(t), true) => Input::Hashed { length: t.length, sha256: t.sha256.clone() },
                    _ => Input::Hashed { length: 1, sha256: "wrong".into() },
                },
                Event::Installed => Input::Installed,
                Event::InstallFailed => Input::InstallFailed { why: "x".into() },
                Event::Switched => Input::Switched,
                Event::Health(healthy, restarts) => Input::Health { healthy, restarts: restarts as u32 },
                Event::RolledBack => Input::RolledBack,
            };
            let input_was_health = match &input {
                Input::Health { healthy, restarts } => Some((*healthy, *restarts)),
                _ => None,
            };
            let before = state.clone();
            let actions = step(&mut state, &config, now, input);

            // Floors and confirmed versions never go down; bad versions stay bad.
            for (old, new) in [(&before.gateway, &state.gateway), (&before.host_os, &state.host_os)] {
                prop_assert!(new.floor >= old.floor);
                prop_assert!(not_older(&new.active, &old.active), "{:?} -> {:?}", old.active, new.active);
                prop_assert!(old.bad.iter().all(|v| new.bad.contains(v)));
                prop_assert!(new.active.as_ref().is_none_or(|a| !new.bad.contains(a)));
            }
            // The confirmed slot changes only on a gateway's confirm.
            if state.slot != before.slot {
                prop_assert!(actions.contains(&Action::Discard));
                prop_assert!(state.gateway.active != before.gateway.active);
            }
            for action in &actions {
                match action {
                    // Nothing is ever written into the release that's running...
                    Action::Install { target, slot } if target.part == GATEWAY => {
                        prop_assert_ne!(*slot, before.slot);
                    }
                    Action::Switch { slot } => prop_assert_ne!(*slot, before.slot),
                    // ...and a rollback always goes to the confirmed one.
                    Action::RollBack { slot } => prop_assert_eq!(*slot, before.slot),
                    // Nothing bad or below the floor is fetched.
                    Action::Download { target } => {
                        let part = if target.part == GATEWAY { &state.gateway } else { &state.host_os };
                        prop_assert!(!part.bad.contains(&target.version));
                        prop_assert!(target.security_version >= part.floor);
                    }
                    _ => {}
                }
            }
            // A switch only inside the window.
            if actions.iter().any(|a| matches!(a, Action::Switch { .. })) {
                prop_assert!(config.window.is_none_or(|w| w.open(now)));
            }
            // A trial is confirmed only after it has held its health for the
            // whole hold, with no more restarts than allowed.
            if let Phase::Trial { healthy_since, .. } = before.phase
                && state.gateway.active != before.gateway.active
            {
                prop_assert!(healthy_since.is_some_and(|h| now - h >= config.hold_s as i64));
                prop_assert!(matches!(input_was_health, Some((true, r)) if r <= config.restarts_allowed));
            }
        }
    }
}
