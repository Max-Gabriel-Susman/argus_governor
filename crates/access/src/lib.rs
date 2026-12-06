//! Remote access to a site's gateway (docs/remote-access.md): the access
//! service's grants and record, the files the gateway's and the relay's sshd
//! read, and the reaper that ends a session when its grant does. Each part
//! is rules with no I/O; the binaries in src/bin are the thin layer that
//! reads and writes files, runs ssh-keygen and signals processes.

pub mod cli;
pub mod grant;
pub mod krl;
pub mod ledger;
pub mod principals;
pub mod proc_net;
pub mod reaper;
pub mod sshd_log;
