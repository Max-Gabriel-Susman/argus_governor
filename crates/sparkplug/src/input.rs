//! The decoder adapter's own edge node, `argus-input`: its metrics, its
//! NBIRTH and NDATA, and the primary host's check that turns each NDATA into
//! at most one step.
//!
//! With a Sparkplug host as the primary host, the adapter's commands can't
//! go to the stand-in host's command port: they have to reach the host the
//! way the site does. So the adapter is an edge node of its own, and each
//! command it fires is one NDATA. The host turns each into a step of the
//! setpoints it holds, and the site still sees nothing but leases.
//!
//! | Metric | Alias | Datatype | Written by the host |
//! | --- | --- | --- | --- |
//! | `bdSeq` | none | Int64 | no |
//! | `Node Control/Rebirth` | 1 | Boolean | yes: true asks for a new NBIRTH |
//! | `Input/run_nonce` | 2 | UInt64 | no: drawn fresh at each start of the adapter |
//! | `Input/command` | 3 | String | no: the command's name, null in the NBIRTH |
//! | `Input/sequence` | 4 | UInt64 | no: the command's number in this run; in the NBIRTH, the last one sent, null before the first |
//!
//! Each NDATA carries all three `Input/` metrics, by alias. The readers find
//! each metric by [`Metric::refers_to`]'s rule, as the site's do. The command's
//! name is the stand-in host's (`real-up`, `real-down`, `reactive-up`,
//! `reactive-down`); this module only checks that it's there and short,
//! and the host refuses a name it doesn't know, as its command port does.
//!
//! The host takes a step only from a born node, only from the run its
//! latest NBIRTH announced, and only with a sequence above the last one it
//! took from that run, so a repeated or late NDATA changes nothing. The
//! NBIRTH's `Input/sequence` covers a host that restarted: anything sent
//! before the birth counts as taken, since a step that arrives late is
//! worse than one that never arrives.

use crate::codec::{Metric, Payload, Value};
use crate::metrics::{DataType, bd_seq_metric};

/// The longest command name a step may carry, in bytes. The longest of the
/// four is 13.
pub const MAX_COMMAND_BYTES: usize = 32;

/// One of the adapter node's metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Name {
    BdSeq,
    Rebirth,
    RunNonce,
    Command,
    Sequence,
}

impl Name {
    /// Every metric, in the order the NBIRTH declares them.
    pub const ALL: [Self; 5] = [
        Self::BdSeq,
        Self::Rebirth,
        Self::RunNonce,
        Self::Command,
        Self::Sequence,
    ];

    /// The three in each step's NDATA.
    pub const STEP: [Self; 3] = [Self::RunNonce, Self::Command, Self::Sequence];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BdSeq => "bdSeq",
            Self::Rebirth => "Node Control/Rebirth",
            Self::RunNonce => "Input/run_nonce",
            Self::Command => "Input/command",
            Self::Sequence => "Input/sequence",
        }
    }

    /// The alias the NBIRTH gives it. `bdSeq` has none.
    pub fn alias(self) -> Option<u64> {
        Some(match self {
            Self::BdSeq => return None,
            Self::Rebirth => 1,
            Self::RunNonce => 2,
            Self::Command => 3,
            Self::Sequence => 4,
        })
    }

    pub fn datatype(self) -> DataType {
        match self {
            Self::BdSeq => DataType::Int64,
            Self::Rebirth => DataType::Boolean,
            Self::RunNonce | Self::Sequence => DataType::UInt64,
            Self::Command => DataType::String,
        }
    }

    /// Whether the host may write it in an NCMD.
    pub fn writable(self) -> bool {
        self == Self::Rebirth
    }
}

/// What the adapter's NBIRTH says, beyond declaring its metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Birth {
    /// The nonce this run of the adapter drew at its start.
    pub run_nonce: u64,
    /// The last sequence this run has sent, if it has sent a step.
    pub last_sequence: Option<u64>,
}

/// One command, as an NDATA carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The run that sent it.
    pub run_nonce: u64,
    /// Its number in that run.
    pub sequence: u64,
    /// The host's name for the command.
    pub command: String,
}

/// A metric declared in full: name, alias and datatype.
fn declared(name: Name, value: Option<Value>, timestamp_ms: u64) -> Metric {
    Metric {
        name: Some(name.as_str().to_owned()),
        alias: name.alias(),
        timestamp: Some(timestamp_ms),
        datatype: Some(name.datatype() as u32),
        is_null: value.is_none(),
        value,
        ..Metric::default()
    }
}

/// The adapter's NBIRTH: `bdSeq`, then every other metric with its alias
/// and datatype. The rebirth flag is false, the run nonce is this run's,
/// the command is null and the sequence is the last one sent (null before
/// the first). Its NDEATH is [`crate::metrics::death`], the same as the
/// site's: `bdSeq` alone.
pub fn birth(timestamp_ms: u64, bd_seq: u8, seq: u8, node: &Birth) -> Payload {
    let metrics = Name::ALL
        .into_iter()
        .map(|name| match name {
            Name::BdSeq => {
                let mut metric = bd_seq_metric(bd_seq);
                metric.timestamp = Some(timestamp_ms);
                metric
            }
            Name::Rebirth => declared(name, Some(Value::Boolean(false)), timestamp_ms),
            Name::RunNonce => declared(name, Some(Value::Long(node.run_nonce)), timestamp_ms),
            Name::Command => declared(name, None, timestamp_ms),
            Name::Sequence => declared(name, node.last_sequence.map(Value::Long), timestamp_ms),
        })
        .collect();
    Payload {
        timestamp: Some(timestamp_ms),
        metrics,
        seq: Some(u64::from(seq)),
    }
}

/// One step's NDATA: the run nonce, the command and the sequence, by alias.
pub fn data(timestamp_ms: u64, seq: u8, step: &Step) -> Payload {
    let values = [
        Value::Long(step.run_nonce),
        Value::String(step.command.clone()),
        Value::Long(step.sequence),
    ];
    let metrics = Name::STEP
        .into_iter()
        .zip(values)
        .map(|(name, value)| Metric {
            alias: name.alias(),
            timestamp: Some(timestamp_ms),
            value: Some(value),
            ..Metric::default()
        })
        .collect();
    Payload {
        timestamp: Some(timestamp_ms),
        metrics,
        seq: Some(u64::from(seq)),
    }
}

/// A metric by [`Metric::refers_to`]'s rule: by its name, and by its alias
/// only if it has no name; a name with another metric's alias is neither.
fn find(payload: &Payload, name: Name) -> Option<&Metric> {
    payload
        .metrics
        .iter()
        .find(|m| m.refers_to(name.as_str(), name.alias()))
}

/// A metric's value: Some(None) when it's null, None when it's missing or
/// half null.
fn nullable(payload: &Payload, name: Name) -> Option<Option<&Value>> {
    let metric = find(payload, name)?;
    match (metric.is_null, &metric.value) {
        (true, None) => Some(None),
        (false, Some(value)) => Some(Some(value)),
        _ => None,
    }
}

/// Reads what the adapter's NBIRTH says. For the hosts and the tests. None
/// if the run nonce is missing or null, or either is malformed.
pub fn read_birth(payload: &Payload) -> Option<Birth> {
    let run_nonce = match nullable(payload, Name::RunNonce)? {
        Some(Value::Long(v)) => *v,
        _ => return None,
    };
    let last_sequence = match nullable(payload, Name::Sequence)? {
        None => None,
        Some(Value::Long(v)) => Some(*v),
        Some(_) => return None,
    };
    Some(Birth {
        run_nonce,
        last_sequence,
    })
}

/// Reads a step from an NDATA. For the hosts and the tests. None if any of
/// the three is missing, null or in the wrong field, or the command is
/// empty or longer than [`MAX_COMMAND_BYTES`].
pub fn read_step(payload: &Payload) -> Option<Step> {
    let run_nonce = match nullable(payload, Name::RunNonce)?? {
        Value::Long(v) => *v,
        _ => return None,
    };
    let command = match nullable(payload, Name::Command)?? {
        Value::String(text) if !text.is_empty() && text.len() <= MAX_COMMAND_BYTES => text.clone(),
        _ => return None,
    };
    let sequence = match nullable(payload, Name::Sequence)?? {
        Value::Long(v) => *v,
        _ => return None,
    };
    Some(Step {
        run_nonce,
        sequence,
        command,
    })
}

/// Why the host didn't take a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// The node isn't born: no NBIRTH yet, or an NDEATH since the last one.
    /// The host should ask it for a rebirth.
    NotBorn,
    /// From a run other than the one the latest NBIRTH announced.
    OtherRun { born: u64, step: u64 },
    /// A sequence at or below the last one taken from this run.
    NotNew { last: u64, step: u64 },
}

impl std::fmt::Display for Ignored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotBorn => f.write_str("a step from a node that isn't born"),
            Self::OtherRun { born, step } => write!(
                f,
                "a step from run {step:#018x}, but the node was born as run {born:#018x}"
            ),
            Self::NotNew { last, step } => {
                write!(f, "step {step} is not above the last one taken, {last}")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
    nonce: u64,
    bd_seq: u8,
    born: bool,
    last: Option<u64>,
}

/// The primary host's view of one adapter node: which run it was born as,
/// whether it's still born, and the last sequence taken from that run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Steps {
    run: Option<Run>,
}

impl Steps {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the node is born: an NBIRTH, and no NDEATH ending it since.
    pub fn is_born(&self) -> bool {
        self.run.is_some_and(|run| run.born)
    }

    /// An NBIRTH with this `bdSeq`. A rebirth of the same run keeps the last
    /// sequence taken, raised to the one the birth says was sent. A new run
    /// starts from what its birth says.
    pub fn birth(&mut self, bd_seq: u8, birth: &Birth) {
        let last = match self.run {
            Some(run) if run.nonce == birth.run_nonce => run.last.max(birth.last_sequence),
            _ => birth.last_sequence,
        };
        self.run = Some(Run {
            nonce: birth.run_nonce,
            bd_seq,
            born: true,
            last,
        });
    }

    /// An NDEATH with this `bdSeq`. It ends the birth only if it carries the
    /// birth's `bdSeq`: a will from an older connection, published late,
    /// changes nothing. Returns whether it ended the birth.
    pub fn death(&mut self, bd_seq: u8) -> bool {
        match &mut self.run {
            Some(run) if run.born && run.bd_seq == bd_seq => {
                run.born = false;
                true
            }
            _ => false,
        }
    }

    /// A step from an NDATA: Ok if the host should act on it, once.
    pub fn take(&mut self, step: &Step) -> Result<(), Ignored> {
        let run = match &mut self.run {
            Some(run) if run.born => run,
            _ => return Err(Ignored::NotBorn),
        };
        if step.run_nonce != run.nonce {
            return Err(Ignored::OtherRun {
                born: run.nonce,
                step: step.run_nonce,
            });
        }
        if let Some(last) = run.last
            && step.sequence <= last
        {
            return Err(Ignored::NotNew {
                last,
                step: step.sequence,
            });
        }
        run.last = Some(step.sequence);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::read_bd_seq;

    const RUN: u64 = 0x0123_4567_89AB_CDEF;

    fn step(run_nonce: u64, sequence: u64, command: &str) -> Step {
        Step {
            run_nonce,
            sequence,
            command: command.into(),
        }
    }

    fn by_alias(alias: u64, value: Option<Value>) -> Metric {
        Metric {
            alias: Some(alias),
            is_null: value.is_none(),
            value,
            ..Metric::default()
        }
    }

    fn wire(payload: &Payload) -> Payload {
        Payload::decode(&payload.encode()).expect("a payload this crate made decodes")
    }

    fn born(run_nonce: u64, last_sequence: Option<u64>) -> Steps {
        let mut steps = Steps::new();
        steps.birth(
            0,
            &Birth {
                run_nonce,
                last_sequence,
            },
        );
        steps
    }

    #[test]
    fn every_input_metric_has_its_own_name_and_alias() {
        for a in Name::ALL {
            for b in Name::ALL {
                if a != b {
                    assert_ne!(a.as_str(), b.as_str());
                    assert!(a.alias().is_none() || a.alias() != b.alias());
                }
            }
        }
        assert_eq!(Name::BdSeq.alias(), None);
        assert_eq!(Name::Command.datatype() as u32, 12);
        let writable: Vec<_> = Name::ALL.into_iter().filter(|n| n.writable()).collect();
        assert_eq!(writable, [Name::Rebirth]);
    }

    #[test]
    fn the_birth_declares_each_metric_with_the_run_nonce_and_the_last_sequence() {
        let payload = birth(
            1000,
            9,
            0,
            &Birth {
                run_nonce: RUN,
                last_sequence: Some(41),
            },
        );
        assert_eq!((payload.timestamp, payload.seq), (Some(1000), Some(0)));
        let expected = [
            ("bdSeq", None, 4, Some(Value::Long(9))),
            (
                "Node Control/Rebirth",
                Some(1),
                11,
                Some(Value::Boolean(false)),
            ),
            ("Input/run_nonce", Some(2), 8, Some(Value::Long(RUN))),
            ("Input/command", Some(3), 12, None),
            ("Input/sequence", Some(4), 8, Some(Value::Long(41))),
        ];
        assert_eq!(payload.metrics.len(), expected.len());
        for (metric, (name, alias, datatype, value)) in payload.metrics.iter().zip(expected) {
            assert_eq!(metric.name.as_deref(), Some(name));
            assert_eq!(metric.alias, alias, "{name}");
            assert_eq!(metric.datatype, Some(datatype), "{name}");
            assert_eq!(metric.is_null, value.is_none(), "{name}");
            assert_eq!(metric.value, value, "{name}");
            assert_eq!(metric.timestamp, Some(1000), "{name}");
        }
        assert_eq!(read_bd_seq(&payload), Some(9));
    }

    #[test]
    fn a_host_reads_the_birth_back() {
        for node in [
            Birth {
                run_nonce: RUN,
                last_sequence: None,
            },
            Birth {
                run_nonce: 0,
                last_sequence: Some(0),
            },
            Birth {
                run_nonce: u64::MAX,
                last_sequence: Some(u64::MAX),
            },
        ] {
            let payload = birth(5, 255, 0, &node);
            assert_eq!(read_birth(&payload), Some(node));
            assert_eq!(read_birth(&wire(&payload)), Some(node));
        }
    }

    #[test]
    fn a_birth_without_a_usable_run_nonce_cant_be_read() {
        let good = birth(
            5,
            1,
            0,
            &Birth {
                run_nonce: RUN,
                last_sequence: Some(3),
            },
        );
        let spoil = |at: usize, metric: Option<Metric>| {
            let mut payload = good.clone();
            match metric {
                Some(metric) => payload.metrics[at] = metric,
                None => {
                    payload.metrics.remove(at);
                }
            }
            payload
        };
        let named = |name: Name, value: Option<Value>, is_null: bool| Metric {
            name: Some(name.as_str().into()),
            is_null,
            value,
            ..Metric::default()
        };
        let spoiled = [
            spoil(2, None),
            spoil(2, Some(named(Name::RunNonce, None, true))),
            spoil(2, Some(named(Name::RunNonce, Some(Value::Int(3)), false))),
            spoil(2, Some(named(Name::RunNonce, Some(Value::Long(3)), true))),
            spoil(4, None),
            spoil(4, Some(named(Name::Sequence, Some(Value::Int(3)), false))),
            spoil(4, Some(named(Name::Sequence, None, false))),
        ];
        for payload in spoiled {
            assert_eq!(read_birth(&payload), None, "{payload:?}");
        }
    }

    #[test]
    fn a_step_goes_by_alias_and_reads_back() {
        let sent = step(RUN, 7, "reactive-down");
        let payload = data(2000, 12, &sent);
        assert_eq!((payload.timestamp, payload.seq), (Some(2000), Some(12)));
        let expected = [
            (2, Value::Long(RUN)),
            (3, Value::String("reactive-down".into())),
            (4, Value::Long(7)),
        ];
        assert_eq!(payload.metrics.len(), expected.len());
        for (metric, (alias, value)) in payload.metrics.iter().zip(expected) {
            assert_eq!(metric.name, None);
            assert_eq!(metric.alias, Some(alias));
            assert_eq!(metric.datatype, None);
            assert_eq!(metric.value, Some(value));
            assert_eq!(metric.timestamp, Some(2000));
        }
        assert_eq!(read_step(&payload), Some(sent.clone()));
        assert_eq!(read_step(&wire(&payload)), Some(sent));
    }

    #[test]
    fn a_step_may_name_its_metrics_in_any_order() {
        let named = |name: Name, value: Value| Metric {
            name: Some(name.as_str().into()),
            value: Some(value),
            ..Metric::default()
        };
        let payload = Payload {
            metrics: vec![
                named(Name::Sequence, Value::Long(3)),
                named(Name::Command, Value::String("real-up".into())),
                named(Name::RunNonce, Value::Long(RUN)),
            ],
            ..Payload::default()
        };
        assert_eq!(read_step(&payload), Some(step(RUN, 3, "real-up")));
    }

    #[test]
    fn a_step_missing_a_metric_or_with_a_bad_value_cant_be_read() {
        let good = data(1, 1, &step(RUN, 7, "real-up"));
        let spoil = |at: usize, metric: Option<Metric>| {
            let mut payload = good.clone();
            match metric {
                Some(metric) => payload.metrics[at] = metric,
                None => {
                    payload.metrics.remove(at);
                }
            }
            payload
        };
        let long_name = "x".repeat(MAX_COMMAND_BYTES + 1);
        let spoiled = [
            spoil(0, None),
            spoil(1, None),
            spoil(2, None),
            spoil(0, Some(by_alias(2, None))),
            spoil(0, Some(by_alias(2, Some(Value::Int(1))))),
            spoil(1, Some(by_alias(3, None))),
            spoil(1, Some(by_alias(3, Some(Value::String(String::new()))))),
            spoil(1, Some(by_alias(3, Some(Value::String(long_name))))),
            spoil(1, Some(by_alias(3, Some(Value::Long(1))))),
            spoil(2, Some(by_alias(4, None))),
            spoil(2, Some(by_alias(4, Some(Value::Int(7))))),
            // An alias the node doesn't have, in place of the sequence.
            spoil(2, Some(by_alias(9, Some(Value::Long(7))))),
            // A name the node doesn't have, with the sequence's alias.
            spoil(
                2,
                Some(Metric {
                    name: Some("Input/other".into()),
                    alias: Some(4),
                    value: Some(Value::Long(7)),
                    ..Metric::default()
                }),
            ),
        ];
        for payload in spoiled {
            assert_eq!(read_step(&payload), None, "{payload:?}");
        }
        let longest = "x".repeat(MAX_COMMAND_BYTES);
        let payload = spoil(1, Some(by_alias(3, Some(Value::String(longest.clone())))));
        assert_eq!(read_step(&payload), Some(step(RUN, 7, &longest)));
    }

    #[test]
    fn a_metric_whose_name_and_alias_disagree_is_neither() {
        let good = data(1, 1, &step(RUN, 7, "real-up"));
        // The sequence by name, with the run nonce's alias: neither the
        // sequence nor the run nonce, so the step is missing its sequence.
        let mut payload = good.clone();
        payload.metrics[2] = Metric {
            name: Some(Name::Sequence.as_str().into()),
            alias: Name::RunNonce.alias(),
            value: Some(Value::Long(7)),
            ..Metric::default()
        };
        assert_eq!(read_step(&payload), None, "{payload:?}");
        // Ahead of the run nonce, it doesn't pass for the run nonce either.
        payload.metrics.swap(0, 2);
        payload.metrics[2] = by_alias(4, Some(Value::Long(7)));
        assert_eq!(read_step(&payload), None, "{payload:?}");
        // With its own alias, it's the sequence.
        let mut payload = good.clone();
        payload.metrics[2].name = Some(Name::Sequence.as_str().into());
        assert_eq!(read_step(&payload), Some(step(RUN, 7, "real-up")));
        // And the birth: the run nonce named, with the command's alias.
        let node = Birth {
            run_nonce: RUN,
            last_sequence: Some(3),
        };
        let mut payload = birth(1, 0, 0, &node);
        assert_eq!(read_birth(&payload), Some(node));
        let nonce = payload
            .metrics
            .iter_mut()
            .find(|m| m.name.as_deref() == Some(Name::RunNonce.as_str()))
            .unwrap();
        nonce.alias = Name::Command.alias();
        assert_eq!(read_birth(&payload), None);
    }

    #[test]
    fn a_step_is_taken_once_and_a_repeated_sequence_changes_nothing() {
        let mut steps = born(RUN, None);
        assert_eq!(steps.take(&step(RUN, 1, "real-up")), Ok(()));
        assert_eq!(
            steps.take(&step(RUN, 1, "real-up")),
            Err(Ignored::NotNew { last: 1, step: 1 })
        );
        // The same sequence with another command is still a repeat.
        assert_eq!(
            steps.take(&step(RUN, 1, "real-down")),
            Err(Ignored::NotNew { last: 1, step: 1 })
        );
        assert_eq!(steps.take(&step(RUN, 2, "real-up")), Ok(()));
    }

    #[test]
    fn an_older_sequence_changes_nothing_and_gaps_are_fine() {
        let mut steps = born(RUN, None);
        assert_eq!(steps.take(&step(RUN, 5, "real-up")), Ok(()));
        assert_eq!(
            steps.take(&step(RUN, 4, "real-up")),
            Err(Ignored::NotNew { last: 5, step: 4 })
        );
        assert_eq!(
            steps.take(&step(RUN, 0, "real-up")),
            Err(Ignored::NotNew { last: 5, step: 0 })
        );
        assert_eq!(steps.take(&step(RUN, 9, "real-up")), Ok(()));
        assert_eq!(steps.take(&step(RUN, u64::MAX, "real-up")), Ok(()));
        assert_eq!(
            steps.take(&step(RUN, u64::MAX, "real-up")),
            Err(Ignored::NotNew {
                last: u64::MAX,
                step: u64::MAX
            })
        );
    }

    #[test]
    fn nothing_is_taken_before_the_birth_or_after_the_death() {
        let mut steps = Steps::new();
        assert!(!steps.is_born());
        assert_eq!(steps.take(&step(RUN, 1, "real-up")), Err(Ignored::NotBorn));
        steps.birth(
            3,
            &Birth {
                run_nonce: RUN,
                last_sequence: None,
            },
        );
        assert!(steps.is_born());
        assert!(steps.death(3));
        assert!(!steps.is_born());
        assert_eq!(steps.take(&step(RUN, 1, "real-up")), Err(Ignored::NotBorn));
        // A second death changes nothing.
        assert!(!steps.death(3));
    }

    #[test]
    fn a_death_from_an_older_connection_doesnt_end_the_birth() {
        let mut steps = Steps::new();
        let node = Birth {
            run_nonce: RUN,
            last_sequence: None,
        };
        steps.birth(4, &node);
        assert!(!steps.death(3));
        assert!(steps.is_born());
        assert_eq!(steps.take(&step(RUN, 1, "real-up")), Ok(()));
        assert!(steps.death(4));
        assert!(!steps.is_born());
    }

    #[test]
    fn a_step_from_another_run_changes_nothing() {
        let mut steps = born(RUN, None);
        assert_eq!(
            steps.take(&step(RUN + 1, 1, "real-up")),
            Err(Ignored::OtherRun {
                born: RUN,
                step: RUN + 1
            })
        );
        // And it doesn't use up the sequence for the real run.
        assert_eq!(steps.take(&step(RUN, 1, "real-up")), Ok(()));
    }

    #[test]
    fn a_rebirth_of_the_same_run_keeps_the_last_sequence() {
        let mut steps = born(RUN, None);
        assert_eq!(steps.take(&step(RUN, 6, "real-up")), Ok(()));
        assert!(steps.death(0));
        // The node says it sent only up to 2 (it's wrong, or a duplicate
        // birth): the host keeps its own 6.
        steps.birth(
            1,
            &Birth {
                run_nonce: RUN,
                last_sequence: Some(2),
            },
        );
        assert_eq!(
            steps.take(&step(RUN, 6, "real-up")),
            Err(Ignored::NotNew { last: 6, step: 6 })
        );
        assert_eq!(steps.take(&step(RUN, 7, "real-up")), Ok(()));
    }

    #[test]
    fn the_birth_says_which_steps_are_already_old() {
        // A host that restarted knows nothing of the run, so the birth's
        // last sequence is where it starts.
        let mut steps = born(RUN, Some(5));
        assert_eq!(
            steps.take(&step(RUN, 5, "real-up")),
            Err(Ignored::NotNew { last: 5, step: 5 })
        );
        assert_eq!(steps.take(&step(RUN, 6, "real-up")), Ok(()));
        // A rebirth of the same run that says more were sent raises it.
        steps.birth(
            1,
            &Birth {
                run_nonce: RUN,
                last_sequence: Some(10),
            },
        );
        assert_eq!(
            steps.take(&step(RUN, 8, "real-up")),
            Err(Ignored::NotNew { last: 10, step: 8 })
        );
        assert_eq!(steps.take(&step(RUN, 11, "real-up")), Ok(()));
    }

    #[test]
    fn a_new_run_starts_its_sequence_afresh() {
        let mut steps = born(RUN, None);
        assert_eq!(steps.take(&step(RUN, 30, "real-up")), Ok(()));
        steps.birth(
            1,
            &Birth {
                run_nonce: RUN + 1,
                last_sequence: None,
            },
        );
        assert_eq!(steps.take(&step(RUN + 1, 1, "real-up")), Ok(()));
        assert_eq!(
            steps.take(&step(RUN, 31, "real-up")),
            Err(Ignored::OtherRun {
                born: RUN + 1,
                step: RUN
            })
        );
    }

    #[test]
    fn ignored_steps_say_why() {
        assert_eq!(
            Ignored::NotBorn.to_string(),
            "a step from a node that isn't born"
        );
        assert_eq!(
            Ignored::OtherRun { born: 1, step: 2 }.to_string(),
            "a step from run 0x0000000000000002, but the node was born as run 0x0000000000000001"
        );
        assert_eq!(
            Ignored::NotNew { last: 6, step: 4 }.to_string(),
            "step 4 is not above the last one taken, 6"
        );
    }
}
