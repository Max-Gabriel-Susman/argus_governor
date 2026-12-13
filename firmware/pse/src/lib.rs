//! The parts of the PSE firmware with no hardware in them, so they build and
//! test on the build machine as well as the PSE: the clock's arithmetic
//! ([`clock`]) and the fake I/O the node runs against until the PSE's own
//! drivers are written ([`fake`]).

#![no_std]

#[cfg(test)]
extern crate std;

pub mod clock;
pub mod fake;
