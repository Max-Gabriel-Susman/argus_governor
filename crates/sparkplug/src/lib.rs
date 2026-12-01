//! governor_sparkplug: the site's Sparkplug B rules, with no I/O.
//!
//! The gateway is a Sparkplug B edge node: it publishes its birth, its
//! telemetry and its death to an MQTT broker, and takes leases and
//! acknowledgments from the primary host as commands. This crate holds
//! everything about that which doesn't need a socket, so it can be tested
//! on its own, the way the core is:
//!
//! - [`topic`]: the Sparkplug B namespace, and Sparkplug 3.0's STATE topic.
//! - [`codec`]: a hand-written protobuf encoder and decoder for the parts of
//!   Sparkplug's `Payload` message the site uses.
//! - [`state`]: the primary host's STATE payload.
//! - [`metrics`]: the site's metrics, the NBIRTH, NDATA and NDEATH payloads,
//!   and what an NCMD asks for.
//! - [`session`]: the session rules (bdSeq, seq, the will, waiting for the
//!   primary host, rebirth, replays after a birth, a clean shutdown) as a
//!   state machine: events in, actions out.
//! - [`host`]: the primary host's side of the session rules: what it makes of
//!   each NBIRTH, NDATA and NDEATH, and when to ask a node for a new NBIRTH.
//! - [`input`]: the decoder adapter's own edge node: its metrics, its
//!   NBIRTH and NDATA, and the primary host's check that takes each command
//!   once.
//! - [`adapter`]: the decoder adapter's session, the same rules as the
//!   site's with commands for records, and nothing kept for later.
//!
//! The rules come from the Eclipse Sparkplug 3.0.0 specification, cited in
//! `docs/references.md`.

pub mod adapter;
pub mod codec;
pub mod host;
pub mod input;
pub mod metrics;
pub mod session;
pub mod state;
pub mod topic;
