//! The gateway's side of the link: the Modbus RTU master that relays the
//! host's leases to the node and reads its telemetry back. No I/O here, the
//! same way as the field bus's master: the gateway's serial layer sends the
//! frame `poll` writes, hands back each frame it reads, calls `poll` again
//! by the instant it returns, and takes the events this leaves behind.
//!
//! One request at a time. A lease waiting to go out goes first, relayed
//! with the time the gateway held it taken off ([`relayed`]), unless an
//! earlier lease is still waiting on the telemetry to settle it; otherwise
//! the telemetry is read once a period. What came of a lease is an event:
//!
//! - **accepted**, when the node answers the write;
//! - **refused**, when it answers with an exception. For exception 3 the
//!   reason is in the telemetry, so the block is read at once and the event
//!   waits for it;
//! - **expired**, when nothing of the lease was left to relay;
//! - after a write that got no answer in time, the telemetry is read at
//!   once, and the lease counts as **accepted** if the node's last accepted
//!   sequence is the lease's, or **unconfirmed** if not. The reply may have
//!   been lost rather than the request, and the telemetry is the node's
//!   word on which. Leases go out one at a time, each settled before the
//!   next, so a later sequence at the node can only be one it took before:
//!   this lease was stale, and isn't counted as taken.
//!
//! The telemetry carries the node's boot nonce. The first block read sets
//! it; a different one later means the node started again, and the event
//! says so, since the host's session must start again with it.

use core::time::Duration;

use governor_core::lease::{BootNonce, Lease, Rejected};
use governor_core::time::Instant;
use governor_modbus::rtu::line::{Format, Timing};
use governor_modbus::rtu::{self, MAX_ADU};
use governor_modbus::{ExceptionCode, Registers, Request, Response};

use super::{LEASE, LEASE_LEN, TELEMETRY, TELEMETRY_LEN, Telemetry, UNIT, encode_lease, relayed};
use crate::Odd;
use crate::field::Action;

#[cfg(test)]
mod tests;

/// How the gateway runs the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub format: Format,
    /// How often the telemetry is read.
    pub period: Duration,
    /// How long the node has to answer, from the request's last byte to the
    /// end of the reply.
    pub timeout: Duration,
}

impl Config {
    /// The defaults: the telemetry read every 200 ms, and 250 ms for the
    /// node to answer. The node answers from its link task, which a control
    /// step can hold up for a step's length at most, so a quarter of a
    /// second leaves room without hiding a node that has stopped.
    pub const fn new(format: Format) -> Self {
        Self {
            format,
            period: Duration::from_millis(200),
            timeout: Duration::from_millis(250),
        }
    }
}

/// What a reply showed that the link doesn't allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A frame with a good CRC that isn't a response, or doesn't answer
    /// the request.
    Protocol(governor_modbus::Error),
    /// An exception to a read of the telemetry.
    Exception(ExceptionCode),
    /// A telemetry block the register map doesn't allow.
    Odd(Odd),
}

/// What the master has to tell the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The telemetry block, read just now.
    Telemetry(Telemetry),
    /// The node took the lease with this sequence, or, after a write that
    /// went unanswered, holds it: its last accepted sequence is this one.
    Accepted {
        sequence: u32,
    },
    /// The node turned the lease down: with the controller's reason, or
    /// None when the write itself was refused (exception 2, or any other).
    Refused {
        sequence: u32,
        why: Option<Rejected>,
    },
    /// Nothing of the lease was left to relay, so it wasn't sent.
    Expired {
        sequence: u32,
    },
    /// The write got no answer in time, and the telemetry read after it
    /// doesn't show the lease taken.
    Unconfirmed {
        sequence: u32,
    },
    /// The node's boot nonce changed: it started again.
    Restarted {
        was: BootNonce,
        now: BootNonce,
    },
    Fault(Fault),
}

/// A lease to relay, and when the gateway received it.
#[derive(Clone, Copy, Debug)]
struct Queued {
    lease: Lease,
    at: Instant,
}

/// What the telemetry read next must settle about a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
    /// The write timed out: taken if the last sequence reached it.
    Unanswered(u32),
    /// The controller refused it: the reason is in the block.
    Refused(u32),
}

#[derive(Clone, Copy, Debug)]
enum Sent {
    Lease {
        sequence: u32,
        words: [u16; LEASE_LEN],
    },
    Read,
}

impl Sent {
    fn request(&self) -> Request<'_> {
        match self {
            Self::Lease { words, .. } => Request::WriteMultipleRegisters {
                address: LEASE,
                values: Registers::Words(words),
            },
            Self::Read => Request::ReadHoldingRegisters {
                address: TELEMETRY,
                quantity: TELEMETRY_LEN as u16,
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    sent: Sent,
    deadline: Instant,
}

/// The few events one call can leave, in order.
const EVENTS: usize = 4;

pub struct Master {
    config: Config,
    timing: Timing,
    queued: Option<Queued>,
    pending: Option<Pending>,
    confirm: Option<Confirm>,
    next_read: Instant,
    nonce: Option<BootNonce>,
    events: [Option<Event>; EVENTS],
    timeouts: u32,
    strays: u32,
}

fn nanos(ns: u64) -> Duration {
    Duration::from_nanos(ns)
}

impl Master {
    /// A master that reads the telemetry at once.
    pub fn new(config: Config, now: Instant) -> Self {
        Self {
            config,
            timing: Timing::new(config.format),
            queued: None,
            pending: None,
            confirm: None,
            next_read: now,
            nonce: None,
            events: [None; EVENTS],
            timeouts: 0,
            strays: 0,
        }
    }

    /// A lease the gateway received at `at`, to relay. It takes the place
    /// of one still waiting, which the host has replaced.
    pub fn offer(&mut self, lease: &Lease, at: Instant) {
        self.queued = Some(Queued { lease: *lease, at });
    }

    /// The node's boot nonce, once the telemetry has been read.
    pub fn boot_nonce(&self) -> Option<BootNonce> {
        self.nonce
    }

    /// Requests that got no answer in time, since the start.
    pub fn timeouts(&self) -> u32 {
        self.timeouts
    }

    /// Frames that answered nothing: for another unit, or with no request
    /// outstanding.
    pub fn strays(&self) -> u32 {
        self.strays
    }

    /// The oldest event not yet taken.
    pub fn next_event(&mut self) -> Option<Event> {
        let first = self.events[0].take();
        self.events.rotate_left(1);
        first
    }

    fn push(&mut self, event: Event) {
        // A call leaves two events at most, and the gateway takes them all
        // after each call, so a full queue is a bug.
        let slot = self
            .events
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("the link's event queue has no room");
        *slot = Some(event);
    }

    /// What to do now.
    pub fn poll(&mut self, now: Instant, out: &mut [u8; MAX_ADU]) -> Action {
        if let Some(p) = self.pending {
            if now < p.deadline {
                return Action::Wait(p.deadline);
            }
            self.pending = None;
            self.timeouts = self.timeouts.wrapping_add(1);
            if let Sent::Lease { sequence, .. } = p.sent {
                self.confirm = Some(Confirm::Unanswered(sequence));
            }
        }
        // A lease the telemetry must settle is settled before the next goes
        // out, so no outcome waits on another.
        if self.confirm.is_some() {
            self.next_read = now.saturating_add(self.config.period);
            return self.send(Sent::Read, now, out);
        }
        while let Some(Queued { lease, at }) = self.queued.take() {
            let Some(lease) = relayed(&lease, now.saturating_duration_since(at)) else {
                self.push(Event::Expired {
                    sequence: lease.sequence,
                });
                continue;
            };
            let sent = Sent::Lease {
                sequence: lease.sequence,
                words: encode_lease(&lease),
            };
            return self.send(sent, now, out);
        }
        if now >= self.next_read {
            self.next_read = now.saturating_add(self.config.period);
            return self.send(Sent::Read, now, out);
        }
        Action::Wait(self.next_read)
    }

    fn send(&mut self, sent: Sent, now: Instant, out: &mut [u8; MAX_ADU]) -> Action {
        // Both requests fit any buffer of MAX_ADU.
        let len = rtu::encode(out, UNIT, &sent.request()).expect("a link request fits a frame");
        // The timeout counts from the request's last byte.
        let sending = nanos(len as u64 * self.timing.char_ns);
        self.pending = Some(Pending {
            sent,
            deadline: now.saturating_add(sending + self.config.timeout),
        });
        Action::Send(len)
    }

    /// A frame the line yielded: `address` and its PDU.
    pub fn received(&mut self, address: u8, pdu: &[u8]) {
        let Some(p) = self.pending else {
            self.strays = self.strays.wrapping_add(1);
            return;
        };
        if address != UNIT {
            self.strays = self.strays.wrapping_add(1);
            return;
        }
        self.pending = None;
        let request = p.sent.request();
        let response = match Response::decode(pdu).and_then(|r| r.answers(&request).map(|_| r)) {
            Ok(r) => r,
            Err(e) => {
                self.push(Event::Fault(Fault::Protocol(e)));
                // A lease whose answer made no sense is settled by the
                // telemetry, as if it had none.
                if let Sent::Lease { sequence, .. } = p.sent {
                    self.confirm = Some(Confirm::Unanswered(sequence));
                }
                return;
            }
        };
        match (p.sent, response) {
            (Sent::Lease { sequence, .. }, Response::WriteMultipleRegisters { .. }) => {
                self.push(Event::Accepted { sequence });
            }
            (Sent::Lease { sequence, .. }, Response::Exception(e)) => {
                if e.code == ExceptionCode::IllegalDataValue {
                    self.confirm = Some(Confirm::Refused(sequence));
                } else {
                    self.push(Event::Refused {
                        sequence,
                        why: None,
                    });
                }
            }
            (Sent::Read, Response::ReadHoldingRegisters { values }) => {
                let mut words = [0_u16; TELEMETRY_LEN];
                match values.copy_to(&mut words) {
                    Ok(_) => self.telemetry(&words),
                    Err(e) => self.push(Event::Fault(Fault::Protocol(e))),
                }
            }
            (Sent::Read, Response::Exception(e)) => {
                self.push(Event::Fault(Fault::Exception(e.code)));
            }
            // answers() lets through only a response of the request's kind
            // or an exception.
            _ => unreachable!("a response that answers the request"),
        }
    }

    fn telemetry(&mut self, words: &[u16; TELEMETRY_LEN]) {
        let t = match Telemetry::decode(words) {
            Ok(t) => t,
            Err(odd) => return self.push(Event::Fault(Fault::Odd(odd))),
        };
        match self.nonce {
            None => self.nonce = Some(t.boot_nonce),
            Some(was) if was != t.boot_nonce => {
                self.nonce = Some(t.boot_nonce);
                // A lease waiting on this block was sent to the node that
                // stopped; the new one has never seen it.
                if let Some(Confirm::Unanswered(sequence) | Confirm::Refused(sequence)) =
                    self.confirm.take()
                {
                    self.push(Event::Unconfirmed { sequence });
                }
                return self.push(Event::Restarted {
                    was,
                    now: t.boot_nonce,
                });
            }
            Some(_) => {}
        }
        match self.confirm.take() {
            None => {}
            Some(Confirm::Unanswered(sequence)) => {
                if t.last_sequence == Some(sequence) {
                    self.push(Event::Accepted { sequence });
                } else {
                    self.push(Event::Unconfirmed { sequence });
                }
            }
            Some(Confirm::Refused(sequence)) => self.push(Event::Refused {
                sequence,
                why: t.last_offer.and_then(Result::err),
            }),
        }
        self.push(Event::Telemetry(t));
    }
}
