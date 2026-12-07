//! governor_node: the node's rules for its two serial links, with no I/O,
//! for the node at milestone 5 and for the gateway on the other end of its
//! link.
//!
//! - [`profile`]: a battery's register map, from a device profile in
//!   `profiles/`: which registers to write for a setpoint and how to read
//!   the battery's output back. The gateway reads the profile's JSON (the
//!   `json` feature); the node reads the same profile in a binary form.
//!
//! It's `no_std` and needs no allocator, like `governor_core`, and like it
//! takes the time as an argument. The node puts the I/O around it.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(any(feature = "json", test))]
extern crate std;

mod list;
pub mod profile;

pub use list::List;
