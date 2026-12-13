//! governor_core: the site controller's logic, shared by the node and the
//! gateway.
//!
//! No I/O, no allocator and no clock of its own: the caller passes in the
//! time and does all the talking, so the same code runs on bare metal, in the
//! Linux gateway, and in unit tests on a made-up clock.

// no_std always. The unit tests pull std in by name, so library code that
// reaches for std or alloc fails to build on every target, not only on the PSE.
#![no_std]
// Library code only; the tests may use std freely.
#![cfg_attr(not(test), deny(clippy::alloc_instead_of_core))]
#![cfg_attr(not(test), deny(clippy::float_arithmetic))]

#[cfg(test)]
extern crate std;

// Off by default. Nothing is behind it yet: it is the seam for helpers that
// only the Linux side (the gateway) would want, such as a Vec-backed queue.
#[cfg(feature = "alloc")]
extern crate alloc;

pub mod controller;
pub mod dispatch;
pub mod lease;
pub mod link;
pub mod outbox;
pub mod ring;
pub mod thinning;
pub mod time;
pub mod units;
