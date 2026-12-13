//! The parts of the PSE firmware with no hardware in them, so they build and
//! test on the build machine as well as the PSE: the clock's arithmetic
//! ([`clock`]) and, from the next step, the fake I/O the node runs against
//! until the PSE's own drivers are written.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod clock;
