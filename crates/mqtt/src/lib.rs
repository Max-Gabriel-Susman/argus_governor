//! governor_mqtt: the MQTT 3.1.1 client Sparkplug B needs, with no I/O.
//!
//! Sparkplug B 3.0 runs over MQTT 3.1.1 at QoS 0 and 1, with clean
//! sessions, so that is all this crate does: no QoS 2 and no MQTT 5. It is
//! written from the MQTT Version 3.1.1 OASIS Standard, cited in
//! `docs/references.md`, and built the way the core is: bytes and the time
//! go in, bytes and events come out, and nothing in it reads a clock or
//! touches a socket.
//!
//! - [`packet`]: the control packets, encoded and decoded. Malformed input
//!   is an error, never a panic.
//! - [`client`]: the client's session as a state machine: the connection
//!   handshake, the keepalive, packet identifiers, QoS 1 publishes held
//!   until their PUBACK, and incoming QoS 1 publishes acknowledged.

pub mod client;
pub mod packet;
