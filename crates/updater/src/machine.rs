//! The update's states, as docs/ota.md's table gives them, with no I/O.
//!
//! The updater feeds in what happened ([`Input`]) with the wall-clock time in
//! seconds, and carries out what comes back ([`Action`]) in order, feeding
//! each result back in. The whole [`State`] is written to disk after every
//! step, so a restart (a power cut, say) picks up where it stopped: the
//! `Started` input takes each state where the table's last column says.
//!
//! The node's kernel goes through the same states with a trial of its own
//! ([`Phase::NodeTrial`]): its slots are on the Level 3 host's TFTP root,
//! switched by the try file the loader reads, and it's judged by what the
//! node reports over the serial link, through the gateway's health file
//! ([`NodeReport`]): a new boot nonce, from the new slot, at the new
//! version, with fresh telemetry.

use serde::{Deserialize, Serialize};

use crate::metadata::{Target, newer};

/// The two application directories the gateway runs from, or the node's two
/// kernel slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Slot {
    #[default]
    A,
    B,
}

impl Slot {
    pub fn other(self) -> Slot {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Slot::A => "a",
            Slot::B => "b",
        }
    }
}

/// The parts this updater installs.
pub const GATEWAY: &str = "gateway";
pub const HOST_OS: &str = "host-os";
pub const NODE: &str = "node";

/// The timings, docs/ota.md's starting points by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// How often to look for an update while idle.
    pub poll_s: u64,
    /// How long the gateway has to become healthy on trial.
    pub trial_deadline_s: u64,
    /// How long it must stay healthy once it is.
    pub hold_s: u64,
    /// How often to look at its health on trial.
    pub probe_s: u64,
    /// Restarts by systemd that a trial survives; one more rolls it back.
    pub restarts_allowed: u32,
    /// The wait after a failed download, before the jitter.
    pub retry_s: u64,
    /// When a new gateway or node kernel may be switched in, or `None` for
    /// any time.
    pub window: Option<Window>,
    /// How long a node on trial that hasn't started again has before the
    /// restart is asked for again, when no answer said it went unanswered.
    pub node_reask_s: u64,
}

impl Config {
    pub const DEFAULT: Config = Config {
        poll_s: 15 * 60,
        trial_deadline_s: 10 * 60,
        hold_s: 2 * 60,
        probe_s: 5,
        restarts_allowed: 2,
        retry_s: 30,
        window: None,
        node_reask_s: 30,
    };
}

/// A daily window in UTC, as minutes after midnight. `start > end` wraps
/// past midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub start: u32,
    pub end: u32,
}

impl Window {
    pub fn open(self, now: i64) -> bool {
        let minute = (now.rem_euclid(86_400) / 60) as u32;
        if self.start <= self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }
}

/// What the device runs of one part, and what it won't run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// The confirmed version, or `None` before the first install.
    pub active: Option<String>,
    /// The lowest security version the device will install.
    pub floor: u64,
    /// Versions that failed, never tried again.
    pub bad: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Idle,
    /// Range requests into a partial file. `retry_at` is set after a failure.
    Downloading {
        target: Target,
        retry_at: Option<i64>,
    },
    Verifying {
        target: Target,
    },
    Installing {
        target: Target,
    },
    /// Installed in the inactive slot, waiting for the window to switch.
    Installed {
        target: Target,
    },
    Switching {
        target: Target,
    },
    Trial {
        target: Target,
        since: i64,
        healthy_since: Option<i64>,
    },
    /// The node's kernel on trial: the try file names the new slot, and the
    /// node was asked to start again. `from` is the boot nonce it had when
    /// the switch was made (`None` if it wasn't reporting), and `asked` when
    /// the restart was last asked for.
    NodeTrial {
        target: Target,
        since: i64,
        healthy_since: Option<i64>,
        from: Option<String>,
        asked: i64,
    },
    /// Back to the confirmed slot. After a power cut the version isn't held
    /// against itself: a trial cut short can't be judged.
    RollingBack {
        target: Target,
        power_cut: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub phase: Phase,
    pub gateway: Part,
    /// The gateway's confirmed slot: the one a rollback goes to.
    pub slot: Slot,
    pub host_os: Part,
    /// The node's kernel, and its confirmed slot on the TFTP root. Absent
    /// from a state saved before the node's updates were built.
    #[serde(default)]
    pub node: Part,
    #[serde(default)]
    pub node_slot: Slot,
    /// When to look for an update next. Not kept across a restart in any
    /// meaningful way: `Started` looks at once.
    pub next_check: i64,
    pub next_probe: i64,
}

impl State {
    pub fn new() -> State {
        State {
            phase: Phase::Idle,
            gateway: Part::default(),
            slot: Slot::A,
            host_os: Part::default(),
            node: Part::default(),
            node_slot: Slot::A,
            next_check: 0,
            next_probe: 0,
        }
    }

    fn part(&mut self, name: &str) -> Option<&mut Part> {
        match name {
            GATEWAY => Some(&mut self.gateway),
            HOST_OS => Some(&mut self.host_os),
            NODE => Some(&mut self.node),
            _ => None,
        }
    }

    /// The slot a new release of `part` goes into: the one its confirmed
    /// release isn't in.
    pub fn inactive(&self, part: &str) -> Slot {
        if part == NODE {
            self.node_slot.other()
        } else {
            self.slot.other()
        }
    }
}

/// What the node reported, from the gateway's health file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeReport {
    /// The health file is fresh, from the gateway running now, and the
    /// node's telemetry in it is fresh too.
    pub fresh: bool,
    /// The node's boot nonce, if the gateway has heard from it.
    pub nonce: Option<String>,
    /// The kernel it booted: `a`, `b` or `built-in`, and its version, once
    /// the gateway has read its boot record.
    pub source: Option<String>,
    pub version: Option<String>,
    /// The last restart request the gateway relayed went unanswered, for
    /// this nonce.
    pub unanswered: Option<String>,
}

/// What a node report says of a node kernel on trial in `slot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeVerdict {
    /// Started again, from the new slot at the new version, and reporting.
    Running,
    /// Started again, but on another kernel: the loader refused the new one,
    /// or fell back.
    OtherKernel,
    /// Not started again yet, or not reporting.
    Waiting,
}

pub fn node_verdict(
    report: &NodeReport,
    from: Option<&str>,
    slot: Slot,
    version: &str,
) -> NodeVerdict {
    let Some(nonce) = report.nonce.as_deref() else {
        return NodeVerdict::Waiting;
    };
    if !report.fresh || Some(nonce) == from {
        return NodeVerdict::Waiting;
    }
    match (report.source.as_deref(), report.version.as_deref()) {
        (Some(source), Some(v)) if source == slot.name() && v == version => NodeVerdict::Running,
        (Some(_), Some(_)) => NodeVerdict::OtherKernel,
        // The boot record isn't read yet.
        _ => NodeVerdict::Waiting,
    }
}

impl Default for State {
    fn default() -> Self {
        State::new()
    }
}

/// What happened, for the rules to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// The updater started, after a stop or a power cut.
    Started,
    /// Time passed.
    Tick,
    /// Fresh metadata assigns these bundles to this site, one per part at
    /// most, in the order to try them.
    Checked {
        offers: Vec<Target>,
    },
    /// The metadata couldn't be fetched or wasn't believed.
    CheckFailed {
        why: String,
    },
    /// The partial file reached the target's length.
    Downloaded,
    /// The download stopped short; `jitter_s` is a random wait to add.
    DownloadFailed {
        jitter_s: u64,
    },
    /// The whole file's length and SHA-256.
    Hashed {
        length: u64,
        sha256: String,
    },
    /// Unpacked into the inactive slot and synced, or for the host OS, the
    /// snapshot applied.
    Installed,
    InstallFailed {
        why: String,
    },
    /// The gateway now runs from the new slot.
    Switched,
    /// The gateway's health on trial: whether it's ready, its watchdog fed,
    /// its link streaming and its records acknowledged; and how many times
    /// systemd has restarted it since the switch.
    Health {
        healthy: bool,
        restarts: u32,
    },
    /// The gateway runs from the confirmed slot again, or the node's try
    /// file names it again and the node was asked to start again.
    RolledBack,
    /// The try file names the new slot, and the node, whose boot nonce was
    /// this (`None` if it wasn't reporting), was asked to start again.
    NodeSwitched {
        nonce: Option<String>,
    },
    /// What the node reports, on trial.
    NodeHealth(NodeReport),
}

/// What to report upward, to the update server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome", content = "why")]
pub enum Outcome {
    Confirmed,
    RolledBack,
    /// Rolled back after a power cut, to be tried again.
    Interrupted,
    /// Downloaded but not installed: wrong length or hash, or unfit.
    Bad(String),
    /// Below the security floor.
    BelowFloor,
    /// Metadata refused.
    Refused(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Fetch and check the metadata, then report `Checked` or `CheckFailed`.
    Check,
    /// Continue the download from the partial file's length.
    Download { target: Target },
    /// Hash the partial file.
    Hash { target: Target },
    /// Delete the partial file.
    Discard,
    /// Unpack into `slot` (gateway), or apply the snapshot (host OS).
    Install { target: Target, slot: Slot },
    /// Stop the gateway, point its symlink at `slot`, start it.
    Switch { slot: Slot },
    /// Read the gateway's health, then report `Health`.
    Probe,
    /// Point the symlink back at `slot` and restart the gateway.
    RollBack { slot: Slot },
    /// Point the node's try file at `slot`, and ask the node to start again
    /// with the nonce it reports now; then report `NodeSwitched`.
    SwitchNode { slot: Slot },
    /// Read what the node reports, then report `NodeHealth`.
    ProbeNode,
    /// Ask the node to start again: the start with this nonce.
    RestartNode { nonce: String },
    /// Mark the node's kernel in `slot` confirmed, so the loader raises its
    /// security floor to it at the next boot.
    ConfirmNode { slot: Slot },
    /// Point the try file back at `slot` (or at no slot, if it holds nothing
    /// confirmed) and ask the node to start again; then report `RolledBack`.
    RollBackNode { slot: Slot },
    Report {
        part: String,
        version: String,
        outcome: Outcome,
    },
}

pub fn step(state: &mut State, config: &Config, now: i64, input: Input) -> Vec<Action> {
    let mut out = Vec::new();
    let phase = state.phase.clone();
    match (phase, input) {
        (phase, Input::Started) => started(state, phase, now, &mut out),

        (Phase::Idle, Input::Tick) if now >= state.next_check => {
            state.next_check = now + config.poll_s as i64;
            out.push(Action::Check);
        }
        (Phase::Idle, Input::Checked { offers }) => {
            for target in offers {
                if let Some(action) = consider(state, target, &mut out) {
                    out.push(action);
                    break;
                }
            }
        }
        (Phase::Idle, Input::CheckFailed { why }) => out.push(Action::Report {
            part: String::new(),
            version: String::new(),
            outcome: Outcome::Refused(why),
        }),

        (
            Phase::Downloading {
                target,
                retry_at: Some(at),
            },
            Input::Tick,
        ) if now >= at => {
            state.phase = Phase::Downloading {
                target: target.clone(),
                retry_at: None,
            };
            out.push(Action::Download { target });
        }
        (Phase::Downloading { target, .. }, Input::Downloaded) => {
            state.phase = Phase::Verifying {
                target: target.clone(),
            };
            out.push(Action::Hash { target });
        }
        (Phase::Downloading { target, .. }, Input::DownloadFailed { jitter_s }) => {
            state.phase = Phase::Downloading {
                target,
                retry_at: Some(now + (config.retry_s + jitter_s) as i64),
            };
        }

        (Phase::Verifying { target }, Input::Hashed { length, sha256 }) => {
            if length == target.length && sha256 == target.sha256 {
                let slot = state.inactive(&target.part);
                state.phase = Phase::Installing {
                    target: target.clone(),
                };
                out.push(Action::Install { target, slot });
            } else {
                give_up(
                    state,
                    &target,
                    "not the length and hash targets lists".into(),
                    &mut out,
                );
            }
        }

        (Phase::Installing { target }, Input::InstallFailed { why }) => {
            give_up(state, &target, why, &mut out);
        }
        (Phase::Installing { target }, Input::Installed) => {
            if target.part == GATEWAY || target.part == NODE {
                state.phase = Phase::Installed { target };
                switch_if_open(state, config, now, &mut out);
            } else {
                confirm(state, &target, &mut out);
            }
        }
        (Phase::Installed { .. }, Input::Tick) => switch_if_open(state, config, now, &mut out),

        (Phase::Switching { target }, Input::Switched) => {
            state.phase = Phase::Trial {
                target,
                since: now,
                healthy_since: None,
            };
            state.next_probe = now;
            out.push(Action::Probe);
        }

        (Phase::Trial { .. }, Input::Tick) if now >= state.next_probe => {
            state.next_probe = now + config.probe_s as i64;
            out.push(Action::Probe);
        }

        (Phase::Switching { target }, Input::NodeSwitched { nonce }) if target.part == NODE => {
            state.phase = Phase::NodeTrial {
                target,
                since: now,
                healthy_since: None,
                from: nonce,
                asked: now,
            };
            state.next_probe = now;
            out.push(Action::ProbeNode);
        }
        (Phase::NodeTrial { .. }, Input::Tick) if now >= state.next_probe => {
            state.next_probe = now + config.probe_s as i64;
            out.push(Action::ProbeNode);
        }
        (
            Phase::NodeTrial {
                target,
                since,
                healthy_since,
                from,
                asked,
            },
            Input::NodeHealth(report),
        ) => node_health(
            state,
            config,
            now,
            NodeTrial {
                target,
                since,
                healthy_since,
                from,
                asked,
            },
            &report,
            &mut out,
        ),
        (
            Phase::Trial {
                target,
                since,
                healthy_since,
            },
            Input::Health { healthy, restarts },
        ) => {
            let deadline = since + config.trial_deadline_s as i64;
            if restarts > config.restarts_allowed {
                roll_back(state, target, false, &mut out);
            } else if healthy {
                let healthy_since = healthy_since.unwrap_or(now);
                if now - healthy_since >= config.hold_s as i64 {
                    state.slot = state.slot.other();
                    confirm(state, &target, &mut out);
                } else {
                    state.phase = Phase::Trial {
                        target,
                        since,
                        healthy_since: Some(healthy_since),
                    };
                }
            } else if now >= deadline {
                roll_back(state, target, false, &mut out);
            } else {
                state.phase = Phase::Trial {
                    target,
                    since,
                    healthy_since: None,
                };
            }
        }

        (Phase::RollingBack { target, power_cut }, Input::RolledBack) => {
            if !power_cut {
                mark_bad(state, &target);
            }
            state.phase = Phase::Idle;
            out.push(Action::Discard);
            out.push(Action::Report {
                part: target.part,
                version: target.version,
                outcome: if power_cut {
                    Outcome::Interrupted
                } else {
                    Outcome::RolledBack
                },
            });
        }

        // Anything else doesn't fit the state, and changes nothing: a late
        // result from before a restart, say.
        _ => {}
    }
    out
}

/// The table's last column: where each state comes back after a restart.
fn started(state: &mut State, phase: Phase, now: i64, out: &mut Vec<Action>) {
    match phase {
        Phase::Idle => {
            state.next_check = now;
        }
        Phase::Downloading { target, .. } => {
            state.phase = Phase::Downloading {
                target: target.clone(),
                retry_at: None,
            };
            out.push(Action::Download { target });
        }
        Phase::Verifying { target } => out.push(Action::Hash { target }),
        Phase::Installing { target } => {
            let slot = state.inactive(&target.part);
            out.push(Action::Install { target, slot });
        }
        Phase::Installed { .. } => {}
        Phase::Switching { target }
        | Phase::Trial { target, .. }
        | Phase::NodeTrial { target, .. } => {
            roll_back(state, target, true, out);
        }
        Phase::RollingBack { target, .. } => out.push(roll_back_action(state, &target)),
    }
}

/// The download to start for `target`, if the device should take it.
fn consider(state: &mut State, target: Target, out: &mut Vec<Action>) -> Option<Action> {
    let part = state.part(&target.part)?;
    let wanted = part
        .active
        .as_deref()
        .is_none_or(|active| newer(&target.version, active));
    if !wanted || part.bad.contains(&target.version) {
        return None;
    }
    if target.security_version < part.floor {
        out.push(Action::Report {
            part: target.part.clone(),
            version: target.version.clone(),
            outcome: Outcome::BelowFloor,
        });
        return None;
    }
    state.phase = Phase::Downloading {
        target: target.clone(),
        retry_at: None,
    };
    Some(Action::Download { target })
}

fn switch_if_open(state: &mut State, config: &Config, now: i64, out: &mut Vec<Action>) {
    let Phase::Installed { target } = state.phase.clone() else {
        return;
    };
    if config.window.is_none_or(|w| w.open(now)) {
        let slot = state.inactive(&target.part);
        out.push(if target.part == NODE {
            Action::SwitchNode { slot }
        } else {
            Action::Switch { slot }
        });
        state.phase = Phase::Switching { target };
    }
}

/// A node trial's fields, as [`Phase::NodeTrial`] holds them.
struct NodeTrial {
    target: Target,
    since: i64,
    healthy_since: Option<i64>,
    from: Option<String>,
    asked: i64,
}

fn node_health(
    state: &mut State,
    config: &Config,
    now: i64,
    trial: NodeTrial,
    report: &NodeReport,
    out: &mut Vec<Action>,
) {
    let NodeTrial {
        target,
        since,
        healthy_since,
        from,
        mut asked,
    } = trial;
    let slot = state.node_slot.other();
    match node_verdict(report, from.as_deref(), slot, &target.version) {
        NodeVerdict::Running => {
            let healthy_since = healthy_since.unwrap_or(now);
            if now - healthy_since >= config.hold_s as i64 {
                out.push(Action::ConfirmNode { slot });
                state.node_slot = slot;
                confirm(state, &target, out);
            } else {
                state.phase = Phase::NodeTrial {
                    target,
                    since,
                    healthy_since: Some(healthy_since),
                    from,
                    asked,
                };
            }
        }
        // The loader didn't start the new kernel: waiting won't change that.
        NodeVerdict::OtherKernel => roll_back(state, target, false, out),
        NodeVerdict::Waiting if now >= since + config.trial_deadline_s as i64 => {
            roll_back(state, target, false, out);
        }
        NodeVerdict::Waiting => {
            // Still the start the switch was made under: ask again, at once
            // if the last request went unanswered, otherwise now and then.
            if let Some(nonce) = from.as_deref()
                && report.nonce.as_deref() == Some(nonce)
                && (report.unanswered.as_deref() == Some(nonce)
                    || now - asked >= config.node_reask_s as i64)
            {
                out.push(Action::RestartNode {
                    nonce: nonce.into(),
                });
                asked = now;
            }
            state.phase = Phase::NodeTrial {
                target,
                since,
                healthy_since: None,
                from,
                asked,
            };
        }
    }
}

fn roll_back_action(state: &State, target: &Target) -> Action {
    if target.part == NODE {
        Action::RollBackNode {
            slot: state.node_slot,
        }
    } else {
        Action::RollBack { slot: state.slot }
    }
}

fn roll_back(state: &mut State, target: Target, power_cut: bool, out: &mut Vec<Action>) {
    out.push(roll_back_action(state, &target));
    state.phase = Phase::RollingBack { target, power_cut };
}

fn confirm(state: &mut State, target: &Target, out: &mut Vec<Action>) {
    if let Some(part) = state.part(&target.part) {
        part.active = Some(target.version.clone());
        part.floor = part.floor.max(target.security_version);
    }
    state.phase = Phase::Idle;
    out.push(Action::Discard);
    out.push(Action::Report {
        part: target.part.clone(),
        version: target.version.clone(),
        outcome: Outcome::Confirmed,
    });
}

fn mark_bad(state: &mut State, target: &Target) {
    if let Some(part) = state.part(&target.part)
        && !part.bad.contains(&target.version)
    {
        part.bad.push(target.version.clone());
    }
}

fn give_up(state: &mut State, target: &Target, why: String, out: &mut Vec<Action>) {
    mark_bad(state, target);
    state.phase = Phase::Idle;
    out.push(Action::Discard);
    out.push(Action::Report {
        part: target.part.clone(),
        version: target.version.clone(),
        outcome: Outcome::Bad(why),
    });
}
