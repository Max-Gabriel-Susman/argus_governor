//! The core's lease and clamp rules for Python, as the module
//! `governor_core`, so the battery simulator runs the node's own code
//! instead of a copy of it. Simulated sites only: nothing here reaches a
//! real battery.
//!
//! A thin layer with no rules of its own. Each call converts its arguments,
//! calls `governor_core::controller::Controller` and converts the answer
//! back. Times are whole milliseconds from any fixed start, as in the
//! simulator, power is in watts and vars, and the state of charge in
//! permille, or None when it isn't known. The bench site's settings come
//! from `governor_node::site`, the same constants the node is built with.
//!
//! ```python
//! import governor_core
//!
//! limits = governor_core.site_limits()
//! node = governor_core.Controller(limits, issuer=governor_core.SITE_ISSUER,
//!                                 max_lease_ms=governor_core.MAX_LEASE_MS,
//!                                 boot_nonce=7, now_ms=0)
//! node.offer(issuer=1, boot_nonce=7, sequence=1, setpoint_w=3000,
//!            reactive_var=0, duration_ms=6000, now_ms=0)
//! node.step(100, 500)  # the output to command now: 100 W, ramping
//! ```

use core::time::Duration;

use governor_core::controller::Controller as CoreController;
use governor_core::dispatch::Limits as CoreLimits;
use governor_core::lease::{BootNonce, IssuerId, Lease, LeaseConfig, LeaseStatus, Rejected};
use governor_core::time::Instant;
use governor_core::units::{Soc, Vars, Watts};
use governor_node::site;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;

create_exception!(
    governor_core,
    LeaseRejected,
    PyException,
    "The core refused a lease. Its one argument says why: wrong_issuer, \
     wrong_boot_nonce, stale_sequence or zero_duration."
);

/// A site's protective limits: the box for real power, the state-of-charge
/// floor and ceiling, the reactive limits within the apparent-power rating,
/// and the ramp, in watts a second, with the longest step it counts.
#[pyclass(module = "governor_core", frozen, eq)]
#[derive(Clone, Copy, Debug)]
struct Limits(CoreLimits);

impl PartialEq for Limits {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&self.0, &other.0);
        (
            a.max_discharge,
            a.max_charge,
            a.soc_floor.permille(),
            a.soc_ceiling.permille(),
            a.max_inject,
            a.max_absorb,
            a.max_apparent,
            a.max_ramp,
            a.max_step_interval,
        ) == (
            b.max_discharge,
            b.max_charge,
            b.soc_floor.permille(),
            b.soc_ceiling.permille(),
            b.max_inject,
            b.max_absorb,
            b.max_apparent,
            b.max_ramp,
            b.max_step_interval,
        )
    }
}

#[pymethods]
impl Limits {
    #[new]
    #[pyo3(signature = (*, max_discharge, max_charge, soc_floor, soc_ceiling, max_inject,
                        max_absorb, max_apparent, max_ramp, max_step_interval_ms))]
    #[expect(clippy::too_many_arguments, reason = "one keyword argument per limit")]
    fn new(
        max_discharge: u32,
        max_charge: u32,
        soc_floor: u16,
        soc_ceiling: u16,
        max_inject: u32,
        max_absorb: u32,
        max_apparent: u32,
        max_ramp: u32,
        max_step_interval_ms: u64,
    ) -> PyResult<Self> {
        if soc_floor > soc_ceiling || soc_ceiling > 1000 {
            return Err(PyValueError::new_err(
                "the state-of-charge floor and ceiling must be 0 to 1000 permille, the floor at or below the ceiling",
            ));
        }
        Ok(Self(CoreLimits {
            max_discharge,
            max_charge,
            soc_floor: Soc::from_permille(soc_floor),
            soc_ceiling: Soc::from_permille(soc_ceiling),
            max_inject,
            max_absorb,
            max_apparent,
            max_ramp,
            max_step_interval: Duration::from_millis(max_step_interval_ms),
        }))
    }

    #[getter]
    fn max_discharge(&self) -> u32 {
        self.0.max_discharge
    }
    #[getter]
    fn max_charge(&self) -> u32 {
        self.0.max_charge
    }
    #[getter]
    fn soc_floor(&self) -> u16 {
        self.0.soc_floor.permille()
    }
    #[getter]
    fn soc_ceiling(&self) -> u16 {
        self.0.soc_ceiling.permille()
    }
    #[getter]
    fn max_inject(&self) -> u32 {
        self.0.max_inject
    }
    #[getter]
    fn max_absorb(&self) -> u32 {
        self.0.max_absorb
    }
    #[getter]
    fn max_apparent(&self) -> u32 {
        self.0.max_apparent
    }
    #[getter]
    fn max_ramp(&self) -> u32 {
        self.0.max_ramp
    }
    #[getter]
    fn max_step_interval_ms(&self) -> u128 {
        self.0.max_step_interval.as_millis()
    }

    fn __repr__(&self) -> String {
        let l = &self.0;
        format!(
            "Limits(max_discharge={}, max_charge={}, soc_floor={}, soc_ceiling={}, \
             max_inject={}, max_absorb={}, max_apparent={}, max_ramp={}, max_step_interval_ms={})",
            l.max_discharge,
            l.max_charge,
            l.soc_floor.permille(),
            l.soc_ceiling.permille(),
            l.max_inject,
            l.max_absorb,
            l.max_apparent,
            l.max_ramp,
            l.max_step_interval.as_millis(),
        )
    }
}

/// The core's controller: leases in, and on each step the output to command,
/// clamped to the limits and ramped. The node holds one, and so does a
/// simulated site.
#[pyclass(module = "governor_core")]
#[derive(Debug)]
struct Controller(CoreController);

#[pymethods]
impl Controller {
    /// Starts with no lease and the output at 0, taking leases only from
    /// `issuer` for `boot_nonce`, each held to `max_lease_ms` at most.
    #[new]
    #[pyo3(signature = (limits, *, issuer, max_lease_ms, boot_nonce, now_ms))]
    fn new(
        limits: &Limits,
        issuer: u16,
        max_lease_ms: u64,
        boot_nonce: u64,
        now_ms: u64,
    ) -> PyResult<Self> {
        if boot_nonce >= BootNonce::LIMIT {
            return Err(PyValueError::new_err("the boot nonce must be below 2**53"));
        }
        let leases = LeaseConfig {
            issuer: IssuerId(issuer),
            max_duration: Duration::from_millis(max_lease_ms),
        };
        Ok(Self(CoreController::new(
            leases,
            limits.0,
            BootNonce(boot_nonce),
            Instant::from_millis(now_ms),
        )))
    }

    /// Takes a lease that arrived at `now_ms`, and returns when it runs
    /// out, in milliseconds. Raises LeaseRejected if the core refuses it.
    #[pyo3(signature = (*, issuer, boot_nonce, sequence, setpoint_w, reactive_var, duration_ms, now_ms))]
    #[expect(
        clippy::too_many_arguments,
        reason = "one keyword argument per field of a lease"
    )]
    fn offer(
        &mut self,
        issuer: u16,
        boot_nonce: u64,
        sequence: u32,
        setpoint_w: i32,
        reactive_var: i32,
        duration_ms: u64,
        now_ms: u64,
    ) -> PyResult<u128> {
        let lease = Lease {
            issuer: IssuerId(issuer),
            boot_nonce: BootNonce(boot_nonce),
            sequence,
            setpoint: Watts(setpoint_w),
            reactive: Vars(reactive_var),
            duration: Duration::from_millis(duration_ms),
        };
        match self.0.offer(&lease, Instant::from_millis(now_ms)) {
            Ok(expires) => Ok(expires.since_start().as_millis()),
            Err(why) => Err(LeaseRejected::new_err(match why {
                Rejected::WrongIssuer => "wrong_issuer",
                Rejected::WrongBootNonce => "wrong_boot_nonce",
                Rejected::StaleSequence => "stale_sequence",
                Rejected::ZeroDuration => "zero_duration",
            })),
        }
    }

    /// One pass of the control loop at `now_ms`, with the battery's state of
    /// charge in permille, or None if it isn't known: the real output to
    /// command, in watts. The reactive output is `reactive_var` after it.
    #[pyo3(signature = (now_ms, soc_permille))]
    fn step(&mut self, now_ms: u64, soc_permille: Option<u16>) -> i32 {
        let soc = soc_permille.map(Soc::from_permille);
        self.0.step(Instant::from_millis(now_ms), soc).0
    }

    /// The real output the battery was last told, in watts.
    #[getter]
    fn output_w(&self) -> i32 {
        self.0.output().0
    }

    /// The same in milliwatts, as the ramp counts it.
    #[getter]
    fn output_mw(&self) -> i64 {
        self.0.output_milliwatts()
    }

    /// The reactive output the inverter was last told, in vars.
    #[getter]
    fn reactive_var(&self) -> i32 {
        self.0.reactive_output().0
    }

    /// The same in millivars.
    #[getter]
    fn output_mvar(&self) -> i64 {
        self.0.output_millivars()
    }

    #[getter]
    fn boot_nonce(&self) -> u64 {
        self.0.boot_nonce().0
    }

    /// The last lease sequence taken, or None before the first.
    #[getter]
    fn last_lease_sequence(&self) -> Option<u32> {
        self.0.last_lease_sequence()
    }

    /// The lease's state at `now_ms`: ("never_held",), ("valid", setpoint_w,
    /// reactive_var, remaining_ms) or ("lapsed", since_ms).
    fn lease_status(&self, py: Python<'_>, now_ms: u64) -> PyResult<Py<PyAny>> {
        let status = match self.0.lease_status(Instant::from_millis(now_ms)) {
            LeaseStatus::NeverHeld => ("never_held",).into_pyobject(py)?.into_any(),
            LeaseStatus::Valid {
                setpoint,
                reactive,
                remaining,
            } => ("valid", setpoint.0, reactive.0, remaining.as_millis())
                .into_pyobject(py)?
                .into_any(),
            LeaseStatus::Lapsed { since } => {
                ("lapsed", since.as_millis()).into_pyobject(py)?.into_any()
            }
        };
        Ok(status.unbind())
    }
}

/// The bench site's limits, `governor_node::site::LIMITS`, as the node is
/// built with them.
#[pyfunction]
fn site_limits() -> Limits {
    Limits(site::LIMITS)
}

#[pymodule]
#[pyo3(name = "governor_core")]
fn governor_core_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Limits>()?;
    m.add_class::<Controller>()?;
    m.add("LeaseRejected", m.py().get_type::<LeaseRejected>())?;
    m.add_function(wrap_pyfunction!(site_limits, m)?)?;
    m.add("SITE_ISSUER", site::HOST.0)?;
    m.add("MAX_LEASE_MS", site::MAX_LEASE.as_millis())?;
    m.add("PERIOD_MS", site::PERIOD.as_millis())?;
    m.add("CAPACITY_WH", site::CAPACITY_WH)?;
    m.add("START_SOC_PERMILLE", site::START.permille())?;
    Ok(())
}
