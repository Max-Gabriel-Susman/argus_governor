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
//! | not born, a rebirth asked for | an NDATA | ignored | unchanged |
//! | born | an NDEATH with the NBIRTH's bdSeq | `Death` | not born |
//! | any | an NDEATH with another bdSeq, or none | ignored | unchanged |
//!
//! The rules behind it, from Sparkplug 3.0:
//!
//! - An NBIRTH's seq may be any value from 0 to 255, and each NDATA after it
//!   is one more, wrapping after 255. A message out of that order means
//!   something went missing, and the host asks the node for a new NBIRTH
//!   (`Node Control/Rebirth`) rather than carry on with a gap. The node's
//!   unacknowledged records come again after that birth, so nothing is lost
//!   by dropping the message that showed the gap.
//! - An NDATA from a node that isn't born (one born before the host was
//!   listening, say) also gets a rebirth request. Only one is asked for until
//!   the node is born again, so a node that keeps sending isn't answered
//!   with a request per message.
//! - An NDEATH ends the birth with the same bdSeq, and only that one: a will
//!   from an older connection, published late, leaves the newer birth alone.
//! - An NBIRTH replaces whatever the host knew of the node, whether it's a
//!   rebirth on the same connection or a birth on a new one.

use std::collections::{HashMap, HashSet};

use crate::codec::{DecodeError, Payload};
use crate::metrics::{self, Birth, Telemetry};
use crate::topic::{Id, Kind, Topic};

/// What the host made of one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Heard {
    /// The node is born: the host leases it from here on.
    Birth { node: Id, bd_seq: u8, birth: Birth },
    /// A telemetry record, in order.
    Data { node: Id, record: Telemetry },
    /// The node is dead: no more leases until it's born again.
    Death { node: Id, bd_seq: u8 },
    /// The host should ask the node for a new NBIRTH.
    Rebirth { node: Id, why: Lost },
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
    /// Nodes that aren't born and have been asked for a new NBIRTH.
    asked: HashSet<Id>,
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
            asked: HashSet::new(),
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
    /// learns of each again from its next NBIRTH.
    pub fn forget(&mut self) {
        self.born.clear();
        self.asked.clear();
    }

    /// Reads one message the broker delivered.
    pub fn heard(&mut self, topic: &str, payload: &[u8]) -> Heard {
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
            Kind::NData => self.data(node, &payload),
            _ => self.death(node, &payload),
        }
    }

    fn birth(&mut self, node: Id, payload: &Payload) -> Heard {
        let read = (
            metrics::read_bd_seq(payload),
            seq(payload),
            metrics::read_birth(payload),
        );
        let (Some(bd_seq), Some(seq), Some(birth)) = read else {
            return Heard::Ignored(Ignored::BadBirth(node));
        };
        self.asked.remove(&node);
        self.born.insert(
            node.clone(),
            Born {
                bd_seq,
                next_seq: seq.wrapping_add(1),
            },
        );
        Heard::Birth {
            node,
            bd_seq,
            birth,
        }
    }

    fn data(&mut self, node: Id, payload: &Payload) -> Heard {
        let Some(got) = seq(payload) else {
            return Heard::Ignored(Ignored::NoSeq(node));
        };
        let Some(born) = self.born.get_mut(&node) else {
            if self.asked.insert(node.clone()) {
                return Heard::Rebirth {
                    node,
                    why: Lost::NotBorn,
                };
            }
            return Heard::Ignored(Ignored::StillNotBorn(node));
        };
        if got != born.next_seq {
            let expected = born.next_seq;
            self.born.remove(&node);
            self.asked.insert(node.clone());
            return Heard::Rebirth {
                node,
                why: Lost::OutOfOrder { expected, got },
            };
        }
        born.next_seq = got.wrapping_add(1);
        match metrics::read_data(payload) {
            Some(record) => Heard::Data { node, record },
            None => Heard::Ignored(Ignored::NotARecord(node)),
        }
    }

    fn death(&mut self, node: Id, payload: &Payload) -> Heard {
        let bd_seq = metrics::read_bd_seq(payload);
        let born = self.born.get(&node).map(|b| b.bd_seq);
        match (bd_seq, born) {
            (Some(bd_seq), Some(born)) if bd_seq == born => {
                self.born.remove(&node);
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
    };

    fn birth(bd_seq: u8, seq: u8) -> Vec<u8> {
        metrics::birth(NOW, bd_seq, seq, &SITE).encode()
    }

    fn record(sequence: u64) -> Telemetry {
        Telemetry {
            stream: 9,
            sequence,
            replay: false,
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
