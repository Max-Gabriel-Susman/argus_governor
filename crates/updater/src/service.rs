//! Starting, stopping and watching the gateway, two ways:
//!
//! - under systemd, the way a site runs it: `systemctl` stops and starts its
//!   unit, and systemd's own counters say how often it restarted it;
//! - as a child process, the way the update drill runs it (CI's container
//!   has no systemd): the updater starts the program itself and restarts it
//!   when it fails, as the unit's `Restart=on-failure` would, counting each
//!   restart.
//!
//! Either way the gateway's health comes from the file it writes every
//! second (`--health PATH`): its process ID, when it wrote, whether it's
//! ready, whether its link is streaming, and when records were last
//! acknowledged.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// How old the health file may be: the gateway writes it every second from
/// its control loop, so a file older than this means the loop has stopped.
pub const HEALTH_MAX_AGE_MS: u64 = 3000;

/// How long a stopped gateway has after SIGTERM before it's killed: its own
/// stop takes at most 2 s.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What the gateway writes to its health file.
#[derive(Debug, Deserialize)]
pub struct Health {
    pub pid: u32,
    pub time_ms: u64,
    pub ready: bool,
    pub streaming: bool,
    pub acked_ms: Option<u64>,
}

pub enum Backend {
    Systemd { unit: String },
    Process { program: PathBuf, args: Vec<String> },
}

pub struct Service {
    backend: Backend,
    health: PathBuf,
    child: Option<Child>,
    /// Process: restarts counted since the last start. Systemd: NRestarts at
    /// the last start, to count from.
    restarts: u32,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Service {
    pub fn new(backend: Backend, health: PathBuf) -> Service {
        Service {
            backend,
            health,
            child: None,
            restarts: 0,
        }
    }

    pub async fn stop(&mut self) -> Result<(), String> {
        match &self.backend {
            Backend::Systemd { unit } => systemctl(&["stop", unit]).await.map(|_| ()),
            Backend::Process { .. } => {
                if let Some(mut child) = self.child.take() {
                    stop_child(&mut child).await;
                }
                Ok(())
            }
        }
    }

    pub async fn start(&mut self) -> Result<(), String> {
        let _ = std::fs::remove_file(&self.health);
        match &self.backend {
            Backend::Systemd { unit } => {
                systemctl(&["start", unit]).await?;
                self.restarts = self.systemd_restarts().await;
                Ok(())
            }
            Backend::Process { .. } => {
                self.restarts = 0;
                self.spawn()
            }
        }
    }

    fn spawn(&mut self) -> Result<(), String> {
        let Backend::Process { program, args } = &self.backend else {
            return Ok(());
        };
        let mut command = Command::new(program);
        command.args(args).kill_on_drop(true);
        // If the updater itself is killed (kill -9 in the drill, or a crash),
        // the gateway gets SIGTERM rather than living on unsupervised. The
        // closure runs in the child between fork and exec, where only
        // async-signal-safe calls are allowed; prctl is one.
        // SAFETY: prctl with PR_SET_PDEATHSIG takes no pointers and is
        // async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|e| format!("{}: {e}", program.display()))?;
        info!(pid = child.id(), program = %program.display(), "started the gateway");
        self.child = Some(child);
        Ok(())
    }

    /// For the child process: restarts it if it has failed, as
    /// `Restart=on-failure` would. Under systemd, systemd does this.
    pub async fn supervise(&mut self) {
        let Some(child) = &mut self.child else {
            return;
        };
        if let Ok(Some(status)) = child.try_wait() {
            self.child = None;
            if status.success() {
                info!("the gateway exited");
                return;
            }
            warn!(%status, "the gateway failed; starting it again");
            self.restarts += 1;
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Err(e) = self.spawn() {
                warn!("can't start the gateway: {e}");
            }
        }
    }

    /// Restarts since the last `start`.
    pub async fn restarts(&mut self) -> u32 {
        match &self.backend {
            Backend::Systemd { .. } => self.systemd_restarts().await.saturating_sub(self.restarts),
            Backend::Process { .. } => self.restarts,
        }
    }

    async fn systemd_restarts(&self) -> u32 {
        let Backend::Systemd { unit } = &self.backend else {
            return 0;
        };
        systemctl(&["show", "--property=NRestarts", "--value", unit])
            .await
            .ok()
            .and_then(|out| out.trim().parse().ok())
            .unwrap_or(0)
    }

    /// The gateway's process, if it's running.
    pub async fn main_pid(&mut self) -> Option<u32> {
        match &self.backend {
            Backend::Systemd { unit } => {
                let active = systemctl(&["show", "--property=ActiveState", "--value", unit])
                    .await
                    .ok()?;
                if active.trim() != "active" {
                    return None;
                }
                let pid = systemctl(&["show", "--property=MainPID", "--value", unit])
                    .await
                    .ok()?;
                pid.trim().parse().ok().filter(|&p| p != 0)
            }
            Backend::Process { .. } => self.child.as_ref().and_then(Child::id),
        }
    }

    /// Whether the gateway now running is healthy, with records acknowledged
    /// at or after `since_ms`.
    pub async fn healthy(&mut self, since_ms: u64) -> bool {
        let Some(pid) = self.main_pid().await else {
            return false;
        };
        let Ok(bytes) = tokio::fs::read(&self.health).await else {
            return false;
        };
        let Ok(health) = serde_json::from_slice::<Health>(&bytes) else {
            return false;
        };
        judge(&health, pid, now_ms(), since_ms)
    }
}

/// The trial's health check on one reading of the file.
pub fn judge(health: &Health, pid: u32, now_ms: u64, since_ms: u64) -> bool {
    health.pid == pid
        && now_ms.saturating_sub(health.time_ms) <= HEALTH_MAX_AGE_MS
        && health.ready
        && health.streaming
        && health.acked_ms.is_some_and(|at| at >= since_ms)
}

async fn stop_child(child: &mut Child) {
    if let Some(pid) = child.id() {
        // SIGTERM, which the gateway takes as a request to stop cleanly.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        if tokio::time::timeout(STOP_TIMEOUT, child.wait())
            .await
            .is_ok()
        {
            return;
        }
        warn!(pid, "the gateway didn't stop in time; killing it");
    }
    let _ = child.kill().await;
}

async fn systemctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .await
        .map_err(|e| format!("systemctl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health() -> Health {
        Health {
            pid: 7,
            time_ms: 10_000,
            ready: true,
            streaming: true,
            acked_ms: Some(9_000),
        }
    }

    #[test]
    fn a_fresh_streaming_acknowledged_gateway_is_healthy() {
        assert!(judge(&health(), 7, 11_000, 8_000));
    }

    #[test]
    fn each_part_of_the_check_counts() {
        assert!(
            !judge(&health(), 8, 11_000, 8_000),
            "another process's file"
        );
        assert!(!judge(&health(), 7, 13_001, 8_000), "a stale file");
        assert!(!judge(
            &Health {
                ready: false,
                ..health()
            },
            7,
            11_000,
            8_000
        ));
        assert!(!judge(
            &Health {
                streaming: false,
                ..health()
            },
            7,
            11_000,
            8_000
        ));
        assert!(
            !judge(&health(), 7, 11_000, 9_001),
            "acknowledged before the switch"
        );
        assert!(!judge(
            &Health {
                acked_ms: None,
                ..health()
            },
            7,
            11_000,
            0
        ));
    }
}
