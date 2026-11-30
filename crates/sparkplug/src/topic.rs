//! Topics in the Sparkplug B namespace.
//!
//! An edge node's messages go under `spBv1.0/<group>/<type>/<edge node>`,
//! and a primary host announces itself on Sparkplug 3.0's
//! `spBv1.0/STATE/<host id>`. Devices under an edge node (DBIRTH, DDATA and
//! the rest) aren't used here: the site is one edge node with no devices.

use std::fmt;

/// The first level of every Sparkplug B topic.
pub const NAMESPACE: &str = "spBv1.0";

/// An ID for a group, an edge node or a host: UTF-8, not empty, and free of
/// the characters MQTT gives a meaning in topics (`/`, `+` and `#`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Id(String);

/// Why an ID was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadId(pub String);

impl fmt::Display for BadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} can't be a Sparkplug ID: it must be non-empty and have no '/', '+' or '#'",
            self.0
        )
    }
}

impl std::error::Error for BadId {}

impl Id {
    pub fn new(id: &str) -> Result<Self, BadId> {
        if id.is_empty() || id.contains(['/', '+', '#']) {
            return Err(BadId(id.to_owned()));
        }
        Ok(Self(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The edge node message types this crate uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The node's birth certificate: every metric, with its alias.
    NBirth,
    /// New values for some metrics.
    NData,
    /// The node's death certificate, registered as its MQTT will.
    NDeath,
    /// A command to the node: writes to its metrics.
    NCmd,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NBirth => "NBIRTH",
            Self::NData => "NDATA",
            Self::NDeath => "NDEATH",
            Self::NCmd => "NCMD",
        }
    }

    fn parse(level: &str) -> Option<Self> {
        Some(match level {
            "NBIRTH" => Self::NBirth,
            "NDATA" => Self::NData,
            "NDEATH" => Self::NDeath,
            "NCMD" => Self::NCmd,
            _ => return None,
        })
    }
}

/// A topic this crate publishes or subscribes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Topic {
    /// `spBv1.0/<group>/<kind>/<edge node>`.
    Node {
        group: Id,
        kind: Kind,
        edge_node: Id,
    },
    /// `spBv1.0/STATE/<host>`.
    State { host: Id },
}

impl Topic {
    /// Reads a topic. Anything outside the forms above, including device
    /// topics and message types this crate doesn't use, is None.
    pub fn parse(topic: &str) -> Option<Self> {
        let mut levels = topic.split('/');
        if levels.next()? != NAMESPACE {
            return None;
        }
        let second = levels.next()?;
        let third = levels.next()?;
        match levels.next() {
            None if second == "STATE" => Some(Self::State {
                host: Id::new(third).ok()?,
            }),
            Some(edge_node) if levels.next().is_none() => Some(Self::Node {
                group: Id::new(second).ok()?,
                kind: Kind::parse(third)?,
                edge_node: Id::new(edge_node).ok()?,
            }),
            _ => None,
        }
    }
}

impl fmt::Display for Topic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Node {
                group,
                kind,
                edge_node,
            } => write!(f, "{NAMESPACE}/{group}/{}/{edge_node}", kind.as_str()),
            Self::State { host } => write!(f, "{NAMESPACE}/STATE/{host}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }

    #[test]
    fn an_edge_nodes_topics_are_namespace_group_type_and_node() {
        for (kind, name) in [
            (Kind::NBirth, "NBIRTH"),
            (Kind::NData, "NDATA"),
            (Kind::NDeath, "NDEATH"),
            (Kind::NCmd, "NCMD"),
        ] {
            let topic = Topic::Node {
                group: id("bench"),
                kind,
                edge_node: id("site-1"),
            };
            let text = format!("spBv1.0/bench/{name}/site-1");
            assert_eq!(topic.to_string(), text);
            assert_eq!(Topic::parse(&text), Some(topic));
        }
    }

    #[test]
    fn a_hosts_state_topic_is_sparkplug_3s() {
        let topic = Topic::State { host: id("host-a") };
        assert_eq!(topic.to_string(), "spBv1.0/STATE/host-a");
        assert_eq!(Topic::parse("spBv1.0/STATE/host-a"), Some(topic));
    }

    #[test]
    fn ids_with_topic_characters_or_none_at_all_are_refused() {
        for bad in ["", "a/b", "a+", "#", "x#y"] {
            assert_eq!(Id::new(bad), Err(BadId(bad.into())));
        }
        assert_eq!(id("Site 1, bay é").as_str(), "Site 1, bay é");
        assert!(
            BadId("a/b".into())
                .to_string()
                .contains("no '/', '+' or '#'")
        );
    }

    #[test]
    fn topics_outside_these_forms_are_not_read() {
        for topic in [
            "",
            "spBv1.0",
            "spBv1.0/bench",
            "spBv1.0/bench/NBIRTH",
            "spAv1.0/bench/NBIRTH/site-1",
            "spBv1.0/bench/DBIRTH/site-1",
            "spBv1.0/bench/NBIRTH/site-1/device",
            "spBv1.0/bench/nbirth/site-1",
            "spBv1.0//NBIRTH/site-1",
            "spBv1.0/bench/NBIRTH/",
            "spBv1.0/STATE/",
            "spBv1.0/STATE/host/extra/more",
        ] {
            assert_eq!(Topic::parse(topic), None, "{topic}");
        }
    }
}
