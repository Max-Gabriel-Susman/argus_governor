//! governor_mqtt: the MQTT 3.1.1 client Sparkplug B needs, with no I/O at
//! its core.
//!
//! Sparkplug B 3.0 runs over MQTT 3.1.1 at QoS 0 and 1, with clean
//! sessions, so that is all this crate does: no QoS 2 and no MQTT 5. It is
//! written from the MQTT Version 3.1.1 OASIS Standard, cited in
//! `docs/references.md`. Its core is built the way the core crate is:
//! bytes and the time go in, bytes and events come out, and neither
//! module below reads a clock or touches a socket.
//!
//! - [`packet`]: the control packets, encoded and decoded. Malformed input
//!   is an error, never a panic.
//! - [`client`]: the client's session as a state machine: the connection
//!   handshake, the keepalive, packet identifiers, QoS 1 publishes held
//!   until their PUBACK, and incoming QoS 1 publishes acknowledged.
//!
//! Two features add the I/O, for the gateway and the stand-in host:
//!
//! - `tokio`: [`connection`], the task that runs a session over any stream.
//! - `tls` (with `tokio`): [`tls`], the stream: TLS 1.3 with rustls,
//!   trusting only the authority it's given, and presenting a client
//!   certificate.

pub mod client;
#[cfg(feature = "tokio")]
pub mod connection;
pub mod packet;
#[cfg(feature = "tls")]
pub mod tls;
