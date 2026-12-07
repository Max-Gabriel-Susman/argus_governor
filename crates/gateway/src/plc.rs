//! The PLC at Level 1, over Modbus TCP (`--plc ADDRESS`): on the bench, the
//! Opta or the stand-in that serves the compiled trip program
//! (`scripts/plc-check.sh standin`). The registers are the PLC's part of the
//! register map (docs/register-map.md).
//!
//! The gateway does two things with the PLC, and neither commands it. It
//! writes the heartbeat the PLC watches, and it reads where the trip stands
//! so the host can see it. The trip acts through wires, and the reset is a
//! local input, so nothing here can start, stop or reset anything.
//!
//! Two ends, as for the battery over Modbus. The control loop holds a `Plc`:
//! each step it advances the heartbeat, and it takes the trip's status from
//! the latest reading, which counts only while it's fresh. The link, a task
//! of its own, connects, then every period writes the heartbeat the control
//! loop last made and reads the state block back. Any failure drops the
//! connection, and the link connects again a second later.
//!
//! The heartbeat counts control steps, not link periods, so it stops
//! changing when the control loop stops, whatever the link is doing. That's
//! what the PLC watches: a heartbeat unchanged for its timeout trips it.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use governor_core::time::Instant;
use governor_modbus::{Registers, Request};
use governor_uplink::PlcState;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

use crate::clock::Clock;
use crate::modbus::{Context, Error, FRESH};

/// The holding register the heartbeat goes to.
pub const HEARTBEAT: u16 = 0;

/// The state block: the state, then relay 1, relay 2 and the contactor's
/// feedback.
pub const STATE_BLOCK: u16 = 16;
pub const STATE_BLOCK_LEN: u16 = 4;

/// How long the link waits before connecting again.
const RETRY: Duration = Duration::from_secs(1);

/// Where the trip stands, from the state block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: PlcState,
    /// Relay 1, the contactor's coil.
    pub contactor: bool,
    /// Relay 2, the battery controller's enable.
    pub enable: bool,
    /// The contactor's feedback, closed or open.
    pub feedback: bool,
}

/// A state block that doesn't say anything the register map allows: the
/// register and what it held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Odd {
    pub address: u16,
    pub value: u16,
}

impl fmt::Display for Odd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "holding register {} reads {}, which the register map doesn't allow",
            self.address, self.value
        )
    }
}

/// The trip's status from the four words of the state block. The state is
/// 0 to 3 and each of the others 0 or 1; anything else is refused rather
/// than read as something it might mean.
pub fn decode(words: &[u16]) -> Result<Status, Odd> {
    let [state, contactor, enable, feedback] = words else {
        return Err(Odd {
            address: STATE_BLOCK,
            value: words.len() as u16,
        });
    };
    let odd = |offset: u16, value: u16| Odd {
        address: STATE_BLOCK + offset,
        value,
    };
    let bit = |offset: u16, value: u16| match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(odd(offset, value)),
    };
    Ok(Status {
        state: PlcState::from_code(*state).ok_or(odd(0, *state))?,
        contactor: bit(1, *contactor)?,
        enable: bit(2, *enable)?,
        feedback: bit(3, *feedback)?,
    })
}

/// What the PLC reported, and when the link read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub status: Status,
    pub at: Instant,
}

/// The control loop's end.
pub struct Plc {
    beats: watch::Sender<u16>,
    readings: watch::Receiver<Option<Reading>>,
    beat: u16,
}

/// The link's end.
pub struct Ends {
    pub beats: watch::Receiver<u16>,
    pub readings: watch::Sender<Option<Reading>>,
}

impl Plc {
    pub fn new() -> (Self, Ends) {
        let (beats_tx, beats_rx) = watch::channel(0);
        let (readings_tx, readings_rx) = watch::channel(None);
        let plc = Self {
            beats: beats_tx,
            readings: readings_rx,
            beat: 0,
        };
        let ends = Ends {
            beats: beats_rx,
            readings: readings_tx,
        };
        (plc, ends)
    }

    /// One control step: the heartbeat changes.
    pub fn beat(&mut self) {
        self.beat = self.beat.wrapping_add(1);
        self.beats.send_replace(self.beat);
    }

    /// The trip's status, if it was read no more than `FRESH` before `now`.
    pub fn status(&self, now: Instant) -> Option<Status> {
        let reading = (*self.readings.borrow())?;
        (now.saturating_duration_since(reading.at) <= FRESH).then_some(reading.status)
    }
}

/// Why the link dropped a connection: the Modbus link's own reasons, or a
/// state block the map doesn't allow.
#[derive(Debug)]
pub enum LinkError {
    Modbus(Error),
    Odd(Odd),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Modbus(e) => write!(f, "{e}"),
            Self::Odd(o) => write!(f, "{o}"),
        }
    }
}

/// One period's exchange: the heartbeat out, the state block back.
pub async fn exchange(ctx: &mut Context, beat: u16) -> Result<Status, LinkError> {
    ctx.call(Request::WriteMultipleRegisters {
        address: HEARTBEAT,
        values: Registers::Words(&[beat]),
    })
    .await
    .map_err(LinkError::Modbus)?;
    let words = ctx
        .call(Request::ReadHoldingRegisters {
            address: STATE_BLOCK,
            quantity: STATE_BLOCK_LEN,
        })
        .await
        .map_err(LinkError::Modbus)?;
    decode(&words).map_err(LinkError::Odd)
}

/// The link: connects, and exchanges every `period` until something fails,
/// then connects again. Runs until the gateway stops. Each change of the
/// trip's state is logged.
pub async fn run(address: SocketAddr, unit: u8, clock: Clock, period: Duration, ends: Ends) {
    let Ends { beats, readings } = ends;
    let mut failing = false;
    let mut last: Option<PlcState> = None;
    loop {
        match Context::open(address, unit).await {
            Ok(mut ctx) => {
                info!(%address, unit, "PLC connected; writing its heartbeat");
                failing = false;
                let mut tick = tokio::time::interval(period);
                tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let beat = *beats.borrow();
                    match exchange(&mut ctx, beat).await {
                        Ok(status) => {
                            if last != Some(status.state) {
                                info!(
                                    state = status.state.name(),
                                    contactor = status.contactor,
                                    enable = status.enable,
                                    feedback = status.feedback,
                                    "the PLC's trip is {}",
                                    status.state
                                );
                                last = Some(status.state);
                            }
                            readings.send_replace(Some(Reading {
                                status,
                                at: clock.now(),
                            }));
                        }
                        Err(e) => {
                            warn!(%address, "PLC link dropped: {e}");
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut failing, true) {
                    warn!(%address, "no PLC: {e}; trying again every second");
                }
            }
        }
        // The next state read is news, whatever it is.
        last = None;
        tokio::time::sleep(RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::modbus::tests::{State, device};

    fn plc_device(state: u16, relays: [u16; 3]) -> Arc<Mutex<State>> {
        let mut s = State::default();
        s.registers.insert(HEARTBEAT, 0);
        s.registers.insert(STATE_BLOCK, state);
        for (i, r) in relays.iter().enumerate() {
            s.registers.insert(STATE_BLOCK + 1 + i as u16, *r);
        }
        Arc::new(Mutex::new(s))
    }

    #[test]
    fn the_state_block_reads_as_the_trip_status() {
        assert_eq!(
            decode(&[2, 1, 1, 1]),
            Ok(Status {
                state: PlcState::Running,
                contactor: true,
                enable: true,
                feedback: true,
            })
        );
        assert_eq!(
            decode(&[0, 0, 0, 0]).map(|s| s.state),
            Ok(PlcState::Tripped)
        );
        assert_eq!(
            decode(&[3, 1, 0, 1]).map(|s| (s.state, s.enable)),
            Ok((PlcState::Stopping, false))
        );
        assert_eq!(
            decode(&[1, 1, 0, 0]).map(|s| s.state),
            Ok(PlcState::Starting)
        );
    }

    #[test]
    fn a_state_block_the_map_doesnt_allow_is_refused_naming_the_register() {
        assert_eq!(
            decode(&[4, 0, 0, 0]),
            Err(Odd {
                address: 16,
                value: 4
            })
        );
        assert_eq!(
            decode(&[1, 2, 0, 0]),
            Err(Odd {
                address: 17,
                value: 2
            })
        );
        assert_eq!(
            decode(&[1, 1, 0xFFFF, 0]),
            Err(Odd {
                address: 18,
                value: 0xFFFF
            })
        );
        assert_eq!(
            decode(&[1, 1, 0, 7]),
            Err(Odd {
                address: 19,
                value: 7
            })
        );
        assert!(decode(&[1, 1, 0]).is_err());
    }

    #[test]
    fn each_beat_changes_the_heartbeat_and_a_reading_counts_only_while_fresh() {
        let (mut plc, ends) = Plc::new();
        plc.beat();
        assert_eq!(*ends.beats.borrow(), 1);
        plc.beat();
        assert_eq!(*ends.beats.borrow(), 2);
        assert_eq!(plc.status(Instant::from_millis(0)), None);
        let status = decode(&[2, 1, 1, 1]).unwrap();
        ends.readings.send_replace(Some(Reading {
            status,
            at: Instant::from_millis(1000),
        }));
        assert_eq!(plc.status(Instant::from_millis(1500)), Some(status));
        assert_eq!(plc.status(Instant::from_millis(1501)), None);
    }

    #[tokio::test]
    async fn each_exchange_writes_the_heartbeat_then_reads_the_state_block() {
        let state = plc_device(2, [1, 1, 1]);
        let address = device(state.clone()).await;
        let mut ctx = Context::open(address, 1).await.unwrap();
        let status = exchange(&mut ctx, 41).await.unwrap();
        assert_eq!(status.state, PlcState::Running);
        let s = state.lock().unwrap();
        assert_eq!(s.writes, vec![(HEARTBEAT, vec![41])]);
        assert_eq!(s.units, vec![1, 1]);
    }

    #[tokio::test]
    async fn an_odd_state_block_or_a_refused_heartbeat_is_an_error() {
        let state = plc_device(9, [0, 0, 0]);
        let address = device(state.clone()).await;
        let mut ctx = Context::open(address, 1).await.unwrap();
        let e = exchange(&mut ctx, 1).await.unwrap_err();
        assert!(
            matches!(
                e,
                LinkError::Odd(Odd {
                    address: 16,
                    value: 9
                })
            ),
            "{e}"
        );
        state.lock().unwrap().refuse = Some(HEARTBEAT);
        let e = exchange(&mut ctx, 2).await.unwrap_err();
        assert!(
            matches!(e, LinkError::Modbus(Error::Exception(0, _))),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_plc_without_the_state_block_is_an_error() {
        let mut s = State::default();
        s.registers.insert(HEARTBEAT, 0);
        let address = device(Arc::new(Mutex::new(s))).await;
        let mut ctx = Context::open(address, 1).await.unwrap();
        let e = exchange(&mut ctx, 1).await.unwrap_err();
        assert!(
            matches!(e, LinkError::Modbus(Error::Exception(16, _))),
            "{e}"
        );
    }

    async fn until(state: &Arc<Mutex<State>>, what: &str, done: impl Fn(&State) -> bool) {
        for _ in 0..600 {
            if done(&state.lock().unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn the_link_writes_the_control_loops_heartbeat_and_stops_changing_it_when_the_loop_stops()
    {
        let state = plc_device(2, [1, 1, 1]);
        let address = device(state.clone()).await;
        let clock = Clock::start().unwrap();
        let (mut plc, ends) = Plc::new();
        plc.beat();
        tokio::spawn(run(address, 1, clock, Duration::from_millis(10), ends));
        until(&state, "a few exchanges", |s| s.writes.len() >= 3).await;
        assert!(plc.status(clock.now()).is_some());
        // The control loop has stepped once: however many periods the link
        // runs, it writes the same beat.
        assert!(
            state
                .lock()
                .unwrap()
                .writes
                .iter()
                .all(|(a, w)| (*a, w.as_slice()) == (HEARTBEAT, &[1][..]))
        );
        plc.beat();
        until(&state, "the next beat", |s| {
            s.writes.last().map(|(_, w)| w[0]) == Some(2)
        })
        .await;
    }

    #[tokio::test]
    async fn after_a_dropped_connection_the_link_connects_again() {
        let state = plc_device(9, [0, 0, 0]);
        let address = device(state.clone()).await;
        let clock = Clock::start().unwrap();
        let (_plc, ends) = Plc::new();
        tokio::spawn(run(address, 1, clock, Duration::from_millis(10), ends));
        // An odd state block drops the connection each time; the link comes
        // back a second later.
        until(&state, "a second connection", |s| s.connections >= 2).await;
    }
}
