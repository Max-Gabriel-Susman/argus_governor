//! The fake I/O the node runs against on the PSE until the PSE's own
//! drivers are written: the gateway's side of the node link and a PLC on the
//! field bus, both in memory.
//!
//! The frames are real Modbus RTU frames, built and checked by
//! governor_modbus, and the gateway's side is governor_node's own link
//! master, the one governor_gateway runs. So the node's slave and its field
//! bus master run as they would on a wire. Only the wire is missing: each
//! request is answered at the instant it goes out.

use core::time::Duration;

use governor_core::lease::{BootNonce, Lease};
use governor_core::time::Instant;
use governor_core::units::{Vars, Watts};
use governor_modbus::rtu::line::Format;
use governor_modbus::rtu::{self, MAX_ADU};
use governor_modbus::{Exception, ExceptionCode, Registers, Request, Response};
use governor_node::config::{Battery, Carrier, Config, Field, Serial};
use governor_node::field::{self, Action};
use governor_node::link::Telemetry;
use governor_node::link::master::{self, Event, Master};
use governor_node::plc::{self, Trip};
use governor_node::runtime::Runtime;
use governor_node::site;

/// The PLC's unit on the field bus.
pub const PLC_UNIT: u8 = 1;

/// The node's configuration with fake I/O: the link and a field bus with
/// the PLC on it, both RTU at 19200 baud, and the simulated battery. The
/// same as the node's own tests use.
pub fn config() -> Config {
    Config {
        link: Serial::rtu(19_200),
        field: Some(Field {
            carrier: Carrier::Serial(Serial::rtu(19_200)),
            bus: field::Config::new(Format::rtu(19_200)),
            plc: Some(PLC_UNIT),
        }),
        battery: Battery::Simulated,
    }
}

/// The boot nonce while the I/O is fake. A real one has to come from
/// somewhere the PSE can trust to differ each start, and it's open where:
/// Intel's SEDI drivers have no random number generator.
pub const BOOT_NONCE: BootNonce = BootNonce(0x5053_4500_0000_0001);

/// What the fake gateway asks for: 2 kW for 3 s, offered again every
/// second, so a lease is always held while the offers keep coming.
pub const SETPOINT: Watts = Watts(2000);
pub const LEASE: Duration = Duration::from_secs(3);
pub const EVERY: Duration = Duration::from_secs(1);

/// The gateway's side of the node link: the link master, with a lease from
/// the host every [`EVERY`].
pub struct Gateway {
    master: Master,
    sequence: u32,
    next_offer: Instant,
    /// The telemetry last read from the node.
    pub telemetry: Option<Telemetry>,
    /// Leases the node took, and those it turned down.
    pub accepted: u32,
    pub refused: u32,
}

impl Gateway {
    pub fn new(now: Instant) -> Self {
        Self {
            master: Master::new(master::Config::new(Format::rtu(19_200)), now),
            sequence: 0,
            next_offer: now,
            telemetry: None,
            accepted: 0,
            refused: 0,
        }
    }

    /// One exchange with `node`, if one is due, and when to call again. A
    /// lease goes to the master when one is due and the first telemetry
    /// has given the node's boot nonce, as the host's would.
    pub fn turn(&mut self, node: &mut Runtime, now: Instant) -> Instant {
        let nonce = self.master.boot_nonce();
        if let Some(nonce) = nonce
            && now >= self.next_offer
        {
            self.sequence += 1;
            self.master.offer(&lease(nonce, self.sequence), now);
            self.next_offer = now.saturating_add(EVERY);
        }
        let mut request = [0; MAX_ADU];
        match self.master.poll(now, &mut request) {
            Action::Send(n) => {
                if let Ok((address, pdu)) = rtu::split(&request[..n]) {
                    let mut reply = [0; MAX_ADU];
                    if let Some(m) = node.link_frame(address, pdu, now, &mut reply)
                        && let Ok((from, pdu)) = rtu::split(&reply[..m])
                    {
                        self.master.received(from, pdu);
                    }
                }
                self.take_events();
                now
            }
            Action::Wait(at) if nonce.is_some() => at.min(self.next_offer),
            Action::Wait(at) => at,
        }
    }

    fn take_events(&mut self) {
        while let Some(event) = self.master.next_event() {
            match event {
                Event::Telemetry(t) => self.telemetry = Some(t),
                Event::Accepted { .. } => self.accepted += 1,
                Event::Refused { .. } => self.refused += 1,
                _ => {}
            }
        }
    }
}

fn lease(boot_nonce: BootNonce, sequence: u32) -> Lease {
    Lease {
        issuer: site::HOST,
        boot_nonce,
        sequence,
        setpoint: SETPOINT,
        reactive: Vars(0),
        duration: LEASE,
    }
}

/// A PLC on the field bus: the heartbeat register the node writes and the
/// state block it reads (src/plc.rs in governor_node). It answers what the
/// PLC's register map allows and turns down the rest with an exception.
pub struct Plc {
    /// The state block: trip code, contactor, enable, feedback.
    pub state: [u16; plc::STATE_BLOCK_LEN as usize],
    /// The heartbeat the node last wrote, and how many writes there were.
    pub heartbeat: Option<u16>,
    pub writes: u32,
}

impl Plc {
    /// A PLC whose trip logic has the contactor closed.
    pub fn running() -> Self {
        Self {
            state: [Trip::Running.code(), 1, 1, 1],
            heartbeat: None,
            writes: 0,
        }
    }

    /// The reply to a request frame, or None for one that isn't the PLC's.
    pub fn answer(&mut self, request: &[u8], out: &mut [u8; MAX_ADU]) -> Option<usize> {
        let (unit, pdu) = rtu::split(request).ok()?;
        if unit != PLC_UNIT {
            return None;
        }
        let refuse = |code| {
            Response::Exception(Exception {
                function: pdu.first().copied().unwrap_or(0),
                code,
            })
        };
        let response = match Request::decode(pdu) {
            Ok(Request::WriteMultipleRegisters {
                address: plc::HEARTBEAT,
                values,
            }) if values.len() == 1 => {
                self.heartbeat = values.get(0);
                self.writes += 1;
                Response::WriteMultipleRegisters {
                    address: plc::HEARTBEAT,
                    quantity: 1,
                }
            }
            Ok(Request::ReadHoldingRegisters {
                address: plc::STATE_BLOCK,
                quantity: plc::STATE_BLOCK_LEN,
            }) => Response::ReadHoldingRegisters {
                values: Registers::Words(&self.state),
            },
            Ok(_) => refuse(ExceptionCode::IllegalDataAddress),
            Err(_) => refuse(ExceptionCode::IllegalFunction),
        };
        rtu::encode(out, PLC_UNIT, &response).ok()
    }
}

/// One exchange on the field bus, if the node's master has one due, and
/// when to call again; None if the node has no field bus.
pub fn field_turn(node: &mut Runtime, plc: &mut Plc, now: Instant) -> Option<Instant> {
    let mut request = [0; field::MAX_FRAME];
    match node.field_poll(now, &mut request)? {
        Action::Send(n) => {
            let mut reply = [0; MAX_ADU];
            if let Some(m) = plc.answer(&request[..n], &mut reply)
                && let Ok((from, pdu)) = rtu::split(&reply[..m])
            {
                node.field_frame(from, pdu, now);
            }
            Some(now)
        }
        Action::Wait(at) => Some(at),
    }
}

#[cfg(test)]
mod tests;
