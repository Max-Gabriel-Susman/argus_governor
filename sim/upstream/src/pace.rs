//! When each site's leases go, and what they carry, in either of the host's
//! two ways of dispatching. The JSON-lines and Sparkplug modes both lease
//! through a `Pace`, so they keep the same schedule.
//!
//! - Fixed (the default): every lease carries the held setpoints and lasts
//!   `--duration`. It goes at once, then three times per duration, and at
//!   once again whenever the setpoints change.
//! - Model predictive (`--dispatch mpc`, see `mpc`): each lease carries one
//!   step's planned setpoints and lasts to the end of that step plus the
//!   margin, renewed at each third of the step with the time left. A change
//!   of the held setpoints plans again at once.

use std::sync::Arc;
use std::time::Duration;

use governor_uplink::Sample;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tracing::{info, warn};

use crate::Offer;
use crate::mpc::{self, Planned};

/// How the host dispatches, for every connection.
#[derive(Clone, Debug)]
pub enum Leasing {
    Fixed {
        duration_ms: u32,
    },
    Mpc {
        config: Arc<mpc::Config>,
        /// The start of the step grid, shared by every connection, so the
        /// fleet's steps line up.
        origin: Instant,
    },
}

impl Leasing {
    /// What the start-up line says about it.
    pub fn describe(&self) -> String {
        match self {
            Self::Fixed { duration_ms } => format!("fixed, leases of {duration_ms} ms"),
            Self::Mpc { config, .. } => format!(
                "model predictive, {} steps of {} ms, leases to each step's end plus {} ms{}",
                config.plant.horizon(),
                config.step_ms,
                config.margin_ms,
                match &config.profile {
                    Some(profile) => format!(", following a profile of {} steps", profile.len()),
                    None => String::new(),
                }
            ),
        }
    }
}

/// One connection's pacing.
pub enum Pace {
    Fixed {
        renew: Interval,
        duration_ms: u32,
    },
    Mpc {
        leaser: mpc::Leaser,
        origin: Instant,
    },
}

/// A lease to send.
pub struct Due {
    pub setpoint_w: i32,
    pub setpoint_var: i32,
    pub duration_ms: u32,
    /// Under model predictive dispatch, the step it's for.
    pub step: Option<u64>,
}

impl Pace {
    /// Starts with a lease due at once.
    pub fn new(leasing: &Leasing) -> Self {
        match leasing {
            Leasing::Fixed { duration_ms } => {
                let mut renew =
                    tokio::time::interval(Duration::from_millis(u64::from(duration_ms / 3)));
                renew.set_missed_tick_behavior(MissedTickBehavior::Delay);
                Self::Fixed {
                    renew,
                    duration_ms: *duration_ms,
                }
            }
            Leasing::Mpc { config, origin } => Self::Mpc {
                leaser: mpc::Leaser::new(Arc::clone(config), since(*origin)),
                origin: *origin,
            },
        }
    }

    /// Waits until the next lease is due.
    pub async fn due(&mut self) {
        match self {
            Self::Fixed { renew, .. } => {
                renew.tick().await;
            }
            Self::Mpc { leaser, origin } => {
                tokio::time::sleep_until(*origin + Duration::from_millis(leaser.due_ms())).await
            }
        }
    }

    /// The lease due now, from the held setpoints `offer`, with any plan it
    /// starts logged for `site`.
    pub fn lease(&mut self, site: &str, offer: Offer) -> Due {
        match self {
            Self::Fixed { duration_ms, .. } => Due {
                setpoint_w: offer.setpoint_w,
                setpoint_var: offer.setpoint_var,
                duration_ms: *duration_ms,
                step: None,
            },
            Self::Mpc { leaser, origin } => {
                let lease = leaser.lease(since(*origin), offer.setpoint_w, offer.setpoint_var);
                match &lease.planned {
                    None => {}
                    Some(Planned::NoTelemetry) => warn!(
                        site,
                        step = lease.step,
                        "no recent sample from the site to plan from, so offering 0 W"
                    ),
                    Some(Planned::Plan {
                        state,
                        reference_w,
                        setpoints_w,
                        soc_end_permille,
                        converged,
                        iterations,
                        ramp_relaxed,
                    }) => info!(
                        site,
                        step = lease.step,
                        soc_permille = state.soc_permille,
                        output_w = state.output_w,
                        reference_w,
                        setpoint_w = lease.setpoint_w,
                        setpoint_var = lease.setpoint_var,
                        soc_end_permille = format!("{soc_end_permille:.1}"),
                        converged,
                        iterations,
                        ramp_relaxed,
                        "planned {} steps: {setpoints_w:?}",
                        setpoints_w.len()
                    ),
                }
                Due {
                    setpoint_w: lease.setpoint_w,
                    setpoint_var: lease.setpoint_var,
                    duration_ms: lease.duration_ms,
                    step: Some(lease.step),
                }
            }
        }
    }

    /// The held setpoints changed: a fresh lease now.
    pub fn setpoints_changed(&mut self) {
        match self {
            Self::Fixed { renew, .. } => renew.reset_immediately(),
            Self::Mpc { leaser, origin } => leaser.reference_changed(since(*origin)),
        }
    }

    /// A live sample from the site, new to the host: what the next plan
    /// starts from.
    pub fn observe(&mut self, sample: &Sample) {
        if let Self::Mpc { leaser, origin } = self {
            leaser.observe(
                since(*origin),
                mpc::State {
                    soc_permille: sample.soc_permille,
                    output_w: sample.output_w,
                },
            );
        }
    }
}

/// Milliseconds since `origin`.
fn since(origin: Instant) -> u64 {
    u64::try_from(Instant::now().saturating_duration_since(origin).as_millis()).unwrap_or(u64::MAX)
}

/// Logs a lease before it's sent. The fixed mode's line is the one the
/// outage drill reads, unchanged; a planned lease's line adds its step and
/// duration.
pub fn log_sending(site: &str, boot_nonce: u64, sequence: u32, sent_ms: u64, due: &Due) {
    match due.step {
        None => info!(
            site,
            boot_nonce,
            sequence,
            sent_ms,
            setpoint_w = due.setpoint_w,
            setpoint_var = due.setpoint_var,
            "sending a lease"
        ),
        Some(step) => info!(
            site,
            boot_nonce,
            sequence,
            sent_ms,
            setpoint_w = due.setpoint_w,
            setpoint_var = due.setpoint_var,
            step,
            duration_ms = due.duration_ms,
            "sending a lease"
        ),
    }
}
