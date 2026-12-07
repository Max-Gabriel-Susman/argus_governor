//! governor_node: the node's rules for its two serial links, with no I/O,
//! for the node at milestone 5 and for the gateway on the other end of its
//! link.
//!
//! - [`profile`]: a battery's register map, from a device profile in
//!   `profiles/`: which registers to write for a setpoint and how to read
//!   the battery's output back. The gateway reads the profile's JSON (the
//!   `json` feature); the node reads the same profile in a binary form.
//! - [`plc`]: the PLC's heartbeat and state block on the field bus.
//! - [`link`]: the link between the gateway and the node over COM3, with
//!   the node as the Modbus RTU slave: the lease block the gateway writes,
//!   the telemetry block it reads, and the node's side of both.
//! - [`field`]: the field bus on COM2, with the node as its master, and the
//!   timing budget it keeps.
//! - [`config`]: how the node is wired, in a checked binary form.
//! - [`runtime`]: all of it together, between the node's I/O: the control
//!   step, the link's frames and the field bus's.
//! - [`site`]: the settings that come with the build, the battery's limits
//!   among them, for the node and the gateway alike.
//! - [`sim`]: the simulated battery, for a bench with no battery.
//! - [`watchdog`]: when the node feeds its hardware watchdog.
//!
//! It's `no_std` and needs no allocator, like `governor_core`, and like it
//! takes the time as an argument. The node puts the I/O around it.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(any(feature = "json", test))]
extern crate std;

use core::fmt;

pub mod config;
pub mod field;
pub mod link;
mod list;
pub mod plc;
pub mod profile;
pub mod runtime;
pub mod sim;
pub mod site;
pub mod watchdog;

pub use list::List;

/// A register that holds something its part of the register map doesn't
/// allow: the register and what it held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Odd {
    pub address: u16,
    pub value: u16,
}

impl fmt::Display for Odd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "holding register {} reads {}, which the register map doesn't allow",
            self.address, self.value
        )
    }
}
