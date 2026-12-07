//! The bench site's settings that come with the build: the issuer whose
//! leases count, the longest lease, the battery's limits and the control
//! loop's period. The node and the gateway both take them from here, and
//! nothing that arrives over a link or in the node's configuration changes
//! them.

use core::time::Duration;

use governor_core::dispatch::Limits;
use governor_core::lease::{IssuerId, LeaseConfig};
use governor_core::units::Soc;

/// How often the control loop steps.
pub const PERIOD: Duration = Duration::from_millis(100);

/// The primary host's issuer ID, the only one whose leases count.
pub const HOST: IssuerId = IssuerId(1);

/// The longest a lease can last, however long it asks for.
pub const MAX_LEASE: Duration = Duration::from_secs(10);

/// The lease rules: the host's leases, held to [`MAX_LEASE`].
pub const LEASES: LeaseConfig = LeaseConfig {
    issuer: HOST,
    max_duration: MAX_LEASE,
};

/// The battery's limits.
pub const LIMITS: Limits = Limits {
    max_discharge: 5_000,
    max_charge: 5_000,
    soc_floor: Soc::from_permille(100),
    soc_ceiling: Soc::from_permille(900),
    // IEEE 1547-2018's Category B: 44% of the rating, injected or absorbed.
    max_inject: 2_200,
    max_absorb: 2_200,
    max_apparent: 5_000,
    max_ramp: 1_000,
    // Two of the control loop's periods, so a step after a stalled loop
    // moves the output away from 0 by 200 ms of ramp at most.
    max_step_interval: PERIOD.saturating_mul(2),
};

/// The simulated battery: 10 kWh, starting half full.
pub const CAPACITY_WH: u32 = 10_000;
pub const START: Soc = Soc::from_permille(500);
