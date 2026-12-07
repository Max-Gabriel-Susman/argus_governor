//! RTU on the wire: when a frame starts and ends, from the silences between
//! characters (the serial line specification, section 2.5.1.1).
//!
//! A frame ends after 3.5 character times with nothing on the line, and a
//! silence of more than 1.5 character times inside one makes it incomplete,
//! to be dropped. Above 19200 baud the specification fixes the two at 750 us
//! and 1.75 ms, since a UART's interrupts at those rates would come too close
//! together to time a fraction of a character.
//!
//! [`Receiver`] keeps no clock of its own: whoever drives the UART gives it
//! each byte with the time it arrived, in nanoseconds from any start, and
//! asks it with [`Receiver::poll`] whether a frame has ended. A UART with a
//! FIFO hands bytes over in batches, so [`Receiver::batch`] works back from
//! when the batch was read, and why (the FIFO's trigger level reached, or its
//! timeout), to when each byte arrived. Frames that break the timing, run
//! past the longest frame, carry a line error or fail their CRC are dropped,
//! and each drop is reported, so the driver can count them.

use super::{MAX_ADU, MIN_ADU, crc};

/// RTU's frames always carry 8 data bits; the parity and stop bits vary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parity {
    None,
    Even,
    Odd,
}

/// A serial line's character: 8 data bits, its parity and its stop bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub baud: u32,
    pub parity: Parity,
    /// 1 or 2.
    pub stop_bits: u8,
}

impl Format {
    /// RTU's default character: even parity and one stop bit (8E1).
    pub const fn rtu(baud: u32) -> Self {
        Self {
            baud,
            parity: Parity::Even,
            stop_bits: 1,
        }
    }

    /// The bits a character takes on the wire: start, 8 data, the parity
    /// bit if there is one, and the stop bits. 11 for RTU's 8E1 and 8N2.
    pub const fn bits(&self) -> u32 {
        let parity = match self.parity {
            Parity::None => 0,
            Parity::Even | Parity::Odd => 1,
        };
        1 + 8 + parity + self.stop_bits as u32
    }

    /// Whether the specification allows it: a parity bit, or two stop bits
    /// in its place, so every character is 11 bits.
    pub const fn is_rtu(&self) -> bool {
        self.bits() == 11
    }
}

/// The highest rate at which the silences are counted in characters.
pub const FIXED_ABOVE: u32 = 19_200;

/// The gaps that matter on a line, in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// One character's time on the wire.
    pub char_ns: u64,
    /// The longest silence allowed inside a frame: 1.5 characters, or
    /// 750 us above 19200 baud.
    pub inter_char_ns: u64,
    /// The silence that ends a frame, and that must pass before a frame is
    /// sent: 3.5 characters, or 1.75 ms above 19200 baud.
    pub inter_frame_ns: u64,
}

impl Timing {
    pub const fn new(format: Format) -> Self {
        let baud = if format.baud == 0 { 1 } else { format.baud } as u64;
        let bits = format.bits() as u64;
        // Rounded up, so a gap is never counted shorter than it is.
        let char_ns = (bits * 1_000_000_000).div_ceil(baud);
        let (inter_char_ns, inter_frame_ns) = if format.baud > FIXED_ABOVE {
            (750_000, 1_750_000)
        } else {
            ((3 * char_ns).div_ceil(2), (7 * char_ns).div_ceil(2))
        };
        Self {
            char_ns,
            inter_char_ns,
            inter_frame_ns,
        }
    }
}

/// How a FIFO's batch came to be read, which says when its last byte came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// The FIFO reached its trigger level: the last byte arrived just now.
    Trigger,
    /// The FIFO's timeout: nothing arrived for 4 character times with bytes
    /// waiting (the 16550's character timeout), so the last byte arrived 4
    /// characters before the read.
    Timeout,
    /// Polled, or a UART without a FIFO: each byte is read as it arrives.
    Now,
}

/// The 16550's character timeout, in characters.
pub const TIMEOUT_CHARS: u64 = 4;

/// Why a frame was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// A silence of more than 1.5 characters (or 750 us) inside it.
    Gap,
    /// More bytes than the longest frame.
    TooLong,
    /// Fewer than the shortest frame: an address, a function and a CRC.
    TooShort,
    /// A parity, framing or overrun error, or a break, on one of its bytes.
    LineError,
    /// Its CRC isn't the one its bytes give.
    Crc,
}

/// What [`Receiver::poll`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// A whole frame with a good CRC: the address, the PDU, and when its
    /// last byte arrived, which is when it came off the wire (it ends 3.5
    /// characters later, when the silence says so).
    Frame {
        address: u8,
        pdu: &'a [u8],
        last_ns: u64,
    },
    Dropped(Dropped),
}

/// Counts of what the receiver has seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub frames: u32,
    pub gaps: u32,
    pub too_long: u32,
    pub too_short: u32,
    pub line_errors: u32,
    pub crc: u32,
}

impl Counts {
    /// Every frame dropped, for whatever reason.
    pub fn dropped(&self) -> u32 {
        self.gaps
            .saturating_add(self.too_long)
            .saturating_add(self.too_short)
            .saturating_add(self.line_errors)
            .saturating_add(self.crc)
    }
}

/// The frame being received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Nothing since the last frame ended.
    Idle,
    /// A frame is coming in.
    Receiving,
    /// The frame coming in is already lost, for this reason; the rest of it
    /// is ignored until the line falls silent.
    Lost(Dropped),
}

/// Frames out of timed bytes. See the module's documentation.
pub struct Receiver {
    timing: Timing,
    buf: [u8; MAX_ADU],
    len: usize,
    state: State,
    /// When the last byte arrived, or the last frame of ours left.
    last_ns: Option<u64>,
    /// Frames that ended, waiting for [`Receiver::poll`] to hand them over,
    /// oldest at `head`: a byte can end one, and the poll after it another.
    ended: [Option<Ended>; QUEUE],
    done: [[u8; MAX_ADU]; QUEUE],
    head: usize,
    counts: Counts,
}

/// Frames ended and not yet handed over: a driver that polls after each
/// byte or batch never has more than two.
const QUEUE: usize = 2;

/// How the frame that ended went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Frame { len: usize, last_ns: u64 },
    Dropped(Dropped),
}

impl Receiver {
    pub const fn new(timing: Timing) -> Self {
        Self {
            timing,
            buf: [0; MAX_ADU],
            len: 0,
            state: State::Idle,
            last_ns: None,
            ended: [None; QUEUE],
            done: [[0; MAX_ADU]; QUEUE],
            head: 0,
            counts: Counts {
                frames: 0,
                gaps: 0,
                too_long: 0,
                too_short: 0,
                line_errors: 0,
                crc: 0,
            },
        }
    }

    pub fn timing(&self) -> Timing {
        self.timing
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// A byte that arrived at `at_ns`, read as it came.
    pub fn push(&mut self, byte: u8, at_ns: u64) {
        self.take(byte, at_ns, false);
    }

    /// A byte that arrived at `at_ns` with a parity, framing or overrun
    /// error, or a break: the frame it belongs to is lost.
    pub fn push_error(&mut self, byte: u8, at_ns: u64) {
        self.take(byte, at_ns, true);
    }

    /// Bytes a FIFO handed over at once, read at `read_ns`. `errors` says
    /// which carried a line error, if any did (bit n for byte n of the first
    /// 32; the 16550 flags only the byte at the FIFO's head, so a driver
    /// reads them one at a time while its line status says there's an
    /// error). Their arrival times are worked back from `how`: back to back,
    /// ending at the read or, after a timeout, 4 characters before it, and
    /// never before the byte before them.
    pub fn batch(&mut self, bytes: &[u8], read_ns: u64, how: Arrival, errors: u32) {
        let Some(n) = (bytes.len() as u64).checked_sub(1) else {
            return;
        };
        let char_ns = self.timing.char_ns;
        let last = match how {
            Arrival::Trigger | Arrival::Now => read_ns,
            Arrival::Timeout => read_ns.saturating_sub(TIMEOUT_CHARS * char_ns),
        };
        let mut first = last.saturating_sub(n.saturating_mul(char_ns));
        if let Some(previous) = self.last_ns {
            // The FIFO holds bytes in order: the first of this batch came at
            // least a character after the last one before it.
            first = first.max(previous.saturating_add(char_ns));
        }
        for (i, &byte) in bytes.iter().enumerate() {
            let at = first.saturating_add((i as u64).saturating_mul(char_ns));
            let error = i < 32 && errors & (1 << i) != 0;
            self.take(byte, at, error);
        }
    }

    /// Our own frame finished leaving at `at_ns`: the next must wait the
    /// inter-frame silence after it too.
    pub fn sent(&mut self, at_ns: u64) {
        self.end_if_silent(at_ns);
        self.last_ns = Some(self.last_ns.map_or(at_ns, |last| last.max(at_ns)));
    }

    /// When the line will have been silent long enough to send a frame, or
    /// None if it already has, as far as the receiver knows.
    pub fn quiet_at(&self) -> Option<u64> {
        self.last_ns
            .map(|last| last.saturating_add(self.timing.inter_frame_ns))
    }

    /// Whether a frame may be sent at `now_ns`: nothing in the last 3.5
    /// characters, and no frame coming in.
    pub fn may_send(&self, now_ns: u64) -> bool {
        self.quiet_at().is_none_or(|at| now_ns >= at)
    }

    /// When [`poll`](Self::poll) will next have something to hand over,
    /// for a driver arming a timer.
    pub fn deadline(&self) -> Option<u64> {
        if self.ended[self.head].is_some() {
            return Some(0);
        }
        match self.state {
            State::Idle => None,
            _ => self.quiet_at(),
        }
    }

    /// What has ended by `now_ns`: a frame, or the reason one was dropped.
    pub fn poll(&mut self, now_ns: u64) -> Option<Event<'_>> {
        self.end_if_silent(now_ns);
        let slot = self.head;
        let ended = self.ended[slot].take()?;
        self.head = (slot + 1) % QUEUE;
        match ended {
            Ended::Frame { len, last_ns } => {
                let frame = &self.done[slot][..len];
                Some(Event::Frame {
                    address: frame[0],
                    pdu: &frame[1..len - 2],
                    last_ns,
                })
            }
            Ended::Dropped(why) => Some(Event::Dropped(why)),
        }
    }

    fn take(&mut self, byte: u8, at_ns: u64, error: bool) {
        // Bytes are taken in order; a time before the last is taken as the
        // last, so a clock read out of order can't open a false gap.
        let at_ns = self.last_ns.map_or(at_ns, |last| at_ns.max(last));
        self.end_if_silent(at_ns);
        match self.state {
            State::Idle => {
                self.state = State::Receiving;
                self.len = 0;
            }
            State::Receiving => {
                let gap = self.last_ns.map_or(0, |last| at_ns - last);
                if gap > self.timing.inter_char_ns {
                    self.state = State::Lost(Dropped::Gap);
                }
            }
            State::Lost(_) => {}
        }
        if error && self.state == State::Receiving {
            self.state = State::Lost(Dropped::LineError);
        }
        if self.state == State::Receiving {
            if self.len == MAX_ADU {
                self.state = State::Lost(Dropped::TooLong);
            } else {
                self.buf[self.len] = byte;
                self.len += 1;
            }
        }
        self.last_ns = Some(at_ns);
    }

    /// Ends the frame coming in if the line has been silent for the
    /// inter-frame time by `now_ns`.
    fn end_if_silent(&mut self, now_ns: u64) {
        let Some(last) = self.last_ns else { return };
        if self.state == State::Idle || now_ns < last.saturating_add(self.timing.inter_frame_ns) {
            return;
        }
        let ended = match self.state {
            State::Idle => return,
            State::Lost(why) => Ended::Dropped(why),
            State::Receiving if self.len < MIN_ADU => Ended::Dropped(Dropped::TooShort),
            State::Receiving => {
                let (body, sent) = self.buf[..self.len].split_at(self.len - 2);
                if u16::from_le_bytes([sent[0], sent[1]]) == crc(body) {
                    Ended::Frame {
                        len: self.len,
                        last_ns: last,
                    }
                } else {
                    Ended::Dropped(Dropped::Crc)
                }
            }
        };
        let counts = &mut self.counts;
        let count = match ended {
            Ended::Frame { .. } => &mut counts.frames,
            Ended::Dropped(Dropped::Gap) => &mut counts.gaps,
            Ended::Dropped(Dropped::TooLong) => &mut counts.too_long,
            Ended::Dropped(Dropped::TooShort) => &mut counts.too_short,
            Ended::Dropped(Dropped::LineError) => &mut counts.line_errors,
            Ended::Dropped(Dropped::Crc) => &mut counts.crc,
        };
        *count = count.saturating_add(1);
        // Queued behind any not yet handed over. With the queue full, the
        // oldest goes: the driver polls after each read, so it's lost only
        // if it can't keep up.
        let tail = if self.ended[self.head].is_none() {
            self.head
        } else {
            let next = (self.head + 1) % QUEUE;
            if self.ended[next].is_none() {
                next
            } else {
                let oldest = self.head;
                self.head = next;
                oldest
            }
        };
        if let Ended::Frame { len, .. } = ended {
            self.done[tail][..len].copy_from_slice(&self.buf[..len]);
        }
        self.ended[tail] = Some(ended);
        self.state = State::Idle;
        self.len = 0;
    }
}

#[cfg(test)]
mod tests;
