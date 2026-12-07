//! The update's states, as docs/ota.md's table gives them: each row walked
//! through, then random runs that check what must hold whatever happens.

use governor_updater::machine::{
    Action, Config, GATEWAY, HOST_OS, Input, NODE, NodeReport, Outcome, Phase, Slot, State, Window,
    step,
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
    let slot = state.inactive(&target.part);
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

// The node's kernel.

/// A site running gateway 0.1.0 and node kernel 0.9.0 from slot A, floor 1.
fn running_node() -> State {
    let mut state = running();
    state.node.active = Some("0.9.0".into());
    state.node.floor = 1;
    state
}

/// A fresh report from the node: its start `nonce`, from `source` at
/// `version`.
fn node(nonce: &str, source: &str, version: &str) -> NodeReport {
    NodeReport {
        fresh: true,
        nonce: Some(nonce.into()),
        source: Some(source.into()),
        version: Some(version.into()),
        unanswered: None,
    }
}

/// Takes the node kernel `new` to its trial in slot B, switched while the
/// node reported start `n1`, at time 10.
fn node_on_trial(state: &mut State, new: &Target) {
    install(state, 0, new);
    assert_eq!(
        step(state, &C, 1, Input::Installed),
        [Action::SwitchNode { slot: Slot::B }]
    );
    assert_eq!(
        step(
            state,
            &C,
            10,
            Input::NodeSwitched {
                nonce: Some("n1".into())
            }
        ),
        [Action::ProbeNode]
    );
}

#[test]
fn a_node_kernel_that_starts_and_holds_is_confirmed() {
    let mut state = running_node();
    let new = target(NODE, "0.10.0", 2);
    node_on_trial(&mut state, &new);
    // Still the old start: nothing yet.
    assert_eq!(
        step(
            &mut state,
            &C,
            15,
            Input::NodeHealth(node("n1", "a", "0.9.0"))
        ),
        []
    );
    assert_eq!(step(&mut state, &C, 15, Input::Tick), [Action::ProbeNode]);
    // A new start, from slot B at the new version: the hold starts.
    assert_eq!(
        step(
            &mut state,
            &C,
            20,
            Input::NodeHealth(node("n2", "b", "0.10.0"))
        ),
        []
    );
    // A report gone stale starts the hold over.
    let stale = NodeReport {
        fresh: false,
        ..node("n2", "b", "0.10.0")
    };
    step(&mut state, &C, 60, Input::NodeHealth(stale));
    step(
        &mut state,
        &C,
        70,
        Input::NodeHealth(node("n2", "b", "0.10.0")),
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            189,
            Input::NodeHealth(node("n2", "b", "0.10.0"))
        ),
        []
    );
    assert_eq!(
        step(
            &mut state,
            &C,
            190,
            Input::NodeHealth(node("n2", "b", "0.10.0"))
        ),
        [
            Action::ConfirmNode { slot: Slot::B },
            Action::Discard,
            report(&new, Outcome::Confirmed)
        ]
    );
    assert_eq!(state.phase, Phase::Idle);
    assert_eq!(state.node_slot, Slot::B);
    assert_eq!(state.node.active.as_deref(), Some("0.10.0"));
    assert_eq!(state.node.floor, 2);
    // The gateway's slot and release are the gateway's own.
    assert_eq!(state.slot, Slot::A);
    assert_eq!(state.gateway.active.as_deref(), Some("0.1.0"));
}

#[test]
fn a_node_that_started_another_kernel_rolls_back_at_once() {
    for (source, version) in [("a", "0.9.0"), ("built-in", "0.9.0"), ("b", "0.0.1")] {
        let mut state = running_node();
        let new = target(NODE, "0.10.0", 2);
        node_on_trial(&mut state, &new);
        assert_eq!(
            step(
                &mut state,
                &C,
                20,
                Input::NodeHealth(node("n2", source, version))
            ),
            [Action::RollBackNode { slot: Slot::A }],
            "{source} {version}"
        );
        assert_eq!(
            step(&mut state, &C, 21, Input::RolledBack),
            [Action::Discard, report(&new, Outcome::RolledBack)]
        );
        assert_eq!(state.node_slot, Slot::A);
        assert_eq!(state.node.active.as_deref(), Some("0.9.0"));
        assert!(state.node.bad.contains(&"0.10.0".to_string()));
    }
}

#[test]
fn a_node_that_never_starts_the_new_kernel_rolls_back_at_the_deadline() {
    let mut state = running_node();
    let new = target(NODE, "0.10.0", 2);
    node_on_trial(&mut state, &new);
    let quiet = NodeReport::default();
    assert_eq!(
        step(&mut state, &C, 609, Input::NodeHealth(quiet.clone())),
        []
    );
    assert_eq!(
        step(&mut state, &C, 610, Input::NodeHealth(quiet)),
        [Action::RollBackNode { slot: Slot::A }]
    );
}

#[test]
fn a_node_still_on_its_old_start_is_asked_again() {
    let mut state = running_node();
    let new = target(NODE, "0.10.0", 2);
    node_on_trial(&mut state, &new);
    let old = node("n1", "a", "0.9.0");
    // Asked at 10: not again until node_reask_s has passed...
    assert_eq!(step(&mut state, &C, 39, Input::NodeHealth(old.clone())), []);
    assert_eq!(
        step(&mut state, &C, 40, Input::NodeHealth(old.clone())),
        [Action::RestartNode { nonce: "n1".into() }]
    );
    assert_eq!(step(&mut state, &C, 45, Input::NodeHealth(old.clone())), []);
    // ...unless the gateway says the request went unanswered.
    let unanswered = NodeReport {
        unanswered: Some("n1".into()),
        ..old.clone()
    };
    assert_eq!(
        step(&mut state, &C, 50, Input::NodeHealth(unanswered)),
        [Action::RestartNode { nonce: "n1".into() }]
    );
    // A request for another start going unanswered isn't this one.
    let other = NodeReport {
        unanswered: Some("n0".into()),
        ..old
    };
    assert_eq!(step(&mut state, &C, 55, Input::NodeHealth(other)), []);
    // A node that wasn't reporting at the switch is never asked: it picks
    // the try file up when it next starts.
    let mut state = running_node();
    install(&mut state, 0, &new);
    step(&mut state, &C, 1, Input::Installed);
    step(&mut state, &C, 10, Input::NodeSwitched { nonce: None });
    assert_eq!(
        step(
            &mut state,
            &C,
            100,
            Input::NodeHealth(NodeReport::default())
        ),
        []
    );
}

#[test]
fn a_power_cut_during_a_node_trial_rolls_the_node_back() {
    let mut state = running_node();
    let new = target(NODE, "0.10.0", 2);
    node_on_trial(&mut state, &new);
    assert_eq!(
        step(&mut state, &C, 30, Input::Started),
        [Action::RollBackNode { slot: Slot::A }]
    );
    // And again if the power goes during the rollback.
    assert_eq!(
        step(&mut state, &C, 31, Input::Started),
        [Action::RollBackNode { slot: Slot::A }]
    );
    step(&mut state, &C, 32, Input::RolledBack);
    assert_eq!(state.phase, Phase::Idle);
    assert_eq!(state.node.active.as_deref(), Some("0.9.0"));
}

#[test]
fn a_node_kernel_below_the_floor_is_refused() {
    let mut state = running_node();
    state.node.floor = 3;
    let low = target(NODE, "0.10.0", 2);
    assert_eq!(
        step(
            &mut state,
            &C,
            0,
            Input::Checked {
                offers: vec![low.clone()]
            }
        ),
        [report(&low, Outcome::BelowFloor)]
    );
    assert_eq!(state.phase, Phase::Idle);
}

#[test]
fn a_state_saved_before_node_updates_still_loads() {
    let mut json = serde_json::to_value(running()).unwrap();
    let object = json.as_object_mut().unwrap();
    object.remove("node");
    object.remove("node_slot");
    let state: State = serde_json::from_value(json).unwrap();
    assert_eq!(state.node.active, None);
    assert_eq!(state.node_slot, Slot::A);
    assert_eq!(state.gateway.active.as_deref(), Some("0.1.0"));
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
    out.push(target(NODE, "0.9.1", 1));
    out.push(target(NODE, "0.11.0", 2));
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
    /// The node's report: which of a few starts, which source, and whether
    /// it's fresh and the last request went unanswered.
    NodeSwitched(Option<u8>),
    NodeHealth(Option<u8>, u8, bool, bool),
    RolledBack,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        Just(Event::Started),
        any::<u16>().prop_map(|s| Event::Tick(s % 700)),
        prop::collection::vec(0..9usize, 0..3).prop_map(Event::Checked),
        Just(Event::CheckFailed),
        Just(Event::Downloaded),
        any::<u8>().prop_map(|j| Event::DownloadFailed(j % 16)),
        any::<bool>().prop_map(Event::Hashed),
        Just(Event::Installed),
        Just(Event::InstallFailed),
        Just(Event::Switched),
        (any::<bool>(), 0..5u8).prop_map(|(h, r)| Event::Health(h, r)),
        prop::option::of(0..3u8).prop_map(Event::NodeSwitched),
        (
            prop::option::of(0..3u8),
            0..3u8,
            any::<bool>(),
            any::<bool>()
        )
            .prop_map(|(n, s, f, u)| Event::NodeHealth(n, s, f, u)),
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
        | Phase::NodeTrial { target, .. }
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
        let mut state = running_node();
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
                Event::NodeSwitched(n) => Input::NodeSwitched { nonce: n.map(|n| format!("n{n}")) },
                Event::NodeHealth(n, source, fresh, unanswered) => {
                    let version = match in_hand(&state.phase) {
                        Some(t) if source == 1 => t.version.clone(),
                        _ => "0.9.0".into(),
                    };
                    let nonce = n.map(|n| format!("n{n}"));
                    Input::NodeHealth(NodeReport {
                        fresh,
                        unanswered: nonce.clone().filter(|_| unanswered),
                        nonce,
                        source: Some(["a", "b", "built-in"][source as usize].into()),
                        version: Some(version),
                    })
                }
                Event::RolledBack => Input::RolledBack,
            };
            let input_was_health = match &input {
                Input::Health { healthy, restarts } => Some((*healthy, *restarts)),
                _ => None,
            };
            let before = state.clone();
            let actions = step(&mut state, &config, now, input);

            // Floors and confirmed versions never go down; bad versions stay bad.
            for (old, new) in [
                (&before.gateway, &state.gateway),
                (&before.host_os, &state.host_os),
                (&before.node, &state.node),
            ] {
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
            // The node's confirmed slot changes only on a node kernel's
            // confirm, which marks that slot confirmed.
            if state.node_slot != before.node_slot {
                let confirm = Action::ConfirmNode { slot: state.node_slot };
                prop_assert!(actions.contains(&confirm), "no confirm of the new slot");
                prop_assert!(state.node.active != before.node.active);
            }
            for action in &actions {
                match action {
                    // Nothing is ever written into the release that's running...
                    Action::Install { target, slot } if target.part == GATEWAY => {
                        prop_assert_ne!(*slot, before.slot);
                    }
                    Action::Install { target, slot } if target.part == NODE => {
                        prop_assert_ne!(*slot, before.node_slot);
                    }
                    Action::Switch { slot } => prop_assert_ne!(*slot, before.slot),
                    Action::SwitchNode { slot } => prop_assert_ne!(*slot, before.node_slot),
                    // ...and a rollback always goes to the confirmed one.
                    Action::RollBack { slot } => prop_assert_eq!(*slot, before.slot),
                    Action::RollBackNode { slot } => prop_assert_eq!(*slot, before.node_slot),
                    // Only the new slot is confirmed, and only from a trial.
                    Action::ConfirmNode { slot } => {
                        let on_trial = matches!(before.phase, Phase::NodeTrial { .. });
                        prop_assert!(on_trial, "a confirm outside a trial");
                        prop_assert_ne!(*slot, before.node_slot);
                    }
                    // Nothing bad or below the floor is fetched.
                    Action::Download { target } => {
                        let part = match target.part.as_str() {
                            GATEWAY => &state.gateway,
                            NODE => &state.node,
                            _ => &state.host_os,
                        };
                        prop_assert!(!part.bad.contains(&target.version));
                        prop_assert!(target.security_version >= part.floor);
                    }
                    _ => {}
                }
            }
            // A switch only inside the window.
            if actions.iter().any(|a| matches!(a, Action::Switch { .. } | Action::SwitchNode { .. })) {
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
            // A node kernel is confirmed only after the node has reported a
            // new start of it, from the new slot, for the whole hold.
            if let Phase::NodeTrial { healthy_since, .. } = &before.phase
                && state.node.active != before.node.active
            {
                prop_assert!(healthy_since.is_some_and(|h| now - h >= config.hold_s as i64));
            }
        }
    }
}
