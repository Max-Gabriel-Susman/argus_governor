//! The primary host's side of the site's session rules, with no I/O: what
//! the host makes of each NBIRTH, NDATA and NDEATH it hears from the sites in
//! its group. The stand-in host's Sparkplug mode hands it every message and
//! acts on what it says.
//!
//! | The node | Heard | Says | Then |
//! | --- | --- | --- | --- |
//! | any | an NBIRTH with a bdSeq, a seq and a boot nonce | `Birth` | born, the next seq one above the NBIRTH's |
//! | born | an NDATA with the next seq | `Data`, if it holds a record | born, the next seq one up |
//! | born | an NDATA with another seq | `Rebirth` (out of order) | not born, a rebirth asked for |
//! | not born, nothing asked | an NDATA | `Rebirth` (not born) | not born, a rebirth asked for |
//! | not born, a rebirth asked for under 5 s ago | an NDATA | ignored | unchanged |
//! | not born, a rebirth asked for 5 s ago or more | an NDATA | `Rebirth` (not born) | not born, a rebirth asked for again |
//! | born | an NDEATH with the NBIRTH's bdSeq | `Death` | not born |
//! | any | an NDEATH with another bdSeq, or none | ignored | unchanged |
//!
//! The rules behind it, from Sparkplug 3.0, with the conformance points they
//! match:
//!
//! - An NBIRTH's seq may be any value from 0 to 255. The specification says
//!   both that it is 0 (tck-id-topics-nbirth-seq-num) and that it is
//!   anything from 0 to 255 (tck-id-payloads-nbirth-seq,
//!   tck-id-message-flow-edge-node-birth-publish-nbirth-payload-seq); the
//!   host takes the wider reading, and the site always sends 0.
//! - Each NDATA after the NBIRTH is one more, wrapping after 255
//!   (tck-id-payloads-sequence-num-incrementing,
//!   tck-id-payloads-ndata-seq-inc). A message out of that order means
//!   something went missing, and the host asks the node for a new NBIRTH
//!   (`Node Control/Rebirth`, written true in an NCMD:
//!   tck-id-operational-behavior-data-commands-ncmd-rebirth-verb, -name and
//!   -value) rather than carry on with a gap. It asks at once: waiting for a
//!   late message first is only a SHOULD, with a timeout the host may set
//!   (tck-id-operational-behavior-host-reordering-param), and
//!   tck-id-operational-behavior-host-reordering-rebirth applies only when
//!   one is set. The node's unacknowledged records come again after that
//!   birth, so nothing is lost by dropping the message that showed the gap.
//! - An NDATA from a node that isn't born (one born before the host was
//!   listening, say) also gets a rebirth request. Then no other is asked for
//!   for [`REBIRTH_RETRY_MS`], so a node that keeps sending isn't answered
//!   with a request per message; after that, the next NDATA asks again. The
//!   host sends its NCMDs at QoS 0, as Sparkplug says
//!   (tck-id-payloads-ncmd-qos), so a request can be lost, and asking only
//!   once would leave the node unborn for good. The time comes from the
//!   caller ([`Nodes::heard_at`]); [`Nodes::heard`] never asks twice.
//! - An NDEATH ends the birth with the same bdSeq, and only that one
//!   (tck-id-topics-ndeath-payload, tck-id-payloads-ndeath-bdseq): a will
//!   from an older connection, published late, leaves the newer birth alone.
//! - An NBIRTH replaces whatever the host knew of the node, whether it's a
//!   rebirth on the same connection or a birth on a new one.
//!
//! The decoder adapter's node, if the host is given its name
//! ([`Nodes::with_input`]), follows the same rules for its births, seqs,
//! deaths and rebirth requests, but its messages mean something else: its
//! NBIRTH is read with [`input::read_birth`] and says `InputBirth`, and each
//! NDATA in order is read with [`input::read_step`] and handed to
//! [`input::Steps`], which takes each step once. A step taken says `Step`;
//! one refused (a repeated or older sequence, or another run's) is ignored.
//! An NDATA out of order asks for a rebirth and its step is dropped, never
//! taken late: the step after a gap is still new, but a step that arrives
//! late is worse than one that never arrives, and the adapter's next birth
//! says how far it got.
//!
//! | The adapter's node | Heard | Says | Then |
//! | --- | --- | --- | --- |
//! | any | an NBIRTH with a bdSeq, a seq and a run nonce | `InputBirth` | born, `Steps` told of the run |
//! | born | an NDATA with the next seq, holding a step `Steps` takes | `Step` | born, the step's sequence the last taken |
//! | born | an NDATA with the next seq, holding a step `Steps` refuses | ignored (`StepRefused`) | born, the next seq one up |
//! | born | an NDATA with another seq | `Rebirth` (out of order) | not born, a rebirth asked for, the step dropped |
//!
//! Its other rows are the table's above.

use std::collections::HashMap;

use governor_uplink::Health;

use crate::codec::{DecodeError, Payload};
use crate::input;
use crate::metrics::{self, Birth, Telemetry};
use crate::topic::{Id, Kind, Topic};

/// How long the host waits after asking a node for a new NBIRTH before it
/// asks again, if the node's messages still come unborn.
pub const REBIRTH_RETRY_MS: u64 = 5_000;

/// What the host made of one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Heard {
    /// The node is born: the host leases it from here on.
    Birth { node: Id, bd_seq: u8, birth: Birth },
    /// A telemetry record, in order.
    Data { node: Id, record: Telemetry },
    /// The node's health now, in order. Not a record: nothing to store or
    /// acknowledge.
    Health { node: Id, health: Health },
    /// The node is dead: no more leases until it's born again.
    Death { node: Id, bd_seq: u8 },
    /// The host should ask the node for a new NBIRTH.
    Rebirth { node: Id, why: Lost },
    /// The decoder adapter's node is born, as this run.
    InputBirth {
        node: Id,
        bd_seq: u8,
        birth: input::Birth,
    },
    /// A step from the decoder adapter's node, new, in order and from the
    /// run it was born as: the host steps its setpoints, once.
    Step { node: Id, step: input::Step },
    /// Nothing to act on.
    Ignored(Ignored),
}

/// Why the host lost track of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lost {
    /// An NDATA from a node that isn't born.
    NotBorn,
    /// An NDATA whose seq isn't the one after the last message's.
    OutOfOrder { expected: u8, got: u8 },
}

/// Why a message was ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// Not a node message of this group that the host reads: an NCMD, a
    /// STATE, another group's, or not Sparkplug at all.
    Topic(String),
    Payload(DecodeError),
    /// An NBIRTH without a bdSeq, a seq from 0 to 255, or a boot nonce.
    BadBirth(Id),
    /// An NDATA without a seq from 0 to 255.
    NoSeq(Id),
    /// An NDATA in order that isn't a telemetry record. Its seq still counts.
    NotARecord(Id),
    /// An NDATA in order from the adapter's node that isn't a step. Its seq
    /// still counts.
    NotAStep(Id),
    /// A step in order from the adapter's node that [`input::Steps`]
    /// refused: a repeated or older sequence, or another run's.
    StepRefused {
        node: Id,
        step: input::Step,
        why: input::Ignored,
    },
    /// An NDATA from a node that isn't born, after a rebirth was asked for.
    StillNotBorn(Id),
    /// An NDEATH that doesn't end the node's birth: `born` is the bdSeq of
    /// the birth, if the node is born.
    StaleDeath {
        node: Id,
        bd_seq: Option<u8>,
        born: Option<u8>,
    },
}

/// A born node: the bdSeq of its birth, and the seq its next NDATA must have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Born {
    bd_seq: u8,
    next_seq: u8,
}

/// What the host knows of the nodes in its group.
#[derive(Clone, Debug)]
pub struct Nodes {
    group: Id,
    born: HashMap<Id, Born>,
    /// Nodes that aren't born and have been asked for a new NBIRTH, with
    /// when they were last asked.
    asked: HashMap<Id, u64>,
    /// The decoder adapter's node, if the host takes its steps, and what it
    /// has taken from it.
    input: Option<(Id, input::Steps)>,
}

/// A seq from a payload, if it's there and fits Sparkplug's 0 to 255.
fn seq(payload: &Payload) -> Option<u8> {
    payload.seq.and_then(|seq| u8::try_from(seq).ok())
}

impl Nodes {
    pub fn new(group: Id) -> Self {
        Self {
            group,
            born: HashMap::new(),
            asked: HashMap::new(),
            input: None,
        }
    }

    /// The same, taking steps from the decoder adapter's node, `input`.
    pub fn with_input(group: Id, input: Id) -> Self {
        Self {
            input: Some((input, input::Steps::new())),
            ..Self::new(group)
        }
    }

    /// The adapter's steps, if `node` is the adapter's node.
    fn steps(&mut self, node: &Id) -> Option<&mut input::Steps> {
        match &mut self.input {
            Some((input, steps)) if input == node => Some(steps),
            _ => None,
        }
    }

    /// The topics the host subscribes to: its group's NBIRTH, NDATA and
    /// NDEATH, from every node.
    pub fn subscriptions(&self) -> [String; 3] {
        [Kind::NBirth, Kind::NData, Kind::NDeath].map(|kind| {
            format!(
                "{}/{}/{}/+",
                crate::topic::NAMESPACE,
                self.group,
                kind.as_str()
            )
        })
    }

    pub fn is_born(&self, node: &Id) -> bool {
        self.born.contains_key(node)
    }

    /// Forgets every node, for a new connection to the broker: the host
    /// learns of each again from its next NBIRTH. The adapter's steps keep
    /// the last sequence taken, so a step from before can't be taken again.
    /// The stand-in host doesn't use it: it makes a new `Nodes` for each
    /// connection, and leans on the adapter's NBIRTH, which says the last
    /// step sent, to keep old steps out.
    pub fn forget(&mut self) {
        if let Some((input, steps)) = &mut self.input
            && let Some(born) = self.born.get(input)
        {
            steps.death(born.bd_seq);
        }
        self.born.clear();
        self.asked.clear();
    }

    /// Reads one message the broker delivered, with no clock: a node that
    /// isn't born is asked for a new NBIRTH once, and never again until
    /// it's born. [`Nodes::heard_at`] asks again.
    pub fn heard(&mut self, topic: &str, payload: &[u8]) -> Heard {
        self.heard_at(0, topic, payload)
    }

    /// Reads one message the broker delivered at `now_ms`, on any clock
    /// that only goes forward: a node still unborn [`REBIRTH_RETRY_MS`]
    /// after it was asked for a new NBIRTH is asked again.
    pub fn heard_at(&mut self, now_ms: u64, topic: &str, payload: &[u8]) -> Heard {
        let (kind, node) = match Topic::parse(topic) {
            Some(Topic::Node {
                group,
                kind: kind @ (Kind::NBirth | Kind::NData | Kind::NDeath),
                edge_node,
            }) if group == self.group => (kind, edge_node),
            _ => return Heard::Ignored(Ignored::Topic(topic.to_owned())),
        };
        let payload = match Payload::decode(payload) {
            Ok(payload) => payload,
            Err(e) => return Heard::Ignored(Ignored::Payload(e)),
        };
        match kind {
            Kind::NBirth => self.birth(node, &payload),
            Kind::NData => self.data(now_ms, node, &payload),
            _ => self.death(node, &payload),
        }
    }

    fn birth(&mut self, node: Id, payload: &Payload) -> Heard {
        let (Some(bd_seq), Some(seq)) = (metrics::read_bd_seq(payload), seq(payload)) else {
            return Heard::Ignored(Ignored::BadBirth(node));
        };
        let heard = if let Some(steps) = self.steps(&node) {
            let Some(birth) = input::read_birth(payload) else {
                return Heard::Ignored(Ignored::BadBirth(node));
            };
            steps.birth(bd_seq, &birth);
            Heard::InputBirth {
                node: node.clone(),
                bd_seq,
                birth,
            }
        } else {
            let Some(birth) = metrics::read_birth(payload) else {
                return Heard::Ignored(Ignored::BadBirth(node));
            };
            Heard::Birth {
                node: node.clone(),
                bd_seq,
                birth,
            }
        };
        self.asked.remove(&node);
        self.born.insert(
            node,
            Born {
                bd_seq,
                next_seq: seq.wrapping_add(1),
            },
        );
        heard
    }

    fn data(&mut self, now_ms: u64, node: Id, payload: &Payload) -> Heard {
        let Some(got) = seq(payload) else {
            return Heard::Ignored(Ignored::NoSeq(node));
        };
        let Some(born) = self.born.get_mut(&node) else {
            let due = match self.asked.get(&node) {
                None => true,
                Some(&asked) => now_ms.saturating_sub(asked) >= REBIRTH_RETRY_MS,
            };
            if due {
                self.asked.insert(node.clone(), now_ms);
                return Heard::Rebirth {
                    node,
                    why: Lost::NotBorn,
                };
            }
            return Heard::Ignored(Ignored::StillNotBorn(node));
        };
        if got != born.next_seq {
            let Born {
                bd_seq,
                next_seq: expected,
            } = *born;
            self.born.remove(&node);
            self.asked.insert(node.clone(), now_ms);
            // The adapter's birth ends with it, so its step isn't taken.
            if let Some(steps) = self.steps(&node) {
                steps.death(bd_seq);
            }
            return Heard::Rebirth {
                node,
                why: Lost::OutOfOrder { expected, got },
            };
        }
        born.next_seq = got.wrapping_add(1);
        if let Some(steps) = self.steps(&node) {
            let Some(step) = input::read_step(payload) else {
                return Heard::Ignored(Ignored::NotAStep(node));
            };
            return match steps.take(&step) {
                Ok(()) => Heard::Step { node, step },
                Err(why) => Heard::Ignored(Ignored::StepRefused { node, step, why }),
            };
        }
        if let Some(record) = metrics::read_data(payload) {
            return Heard::Data { node, record };
        }
        match metrics::read_health(payload) {
            Some(health) => Heard::Health { node, health },
            None => Heard::Ignored(Ignored::NotARecord(node)),
        }
    }

    fn death(&mut self, node: Id, payload: &Payload) -> Heard {
        let bd_seq = metrics::read_bd_seq(payload);
        let born = self.born.get(&node).map(|b| b.bd_seq);
        match (bd_seq, born) {
            (Some(bd_seq), Some(born)) if bd_seq == born => {
                self.born.remove(&node);
                if let Some(steps) = self.steps(&node) {
                    steps.death(bd_seq);
                }
                Heard::Death { node, bd_seq }
            }
            _ => Heard::Ignored(Ignored::StaleDeath { node, bd_seq, born }),
        }
    }
}

#[cfg(test)]
mod tests {
    use governor_uplink::Sample;

    use super::*;

    const NOW: u64 = 1_764_500_000_000;

    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }

    fn nodes() -> Nodes {
        Nodes::new(id("bench"))
    }

    fn topic(kind: &str, node: &str) -> String {
        format!("spBv1.0/bench/{kind}/{node}")
    }

    const SITE: Birth = Birth {
        boot_nonce: 77,
        last_lease_sequence: Some(4),
        acked: None,
        stream: 3,
    };

    fn birth(bd_seq: u8, seq: u8) -> Vec<u8> {
        metrics::birth(NOW, bd_seq, seq, &SITE).encode()
    }

    fn record(sequence: u64) -> Telemetry {
        Telemetry {
            stream: 9,
            sequence,
            historical: false,
            lost: 0,
            sample: Sample {
                time_ms: NOW,
                output_w: 3000,
                output_var: -1500,
                soc_permille: 500,
                lease_w: Some(3000),
                lease_var: Some(-1500),
            },
        }
    }

    fn data(seq: u8, sequence: u64) -> Vec<u8> {
        metrics::data(NOW, seq, &record(sequence)).encode()
    }

    fn death(bd_seq: u8) -> Vec<u8> {
        metrics::death(bd_seq).encode()
    }

    fn born(nodes: &mut Nodes, node: &str, bd_seq: u8, seq: u8) {
        let heard = nodes.heard(&topic("NBIRTH", node), &birth(bd_seq, seq));
        assert_eq!(
            heard,
            Heard::Birth {
                node: id(node),
                bd_seq,
                birth: SITE
            }
        );
    }

    #[test]
    fn the_host_subscribes_to_its_groups_births_data_and_deaths() {
        assert_eq!(
            nodes().subscriptions(),
            [
                "spBv1.0/bench/NBIRTH/+",
                "spBv1.0/bench/NDATA/+",
                "spBv1.0/bench/NDEATH/+"
            ]
        );
    }

    #[test]
    fn a_birth_with_any_seq_is_followed_by_data_one_more_each_time() {
        for first in [0, 7, 255] {
            let mut nodes = nodes();
            born(&mut nodes, "bench-1", 3, first);
            assert!(nodes.is_born(&id("bench-1")));
            let mut seq = first;
            for sequence in 1..=300 {
                seq = seq.wrapping_add(1);
                let heard = nodes.heard(&topic("NDATA", "bench-1"), &data(seq, sequence));
                assert_eq!(
                    heard,
                    Heard::Data {
                        node: id("bench-1"),
                        record: record(sequence)
                    },
                    "first seq {first}, sequence {sequence}"
                );
            }
        }
    }

    #[test]
    fn data_out_of_order_asks_for_a_rebirth_once() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 0, 0);
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(1, 1)),
            Heard::Data { .. }
        ));
        // seq 2 went missing.
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(3, 3)),
            Heard::Rebirth {
                node: id("bench-1"),
                why: Lost::OutOfOrder {
                    expected: 2,
                    got: 3
                }
            }
        );
        assert!(!nodes.is_born(&id("bench-1")));
        // What follows is ignored until the new birth, without asking again,
        // even the seq that would have been next.
        for seq in [4, 2, 5] {
            assert_eq!(
                nodes.heard(&topic("NDATA", "bench-1"), &data(seq, 9)),
                Heard::Ignored(Ignored::StillNotBorn(id("bench-1")))
            );
        }
        born(&mut nodes, "bench-1", 0, 0);
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(1, 2)),
            Heard::Data { .. }
        ));
    }

    #[test]
    fn a_node_born_again_is_asked_again_the_next_time_it_loses_track() {
        let mut nodes = nodes();
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(5, 1)),
            Heard::Rebirth { .. }
        ));
        born(&mut nodes, "bench-1", 0, 0);
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(9, 2)),
            Heard::Rebirth {
                why: Lost::OutOfOrder { .. },
                ..
            }
        ));
        born(&mut nodes, "bench-1", 1, 0);
        nodes.heard(&topic("NDEATH", "bench-1"), &death(1));
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(1, 3)),
            Heard::Rebirth {
                node: id("bench-1"),
                why: Lost::NotBorn
            }
        );
    }

    #[test]
    fn a_repeated_seq_is_out_of_order_too() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 0, 10);
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(11, 1)),
            Heard::Data { .. }
        ));
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(11, 1)),
            Heard::Rebirth {
                why: Lost::OutOfOrder {
                    expected: 12,
                    got: 11
                },
                ..
            }
        ));
    }

    #[test]
    fn data_from_a_node_that_isnt_born_asks_for_a_rebirth_once() {
        let mut nodes = nodes();
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(5, 1)),
            Heard::Rebirth {
                node: id("bench-1"),
                why: Lost::NotBorn
            }
        );
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(6, 2)),
            Heard::Ignored(Ignored::StillNotBorn(id("bench-1")))
        );
        // Another node is asked on its own account.
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-2"), &data(6, 2)),
            Heard::Rebirth { .. }
        ));
    }

    #[test]
    fn a_node_still_unborn_is_asked_again_once_the_retry_time_has_passed() {
        const RETRY: u64 = REBIRTH_RETRY_MS;
        let ndata = topic("NDATA", "bench-1");
        // Whether an NDATA with `seq` at `now_ms` brings a rebirth request.
        let asks = |nodes: &mut Nodes, now_ms: u64, seq: u8| {
            let heard = nodes.heard_at(now_ms, &ndata, &data(seq, u64::from(seq)));
            matches!(heard, Heard::Rebirth { .. })
        };
        let mut nodes = nodes();
        assert!(asks(&mut nodes, 1_000, 5));
        assert!(!asks(&mut nodes, 1_000 + RETRY - 1, 6));
        // The request may have been lost: ask again, then wait as long again.
        assert!(asks(&mut nodes, 1_000 + RETRY, 7));
        assert!(!asks(&mut nodes, 1_000 + RETRY + 1, 8));
        assert!(asks(&mut nodes, 1_000 + 2 * RETRY, 9));
        // A node out of order is timed from when it was asked, too.
        let mut nodes = self::nodes();
        born(&mut nodes, "bench-1", 0, 0);
        assert!(asks(&mut nodes, 1_000, 9));
        assert!(!asks(&mut nodes, 2_000, 10));
        assert!(asks(&mut nodes, 1_000 + RETRY, 11));
    }

    #[test]
    fn a_death_ends_only_the_birth_with_its_bdseq() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 4, 0);
        // The will of the connection before: late, and ignored.
        assert_eq!(
            nodes.heard(&topic("NDEATH", "bench-1"), &death(3)),
            Heard::Ignored(Ignored::StaleDeath {
                node: id("bench-1"),
                bd_seq: Some(3),
                born: Some(4)
            })
        );
        assert!(nodes.is_born(&id("bench-1")));
        assert_eq!(
            nodes.heard(&topic("NDEATH", "bench-1"), &death(4)),
            Heard::Death {
                node: id("bench-1"),
                bd_seq: 4
            }
        );
        assert!(!nodes.is_born(&id("bench-1")));
        // A second one finds nothing to end.
        assert_eq!(
            nodes.heard(&topic("NDEATH", "bench-1"), &death(4)),
            Heard::Ignored(Ignored::StaleDeath {
                node: id("bench-1"),
                bd_seq: Some(4),
                born: None
            })
        );
        // A death without a bdSeq ends nothing.
        born(&mut nodes, "bench-1", 5, 0);
        let empty = Payload::default().encode();
        assert!(matches!(
            nodes.heard(&topic("NDEATH", "bench-1"), &empty),
            Heard::Ignored(Ignored::StaleDeath { bd_seq: None, .. })
        ));
        assert!(nodes.is_born(&id("bench-1")));
    }

    #[test]
    fn a_new_birth_replaces_the_old_one() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 1, 0);
        nodes.heard(&topic("NDATA", "bench-1"), &data(1, 1));
        // A rebirth: seq starts again from the new NBIRTH's.
        born(&mut nodes, "bench-1", 1, 200);
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(201, 2)),
            Heard::Data { .. }
        ));
        // A new connection: its death ends it, the old one's doesn't.
        born(&mut nodes, "bench-1", 2, 0);
        assert!(matches!(
            nodes.heard(&topic("NDEATH", "bench-1"), &death(1)),
            Heard::Ignored(Ignored::StaleDeath { .. })
        ));
        assert!(matches!(
            nodes.heard(&topic("NDEATH", "bench-1"), &death(2)),
            Heard::Death { .. }
        ));
    }

    #[test]
    fn nodes_are_tracked_apart() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 0, 0);
        born(&mut nodes, "bench-2", 0, 100);
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-2"), &data(101, 1)),
            Heard::Data { .. }
        ));
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(1, 1)),
            Heard::Data { .. }
        ));
        nodes.heard(&topic("NDEATH", "bench-2"), &death(0));
        assert!(nodes.is_born(&id("bench-1")));
        assert!(!nodes.is_born(&id("bench-2")));
    }

    #[test]
    fn a_birth_missing_its_bdseq_seq_or_nonce_is_ignored() {
        let good = metrics::birth(NOW, 0, 0, &SITE);
        let mut no_seq = good.clone();
        no_seq.seq = None;
        let mut big_seq = good.clone();
        big_seq.seq = Some(256);
        let mut no_bd_seq = good.clone();
        no_bd_seq
            .metrics
            .retain(|m| m.name.as_deref() != Some("bdSeq"));
        let mut no_nonce = good.clone();
        no_nonce
            .metrics
            .retain(|m| m.name.as_deref() != Some("Site/boot_nonce"));
        for bad in [no_seq, big_seq, no_bd_seq, no_nonce] {
            let mut nodes = nodes();
            assert_eq!(
                nodes.heard(&topic("NBIRTH", "bench-1"), &bad.encode()),
                Heard::Ignored(Ignored::BadBirth(id("bench-1"))),
                "{bad:?}"
            );
            assert!(!nodes.is_born(&id("bench-1")));
        }
    }

    #[test]
    fn health_in_order_is_heard_as_health_and_counts_its_seq() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 0, 0);
        let health = governor_uplink::Health {
            time_ms: NOW,
            lease: governor_uplink::LeaseState::Lapsed,
            since_renewal_ms: Some(7000),
            backlog: 12,
            oldest_unacked_ms: Some(9000),
            replay_per_s: 0,
            thinning: 1,
            plc: None,
        };
        assert_eq!(
            nodes.heard(
                &topic("NDATA", "bench-1"),
                &metrics::health(NOW, 1, &health).encode()
            ),
            Heard::Health {
                node: id("bench-1"),
                health
            }
        );
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(2, 2)),
            Heard::Data { .. }
        ));
        // Out of order, it's a lost message like any NDATA.
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "bench-1"),
                &metrics::health(NOW, 9, &health).encode()
            ),
            Heard::Rebirth { .. }
        ));
    }

    #[test]
    fn data_in_order_that_isnt_a_record_still_counts_its_seq() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 0, 0);
        let mut not_a_record = metrics::data(NOW, 1, &record(1));
        not_a_record.metrics.pop();
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &not_a_record.encode()),
            Heard::Ignored(Ignored::NotARecord(id("bench-1")))
        );
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(2, 2)),
            Heard::Data { .. }
        ));
        let mut no_seq = metrics::data(NOW, 3, &record(3));
        no_seq.seq = None;
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &no_seq.encode()),
            Heard::Ignored(Ignored::NoSeq(id("bench-1")))
        );
    }

    #[test]
    fn other_topics_and_bad_payloads_are_ignored() {
        let mut nodes = nodes();
        for other in [
            "spBv1.0/bench/NCMD/bench-1",
            "spBv1.0/STATE/host",
            "spBv1.0/other/NBIRTH/bench-1",
            "elsewhere",
        ] {
            assert_eq!(
                nodes.heard(other, &birth(0, 0)),
                Heard::Ignored(Ignored::Topic(other.into()))
            );
        }
        assert!(matches!(
            nodes.heard(&topic("NBIRTH", "bench-1"), &[0x0a, 0x05]),
            Heard::Ignored(Ignored::Payload(_))
        ));
        assert!(!nodes.is_born(&id("bench-1")));
    }

    // ---- The decoder adapter's node ----

    const RUN: u64 = 0x0012_3456_789A_BCDE;

    fn with_input() -> Nodes {
        Nodes::with_input(id("bench"), id("argus-input"))
    }

    fn input_birth(bd_seq: u8, seq: u8, last_sequence: Option<u64>) -> Vec<u8> {
        let node = input::Birth {
            run_nonce: RUN,
            last_sequence,
        };
        input::birth(NOW, bd_seq, seq, &node).encode()
    }

    fn step(sequence: u64, command: &str) -> input::Step {
        input::Step {
            run_nonce: RUN,
            sequence,
            command: command.into(),
        }
    }

    fn step_data(seq: u8, step: &input::Step) -> Vec<u8> {
        input::data(NOW, seq, step).encode()
    }

    fn input_born(nodes: &mut Nodes, bd_seq: u8, seq: u8, last_sequence: Option<u64>) {
        assert_eq!(
            nodes.heard(
                &topic("NBIRTH", "argus-input"),
                &input_birth(bd_seq, seq, last_sequence)
            ),
            Heard::InputBirth {
                node: id("argus-input"),
                bd_seq,
                birth: input::Birth {
                    run_nonce: RUN,
                    last_sequence
                }
            }
        );
    }

    #[test]
    fn the_adapters_steps_are_taken_once_each_in_order() {
        let mut nodes = with_input();
        input_born(&mut nodes, 0, 0, None);
        assert!(nodes.is_born(&id("argus-input")));
        let first = step(1, "real-up");
        assert_eq!(
            nodes.heard(&topic("NDATA", "argus-input"), &step_data(1, &first)),
            Heard::Step {
                node: id("argus-input"),
                step: first.clone()
            }
        );
        // The same step again, under the next seq: in order, but not new.
        assert_eq!(
            nodes.heard(&topic("NDATA", "argus-input"), &step_data(2, &first)),
            Heard::Ignored(Ignored::StepRefused {
                node: id("argus-input"),
                step: first,
                why: input::Ignored::NotNew { last: 1, step: 1 }
            })
        );
        // The refused one still counted its seq: 3 is next, and is taken.
        let second = step(2, "reactive-down");
        assert_eq!(
            nodes.heard(&topic("NDATA", "argus-input"), &step_data(3, &second)),
            Heard::Step {
                node: id("argus-input"),
                step: second
            }
        );
    }

    #[test]
    fn a_step_from_another_run_is_refused() {
        let mut nodes = with_input();
        input_born(&mut nodes, 0, 0, None);
        let other = input::Step {
            run_nonce: RUN + 1,
            ..step(1, "real-up")
        };
        assert!(matches!(
            nodes.heard(&topic("NDATA", "argus-input"), &step_data(1, &other)),
            Heard::Ignored(Ignored::StepRefused {
                why: input::Ignored::OtherRun { .. },
                ..
            })
        ));
    }

    #[test]
    fn a_step_out_of_order_is_dropped_and_a_rebirth_asked_for() {
        let mut nodes = with_input();
        input_born(&mut nodes, 2, 0, None);
        // seq 1 went missing: the step in seq 2 is new, but dropped.
        assert_eq!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(2, &step(2, "real-up"))
            ),
            Heard::Rebirth {
                node: id("argus-input"),
                why: Lost::OutOfOrder {
                    expected: 1,
                    got: 2
                }
            }
        );
        assert!(!nodes.is_born(&id("argus-input")));
        // Nothing is taken until the new birth, without asking again.
        assert_eq!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(3, &step(3, "real-up"))
            ),
            Heard::Ignored(Ignored::StillNotBorn(id("argus-input")))
        );
        // The birth says step 3 was sent: it and everything before it are old.
        input_born(&mut nodes, 2, 0, Some(3));
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(1, &step(3, "real-up"))
            ),
            Heard::Ignored(Ignored::StepRefused {
                why: input::Ignored::NotNew { last: 3, step: 3 },
                ..
            })
        ));
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(2, &step(4, "real-up"))
            ),
            Heard::Step { .. }
        ));
    }

    #[test]
    fn an_adapter_not_born_is_asked_for_a_rebirth_once() {
        let mut nodes = with_input();
        let data = step_data(5, &step(1, "real-up"));
        assert_eq!(
            nodes.heard(&topic("NDATA", "argus-input"), &data),
            Heard::Rebirth {
                node: id("argus-input"),
                why: Lost::NotBorn
            }
        );
        assert_eq!(
            nodes.heard(&topic("NDATA", "argus-input"), &data),
            Heard::Ignored(Ignored::StillNotBorn(id("argus-input")))
        );
    }

    #[test]
    fn the_adapters_death_ends_its_birth_and_its_steps() {
        let mut nodes = with_input();
        input_born(&mut nodes, 4, 0, None);
        // An older connection's will changes nothing.
        assert!(matches!(
            nodes.heard(&topic("NDEATH", "argus-input"), &death(3)),
            Heard::Ignored(Ignored::StaleDeath { .. })
        ));
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(1, &step(1, "real-up"))
            ),
            Heard::Step { .. }
        ));
        assert_eq!(
            nodes.heard(&topic("NDEATH", "argus-input"), &death(4)),
            Heard::Death {
                node: id("argus-input"),
                bd_seq: 4
            }
        );
        assert!(!nodes.is_born(&id("argus-input")));
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(2, &step(2, "real-up"))
            ),
            Heard::Rebirth {
                why: Lost::NotBorn,
                ..
            }
        ));
    }

    #[test]
    fn the_adapters_birth_and_data_must_be_its_own() {
        let mut nodes = with_input();
        // A site's NBIRTH under the adapter's name has no run nonce.
        assert_eq!(
            nodes.heard(&topic("NBIRTH", "argus-input"), &birth(0, 0)),
            Heard::Ignored(Ignored::BadBirth(id("argus-input")))
        );
        assert!(!nodes.is_born(&id("argus-input")));
        input_born(&mut nodes, 0, 0, None);
        // A telemetry record in order isn't a step, and its seq still counts.
        assert_eq!(
            nodes.heard(&topic("NDATA", "argus-input"), &data(1, 1)),
            Heard::Ignored(Ignored::NotAStep(id("argus-input")))
        );
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(2, &step(1, "real-up"))
            ),
            Heard::Step { .. }
        ));
        // And the adapter's NBIRTH under a site's name isn't a site's.
        assert_eq!(
            nodes.heard(&topic("NBIRTH", "bench-1"), &input_birth(0, 0, None)),
            Heard::Ignored(Ignored::BadBirth(id("bench-1")))
        );
    }

    #[test]
    fn without_the_adapters_name_its_node_is_read_as_a_site() {
        let mut nodes = nodes();
        assert_eq!(
            nodes.heard(&topic("NBIRTH", "argus-input"), &input_birth(0, 0, None)),
            Heard::Ignored(Ignored::BadBirth(id("argus-input")))
        );
    }

    #[test]
    fn sites_beside_the_adapter_are_read_as_before() {
        let mut nodes = with_input();
        input_born(&mut nodes, 0, 0, None);
        born(&mut nodes, "bench-1", 0, 0);
        assert_eq!(
            nodes.heard(&topic("NDATA", "bench-1"), &data(1, 1)),
            Heard::Data {
                node: id("bench-1"),
                record: record(1)
            }
        );
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(1, &step(1, "real-up"))
            ),
            Heard::Step { .. }
        ));
        nodes.heard(&topic("NDEATH", "bench-1"), &death(0));
        assert!(nodes.is_born(&id("argus-input")));
    }

    #[test]
    fn forgetting_the_nodes_keeps_the_adapters_last_step() {
        let mut nodes = with_input();
        input_born(&mut nodes, 0, 0, None);
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(1, &step(5, "real-up"))
            ),
            Heard::Step { .. }
        ));
        nodes.forget();
        assert!(!nodes.is_born(&id("argus-input")));
        // Born again on the new connection, saying (wrongly) nothing was
        // sent: step 5 is still old.
        input_born(&mut nodes, 1, 0, None);
        assert!(matches!(
            nodes.heard(
                &topic("NDATA", "argus-input"),
                &step_data(1, &step(5, "real-up"))
            ),
            Heard::Ignored(Ignored::StepRefused {
                why: input::Ignored::NotNew { last: 5, step: 5 },
                ..
            })
        ));
    }

    #[test]
    fn forgetting_the_nodes_needs_a_new_birth_from_each() {
        let mut nodes = nodes();
        born(&mut nodes, "bench-1", 0, 0);
        nodes.heard(&topic("NDATA", "bench-2"), &data(1, 1));
        nodes.forget();
        assert!(!nodes.is_born(&id("bench-1")));
        // bench-2 may be asked again, on the new connection.
        assert!(matches!(
            nodes.heard(&topic("NDATA", "bench-2"), &data(2, 2)),
            Heard::Rebirth { .. }
        ));
    }
}
