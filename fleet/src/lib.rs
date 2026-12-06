//! governor_fleet: the fleet's side of updates. The update server, the
//! repository it serves and the commands that change it, and the staged
//! rollout's rules. docs/ota.md is the design; the sites' side is
//! governor_updater, whose metadata types and signing this crate uses.

pub mod cert;
pub mod repository;
pub mod rollout;
pub mod server;
