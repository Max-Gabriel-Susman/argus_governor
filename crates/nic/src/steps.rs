//! Register programs as data: the writes, waits and polls a bring-up takes,
//! run by [`run`] against any [`Registers`] with time passed in through a
//! [`Clock`]. The rules live in the lists, which tests read and run against
//! a model of the device; the I/O is the few lines of `run`.

use core::fmt;

/// A device's registers: 32-bit reads and writes at byte offsets. The kernel's
/// is memory-mapped BAR 0; the tests' is a model of the device.
pub trait Registers {
    fn read(&mut self, offset: u32) -> u32;
    fn write(&mut self, offset: u32, value: u32);

    /// Sets `bits`, keeping the rest.
    fn set(&mut self, offset: u32, bits: u32) {
        let value = self.read(offset);
        self.write(offset, value | bits);
    }

    /// Clears `bits`, keeping the rest.
    fn clear(&mut self, offset: u32, bits: u32) {
        let value = self.read(offset);
        self.write(offset, value & !bits);
    }
}

/// Time, passed in: a monotonic count of microseconds, and a way to let some
/// pass. The kernel's spins on the TSC; the tests' moves a counter and lets
/// the model of the device catch up.
pub trait Clock {
    fn now_us(&mut self) -> u64;
    fn pause_us(&mut self, us: u64);
}

/// One step of a register program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Write {
        offset: u32,
        value: u32,
    },
    Set {
        offset: u32,
        bits: u32,
    },
    Clear {
        offset: u32,
        bits: u32,
    },
    /// Let this much time pass.
    Pause {
        us: u64,
    },
    /// Read until `value & mask == want`, for at most `within_us`.
    Poll {
        offset: u32,
        mask: u32,
        want: u32,
        within_us: u64,
        what: &'static str,
    },
}

/// A poll that never saw what it waited for: what it was, the register and
/// its last value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeout {
    pub what: &'static str,
    pub offset: u32,
    pub last: u32,
}

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} never happened (register {:#07x} read {:#010x})",
            self.what, self.offset, self.last
        )
    }
}

/// How often a poll reads its register again.
pub const POLL_EVERY_US: u64 = 10;

/// Runs `steps` in order, stopping at the first poll that times out.
pub fn run(
    steps: &[Step],
    registers: &mut impl Registers,
    clock: &mut impl Clock,
) -> Result<(), Timeout> {
    for step in steps {
        match *step {
            Step::Write { offset, value } => registers.write(offset, value),
            Step::Set { offset, bits } => registers.set(offset, bits),
            Step::Clear { offset, bits } => registers.clear(offset, bits),
            Step::Pause { us } => clock.pause_us(us),
            Step::Poll {
                offset,
                mask,
                want,
                within_us,
                what,
            } => {
                poll(registers, clock, offset, mask, want, within_us, what)?;
            }
        }
    }
    Ok(())
}

/// Reads `offset` until `value & mask == want`, for at most `within_us`;
/// the value read last, which matched, on success.
pub fn poll(
    registers: &mut impl Registers,
    clock: &mut impl Clock,
    offset: u32,
    mask: u32,
    want: u32,
    within_us: u64,
    what: &'static str,
) -> Result<u32, Timeout> {
    let start = clock.now_us();
    loop {
        let value = registers.read(offset);
        if value & mask == want {
            return Ok(value);
        }
        // Checked after the read, so a deadline of 0 still reads once.
        if clock.now_us().saturating_sub(start) >= within_us {
            return Err(Timeout {
                what,
                offset,
                last: value,
            });
        }
        clock.pause_us(POLL_EVERY_US);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Registers that hold what's written, with one that reads as ready only
    /// after some reads.
    #[derive(Default)]
    pub struct Plain {
        pub values: HashMap<u32, u32>,
        pub writes: Vec<(u32, u32)>,
    }

    impl Registers for Plain {
        fn read(&mut self, offset: u32) -> u32 {
            self.values.get(&offset).copied().unwrap_or(0)
        }
        fn write(&mut self, offset: u32, value: u32) {
            self.writes.push((offset, value));
            self.values.insert(offset, value);
        }
    }

    /// A clock that moves only when paused.
    #[derive(Default)]
    pub struct Counter(pub u64);

    impl Clock for Counter {
        fn now_us(&mut self) -> u64 {
            self.0
        }
        fn pause_us(&mut self, us: u64) {
            self.0 += us;
        }
    }

    #[test]
    fn writes_sets_and_clears_keep_the_other_bits() {
        let mut r = Plain::default();
        r.values.insert(0x10, 0b1010);
        run(
            &[
                Step::Set {
                    offset: 0x10,
                    bits: 0b0001,
                },
                Step::Clear {
                    offset: 0x10,
                    bits: 0b1000,
                },
                Step::Write {
                    offset: 0x20,
                    value: 7,
                },
            ],
            &mut r,
            &mut Counter::default(),
        )
        .unwrap();
        assert_eq!(r.values[&0x10], 0b0011);
        assert_eq!(r.values[&0x20], 7);
    }

    #[test]
    fn a_poll_times_out_after_its_deadline_and_says_what_it_waited_for() {
        let mut r = Plain::default();
        let mut clock = Counter::default();
        let step = Step::Poll {
            offset: 0x8,
            mask: 2,
            want: 2,
            within_us: 1000,
            what: "link up",
        };
        let timeout = run(&[step], &mut r, &mut clock).unwrap_err();
        assert_eq!(timeout.what, "link up");
        assert!(
            (1000..1000 + POLL_EVERY_US).contains(&clock.0),
            "{}",
            clock.0
        );
        assert_eq!(
            timeout.to_string(),
            "link up never happened (register 0x00008 read 0x00000000)"
        );
    }

    #[test]
    fn a_poll_returns_as_soon_as_the_bits_match() {
        let mut r = Plain::default();
        r.values.insert(0x8, 0x2);
        let mut clock = Counter::default();
        assert_eq!(poll(&mut r, &mut clock, 0x8, 2, 2, 0, "x"), Ok(2));
        assert_eq!(clock.0, 0);
    }

    #[test]
    fn pauses_let_the_time_pass() {
        let mut clock = Counter::default();
        run(
            &[Step::Pause { us: 1500 }],
            &mut Plain::default(),
            &mut clock,
        )
        .unwrap();
        assert_eq!(clock.0, 1500);
    }
}
