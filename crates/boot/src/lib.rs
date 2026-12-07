//! governor_boot: the rules the loader follows before it jumps to a kernel,
//! with no I/O (milestone 6).
//!
//! - [`signature`]: the kernel's detached signature, Ed25519 by the node
//!   release key, and what a signed kernel claims to be: its version and
//!   its security version.
//! - [`choice`]: which kernel boots: the slot to try, the other slot, then
//!   the kernel built into the loader, the first signed and at or above the
//!   security floor; and when the floor rises.
//! - [`secure_boot`]: Secure Boot with the project's own keys: the state
//!   the firmware reports, and the checks made before PK, KEK and db are
//!   enrolled.
//! - [`tpm`]: the TPM 2.0 commands that measure the kernel's start and
//!   quote it for the gateway, with the attestation key ECC P-256, and the
//!   quote the gateway reads back.
//!
//! It's `no_std` with no allocator, so the loader uses it before
//! ExitBootServices, and the build machine's signing command and the
//! updater use the same code. docs/signed-boot.md says how it fits
//! together.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(any(feature = "std", test))]
extern crate std;

pub mod choice;
pub mod secure_boot;
pub mod signature;
pub mod tpm;
