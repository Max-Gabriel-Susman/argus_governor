//! governor_updater: the site's updater, a process of its own beside the
//! gateway, built to docs/ota.md.
//!
//! The rules have no I/O, and are tested on their own:
//!
//! - [`canonical`]: the bytes signatures are made over;
//! - [`metadata`]: The Update Framework's roles and the checks a device makes
//!   on them;
//! - [`bundle`]: what a bundle says about itself, and when it may be
//!   installed;
//! - [`machine`]: the update's states, from docs/ota.md's table.
//!
//! The rest is the I/O around them: [`http`], a small HTTPS client with
//! range requests; [`pack`], the bundle archive; [`slots`], the gateway's two
//! directories and its symlink; [`node`], the node's kernel slots on the TFTP
//! root, the check of a node bundle and what the node reports through the
//! gateway's health file; [`service`], starting, stopping and watching the
//! gateway; and [`store`], the updater's state on disk.

pub mod bundle;
pub mod canonical;
pub mod check;
pub mod http;
pub mod keys;
pub mod machine;
pub mod metadata;
pub mod node;
pub mod pack;
pub mod repo;
pub mod service;
pub mod slots;
pub mod store;
pub mod time;
pub mod version;
