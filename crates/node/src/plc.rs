//! The PLC's part of the register map (docs/register-map.md), as the node
//! reads it on the field bus: the heartbeat it writes, and the state block
//! it reads back. Neither commands the PLC: the trip acts through wires, and
//! its reset is a local input.

use crate::Odd;

/// The holding register the heartbeat goes to.
pub const HEARTBEAT: u16 = 0;

/// The state block: the state, then relay 1, relay 2 and the contactor's
/// feedback.
pub const STATE_BLOCK: u16 = 16;
pub const STATE_BLOCK_LEN: u16 = 4;

/// The trip's state, as holding register 16 carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trip {
    /// Latched, with both relays open, until a local reset.
    Tripped,
    /// The contactor closed, waiting for its feedback to settle.
    Starting,
    /// The contactor and the battery's enable both closed.
    Running,
    /// The enable dropped, waiting for the current to fall.
    Stopping,
}

impl Trip {
    /// 0 to 3, in the order above, as the PLC and Sparkplug carry it.
    pub fn code(self) -> u16 {
        match self {
            Self::Tripped => 0,
            Self::Starting => 1,
            Self::Running => 2,
            Self::Stopping => 3,
        }
    }

    pub fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            0 => Self::Tripped,
            1 => Self::Starting,
            2 => Self::Running,
            3 => Self::Stopping,
            _ => return None,
        })
    }
}

/// Where the trip stands, from the state block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub trip: Trip,
    /// Relay 1, the contactor's coil.
    pub contactor: bool,
    /// Relay 2, the battery controller's enable.
    pub enable: bool,
    /// The contactor's feedback, closed or open.
    pub feedback: bool,
}

impl Status {
    /// The state block's four words.
    pub fn words(&self) -> [u16; 4] {
        [
            self.trip.code(),
            u16::from(self.contactor),
            u16::from(self.enable),
            u16::from(self.feedback),
        ]
    }
}

/// The trip's status from the four words of the state block, the block
/// starting at `at`. The state is 0 to 3 and each of the others 0 or 1;
/// anything else is refused rather than read as something it might mean.
pub fn decode(words: &[u16], at: u16) -> Result<Status, Odd> {
    let [state, contactor, enable, feedback] = words else {
        return Err(Odd {
            address: at,
            value: words.len() as u16,
        });
    };
    let odd = |offset: u16, value: u16| Odd {
        address: at + offset,
        value,
    };
    let bit = |offset: u16, value: u16| match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(odd(offset, value)),
    };
    Ok(Status {
        trip: Trip::from_code(*state).ok_or(odd(0, *state))?,
        contactor: bit(1, *contactor)?,
        enable: bit(2, *enable)?,
        feedback: bit(3, *feedback)?,
    })
}
