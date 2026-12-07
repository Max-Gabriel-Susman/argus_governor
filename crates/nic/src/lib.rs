//! governor_nic: a driver for Intel's igb family of Ethernet controllers,
//! the box's two I210s and the 82576 that QEMU's `igb` device models, with
//! the rules apart from the I/O.
//!
//! Everything a bring-up does is data: lists of register writes, waits and
//! polls ([`steps`]), run against any [`Registers`] with time passed in
//! through a [`Clock`]. What differs between the two parts (the device IDs,
//! the NVM's semaphore, the PHY's bring-up, the queue count, how SYSTIM
//! counts, LaunchTime) sits behind the [`Variant`] trait, so the I210's path
//! is the 82576's with its own answers. Descriptors ([`desc`]) and who owns
//! which ([`ring`]) are plain functions and counters. [`Nic`] puts them
//! together over memory the caller gives it, and implements
//! `embassy_net_driver::Driver`, the trait a network stack drives it
//! through.
//!
//! It follows the Intel 82576EB and I210 datasheets, with QEMU's igb model
//! and Linux's igb driver read for facts (docs/nic.md and
//! docs/references.md). It's `no_std` and needs no allocator. The tests run
//! the driver against a simulated igb (`fake`), which stands in for the
//! device's registers and its DMA.

#![cfg_attr(not(test), no_std)]

pub mod desc;
mod device;
pub mod mdio;
pub mod nvm;
pub mod ptp;
pub mod reflector;
pub mod regs;
pub mod ring;
pub mod steps;
pub mod variant;
mod waker;

#[cfg(test)]
mod fake;

pub use device::{
    BUFFER, MTU, Memory, Nic, Problem, RX_COUNT, RxToken, SendProblem, TX_COUNT, TxToken, Waiting,
    mta_bit,
};
pub use steps::{Clock, Registers, Step, Timeout};
pub use variant::{I210, Igb82576, Model, TimeFormat, Unsupported, Variant};
pub use waker::WakerSlot;
