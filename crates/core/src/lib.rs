//! governor_core: the site controller's logic, shared by the node and the
//! gateway.
//!
//! No I/O, no allocator and no clock of its own: the caller passes in the
//! time and does all the talking, so the same code runs on bare metal, in the
//! Linux gateway, and in unit tests on a made-up clock.

// std only for the unit tests, which run on the host.
#![cfg_attr(not(test), no_std)]

pub mod controller;
pub mod dispatch;
pub mod lease;
pub mod link;
pub mod outbox;
pub mod ring;
pub mod thinning;
pub mod time;
pub mod units;
