//! The node between its I/O: the controller, the battery it drives, the
//! slave on COM3 and the master on COM2, and the counts the telemetry
//! reports. The kernel holds one and calls into it from its tasks and its
//! timer interrupt; it has no I/O and no clock of its own, so the tests
//! drive it the same way with made-up times.
//!
//! - [`Runtime::step`] is the control step, every [`site::PERIOD`]: the
//!   battery's state of charge in, the next output out, and the heartbeat
//!   advanced. Only the control step advances the heartbeat, so a node
//!   whose control step stops stops the PLC's heartbeat too, and the PLC
//!   trips, however well the field bus still runs.
//! - [`Runtime::link_frame`] takes a whole, good frame from COM3 and gives
//!   the reply.
//! - [`Runtime::field_poll`] and [`Runtime::field_frame`] drive the field
//!   bus, with the latest output and heartbeat; over TCP,
//!   [`Runtime::field_tcp`] takes the place of `field_frame`.

use core::time::Duration;

use governor_core::controller::Controller;
use governor_core::lease::{BootNonce, Lease, Rejected};
use governor_core::time::Instant;
use governor_core::units::Soc;
use governor_modbus::rtu::MAX_ADU;
use governor_modbus::tcp;

use crate::config::{Battery as Wired, Config};
use crate::field::{self, Action, Command, Master};
use crate::link::{self, Attestation, BootRecord, Slave, Telemetry};
use crate::sim::SimBattery;
use crate::site;

/// The window the widest step gap is kept over.
const WINDOW: Duration = Duration::from_secs(1);

/// The battery the node drives.
enum Supply {
    Simulated(SimBattery),
    /// On the field bus, through the master.
    Field,
}

/// The widest gap between control steps, kept over the current window and
/// the one before it, so the telemetry's figure covers at least the last
/// second and at most the last two.
#[derive(Clone, Copy, Debug)]
struct Gaps {
    started: Instant,
    current: Duration,
    previous: Duration,
}

impl Gaps {
    fn record(&mut self, now: Instant, gap: Duration) {
        let since = now.saturating_duration_since(self.started);
        if since >= WINDOW {
            // More than a window without a step: the window before this
            // one saw nothing but the gap, which `current` takes below.
            self.previous = if since >= WINDOW * 2 {
                Duration::ZERO
            } else {
                self.current
            };
            self.current = Duration::ZERO;
            self.started = now;
        }
        self.current = self.current.max(gap);
    }

    fn widest(&self) -> Duration {
        self.current.max(self.previous)
    }
}

/// Why the node won't run as configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
    /// The field bus is refused.
    Field(field::Refused),
    /// The battery is on a field bus the node doesn't have.
    NoFieldBus,
}

impl core::fmt::Display for Unusable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Field(refused) => write!(f, "the field bus: {refused}"),
            Self::NoFieldBus => f.write_str("the battery is on a field bus the node doesn't have"),
        }
    }
}

/// See the module's documentation.
pub struct Runtime {
    controller: Controller,
    supply: Supply,
    field: Option<Master>,
    slave: Slave,
    beat: u16,
    last_step: Instant,
    gaps: Gaps,
    /// The state of charge the last step used.
    soc: Option<Soc>,
    last_offer: Option<Result<(), Rejected>>,
    link_dropped: u32,
    field_dropped: u32,
    boot: BootRecord,
    /// What the loader's TPM said of this start.
    attestation: Attestation,
    /// The gateway asked for a restart of this start, and was answered.
    restart: bool,
}

impl Runtime {
    /// The node as `config` wires it, at its start, with this start's
    /// nonce and the loader's record of which kernel it is.
    pub fn new(
        config: &Config,
        boot_nonce: BootNonce,
        boot: BootRecord,
        now: Instant,
    ) -> Result<Self, Unusable> {
        let (supply, battery) = match config.battery {
            Wired::Simulated => (
                Supply::Simulated(SimBattery::new(site::CAPACITY_WH, site::START)),
                None,
            ),
            Wired::Field { unit, profile } => (Supply::Field, Some((unit, profile))),
        };
        let field = match &config.field {
            Some(f) => Some(Master::new(f.bus, f.plc, battery, now).map_err(Unusable::Field)?),
            // decode() refuses a field battery with no field bus, and so
            // does this: a battery nobody polls would read as silent for
            // ever, which is safe but useless.
            None if battery.is_some() => return Err(Unusable::NoFieldBus),
            None => None,
        };
        Ok(Self {
            controller: Controller::new(site::LEASES, site::LIMITS, boot_nonce, now),
            supply,
            field,
            slave: Slave::new(link::UNIT),
            beat: 0,
            last_step: now,
            gaps: Gaps {
                started: now,
                current: Duration::ZERO,
                previous: Duration::ZERO,
            },
            soc: None,
            last_offer: None,
            link_dropped: 0,
            field_dropped: 0,
            boot,
            attestation: Attestation::NONE,
            restart: false,
        })
    }

    /// The boot record the link serves.
    pub fn boot(&self) -> BootRecord {
        self.boot
    }

    /// The attestation the link serves, as the loader handed it over: none
    /// until this is called.
    pub fn attest(&mut self, attestation: Attestation) {
        self.attestation = attestation;
    }

    /// Whether the gateway has asked for this start to end. The caller
    /// resets the machine once the reply has gone.
    pub fn restart_requested(&self) -> bool {
        self.restart
    }

    /// The control step at `now`: the battery has run at the last output
    /// since the last step; from its state of charge, the controller sets
    /// the next output, and the heartbeat moves on.
    pub fn step(&mut self, now: Instant) {
        let gap = now.saturating_duration_since(self.last_step);
        self.gaps.record(now, gap);
        self.soc = match &mut self.supply {
            Supply::Simulated(battery) => {
                battery.run(self.controller.output_milliwatts(), gap);
                Some(battery.soc())
            }
            Supply::Field => self.field.as_ref().and_then(|f| f.soc(now)),
        };
        self.last_step = self.last_step.max(now);
        self.controller.step(now, self.soc);
        self.beat = self.beat.wrapping_add(1);
    }

    /// The heartbeat both slaves on the field bus are written.
    pub fn beat(&self) -> u16 {
        self.beat
    }

    /// The output the battery was last told, in mW and mvar.
    pub fn output(&self) -> (i64, i64) {
        (
            self.controller.output_milliwatts(),
            self.controller.output_millivars(),
        )
    }

    /// The widest gap between control steps over the last second or two.
    pub fn widest_step(&self) -> Duration {
        self.gaps.widest()
    }

    /// A whole frame with a good CRC from COM3, its last byte at `at`: the
    /// reply's length in `out`, or None.
    pub fn link_frame(
        &mut self,
        address: u8,
        pdu: &[u8],
        at: Instant,
        out: &mut [u8; MAX_ADU],
    ) -> Option<usize> {
        let slave = self.slave;
        slave.handle(&mut View(self), address, pdu, at, out)
    }

    /// The field bus's next step, or None with no field bus.
    pub fn field_poll(&mut self, now: Instant, out: &mut [u8; field::MAX_FRAME]) -> Option<Action> {
        let command = Command {
            beat: self.beat,
            output_mw: self.controller.output_milliwatts(),
            output_mvar: self.controller.output_millivars(),
        };
        Some(self.field.as_mut()?.poll(now, &command, out))
    }

    /// A whole frame with a good CRC from COM2.
    pub fn field_frame(&mut self, address: u8, pdu: &[u8], at: Instant) {
        if let Some(field) = &mut self.field {
            field.received(address, pdu, at);
        }
    }

    /// A whole frame over TCP from slave `from`'s connection.
    pub fn field_tcp(&mut self, from: field::Who, header: tcp::Header, pdu: &[u8], at: Instant) {
        if let Some(field) = &mut self.field {
            field.received_tcp(from, header, pdu, at);
        }
    }

    /// The frames each line's receiver has dropped since the start.
    pub fn dropped(&mut self, link: u32, field: u32) {
        self.link_dropped = link;
        self.field_dropped = field;
    }

    /// The field bus's master, for the node's status line.
    pub fn field(&self) -> Option<&Master> {
        self.field.as_ref()
    }

    /// The telemetry block as it stands at `now`.
    pub fn telemetry(&self, now: Instant) -> Telemetry {
        let (output_mw, output_mvar) = self.output();
        let battery = match self.supply {
            Supply::Simulated(_) => link::Battery::Simulated,
            Supply::Field => match self.field.as_ref().and_then(|f| f.battery(now)) {
                Some(m) => link::Battery::Fresh {
                    output_w: link::whole(m.output_mw),
                    output_var: link::whole(m.output_mvar),
                },
                None => link::Battery::Silent,
            },
        };
        let ms = |d: Duration| u16::try_from(d.as_millis()).unwrap_or(u16::MAX);
        Telemetry {
            boot_nonce: self.controller.boot_nonce(),
            lease: self.controller.lease_status(now),
            last_sequence: self.controller.last_lease_sequence(),
            last_offer: self.last_offer,
            output_w: link::whole(output_mw),
            output_var: link::whole(output_mvar),
            soc: self.soc,
            battery,
            plc: self
                .field
                .as_ref()
                .map_or(link::Plc::Absent, |f| f.plc(now)),
            widest_step_ms: ms(self.gaps.widest()),
            cycle_ms: self
                .field
                .as_ref()
                .and_then(Master::cycle_time)
                .map_or(0, ms),
            field_timeouts: self.field.as_ref().map_or(0, |f| f.timeouts() as u16),
            link_dropped: self.link_dropped as u16,
            field_dropped: self.field_dropped as u16,
        }
    }
}

/// The runtime as the link's slave sees it.
struct View<'a>(&'a mut Runtime);

impl link::Node for View<'_> {
    fn offer(&mut self, lease: &Lease, at: Instant) -> Result<Instant, Rejected> {
        let result = self.0.controller.offer(lease, at);
        self.0.last_offer = Some(result.map(|_| ()));
        result
    }

    fn telemetry(&self, now: Instant) -> Telemetry {
        self.0.telemetry(now)
    }

    fn boot(&self) -> BootRecord {
        self.0.boot
    }

    fn attestation(&self) -> Attestation {
        self.0.attestation
    }

    fn restart(&mut self, nonce: BootNonce) -> bool {
        let ours = nonce == self.0.controller.boot_nonce();
        self.0.restart |= ours;
        ours
    }
}

#[cfg(test)]
mod tests;
