//! governor_dnp3: a DNP3 outstation (IEEE 1815), written here from public
//! descriptions of the protocol, with no I/O.
//!
//! The layers each have their rules and nothing else: [`link`] reads and
//! writes frames and keeps the secondary station's frame count, [`crc`] is
//! the link layer's CRC, [`transport`] splits fragments into segments and
//! puts them back together, and [`app`] reads requests' object headers and
//! writes responses. [`outstation`] is the application layer's behavior:
//! what each request gets, unsolicited responses, and the event buffer
//! ([`events`]) that keeps every event until the master confirms it, for
//! the points [`points`] describes. [`channel`] puts the layers together
//! over a stream of octets, for one connection. It's `no_std` and needs no
//! allocator, so the same rules can run in the gateway and on the node.
//!
//! The sources are listed in `docs/references.md`. Malformed input is
//! dropped or answered as the protocol says, never a panic.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod app;
pub mod channel;
pub mod crc;
pub mod events;
pub mod link;
pub mod outstation;
pub mod points;
pub mod transport;
