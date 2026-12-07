//! governor_dnp3: a DNP3 outstation (IEEE 1815), written here from public
//! descriptions of the protocol, with no I/O.
//!
//! The layers each have their rules and nothing else: [`link`] reads and
//! writes frames and keeps the secondary station's frame count, [`crc`] is
//! the link layer's CRC, [`transport`] splits fragments into segments and
//! puts them back together, and [`app`] reads requests' object headers and
//! writes responses. It's `no_std` and needs no allocator, so the same
//! rules can run in the gateway and on the node.
//!
//! The sources are listed in `docs/references.md`. Malformed input is
//! dropped or answered as the protocol says, never a panic.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod app;
pub mod crc;
pub mod link;
pub mod transport;
