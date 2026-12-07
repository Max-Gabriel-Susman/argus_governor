//! The HPET's main counter, the reference the TSC and the local APIC timer
//! are measured against, and the clock where the TSC can't be one.
//!
//! From the IA-PC HPET (High Precision Event Timers) Specification, revision
//! 1.0a, section 2.3: the general capabilities register at offset 0x0 gives
//! the counter's period in femtoseconds (bits 63:32) and whether the counter
//! is 64 bits wide (COUNT_SIZE_CAP, bit 13); the general configuration
//! register at 0x10 starts the counter (ENABLE_CNF, bit 0); the main counter
//! is at 0xF0. The node uses none of the HPET's timers, only its counter, so
//! the legacy replacement bit (LEG_RT_CNF) stays as the firmware set it.

/// Register offsets.
pub const CAPABILITIES: u64 = 0x00;
pub const CONFIGURATION: u64 = 0x10;
pub const MAIN_COUNTER: u64 = 0xF0;

/// In the capabilities register.
const COUNT_SIZE_CAP: u64 = 1 << 13;
/// In the configuration register.
const ENABLE_CNF: u64 = 1 << 0;

/// The specification's limit on the period: 100 ns, so at least 10 MHz.
const MAX_PERIOD_FS: u64 = 100_000_000;
const FS_PER_S: u128 = 1_000_000_000_000_000;

/// How the HPET's 64-bit registers are reached.
pub trait Registers {
    fn read(&mut self, offset: u64) -> u64;
    fn write(&mut self, offset: u64, value: u64);
}

/// The registers at `base`, identity-mapped and uncached.
pub struct Mmio {
    base: u64,
}

impl Mmio {
    /// # Safety
    ///
    /// `base` must be the HPET's address from its ACPI table, mapped
    /// uncached, and nothing else may write the HPET while this exists.
    pub unsafe fn new(base: u64) -> Self {
        Self { base }
    }
}

impl Registers for Mmio {
    fn read(&mut self, offset: u64) -> u64 {
        // SAFETY: new()'s contract. The specification allows 64-bit reads of
        // the main counter, which give all 64 bits at once.
        unsafe { core::ptr::read_volatile((self.base + offset) as usize as *const u64) }
    }

    fn write(&mut self, offset: u64, value: u64) {
        // SAFETY: new()'s contract.
        unsafe { core::ptr::write_volatile((self.base + offset) as usize as *mut u64, value) }
    }
}

/// Why the HPET can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The period is 0 or longer than the specification allows, as a
    /// register that reads all ones or all zeros would give.
    Period(u64),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Period(fs) => write!(
                f,
                "the HPET gives a period of {fs} fs, outside the 1 to {MAX_PERIOD_FS} fs it may have"
            ),
        }
    }
}

/// The HPET's main counter.
pub struct Hpet<R: Registers> {
    regs: R,
    period_fs: u64,
    wide: bool,
}

impl<R: Registers> Hpet<R> {
    /// Reads the capabilities, refusing a period the specification doesn't
    /// allow, and starts the counter if the firmware left it stopped.
    pub fn new(mut regs: R) -> Result<Self, Problem> {
        let capabilities = regs.read(CAPABILITIES);
        let period_fs = capabilities >> 32;
        if period_fs == 0 || period_fs > MAX_PERIOD_FS {
            return Err(Problem::Period(period_fs));
        }
        let configuration = regs.read(CONFIGURATION);
        if configuration & ENABLE_CNF == 0 {
            regs.write(CONFIGURATION, configuration | ENABLE_CNF);
        }
        Ok(Self {
            regs,
            period_fs,
            wide: capabilities & COUNT_SIZE_CAP != 0,
        })
    }

    /// The counter's frequency, rounded to the nearest hertz.
    pub fn hz(&self) -> u64 {
        let period = u128::from(self.period_fs);
        ((FS_PER_S + period / 2) / period) as u64
    }

    /// Whether the counter is 64 bits wide. A 32-bit one wraps within
    /// minutes, so it can measure but not be the clock.
    pub fn is_64bit(&self) -> bool {
        self.wide
    }

    /// The main counter.
    pub fn counter(&mut self) -> u64 {
        self.regs.read(MAIN_COUNTER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        capabilities: u64,
        configuration: u64,
        counter: u64,
        writes: Vec<(u64, u64)>,
    }

    impl Registers for &mut Fake {
        fn read(&mut self, offset: u64) -> u64 {
            match offset {
                CAPABILITIES => self.capabilities,
                CONFIGURATION => self.configuration,
                MAIN_COUNTER => self.counter,
                _ => 0,
            }
        }

        fn write(&mut self, offset: u64, value: u64) {
            self.writes.push((offset, value));
        }
    }

    /// QEMU's HPET: 10 ns, 64 bits, three timers, vendor 0x8086.
    const QEMU: u64 = 10_000_000 << 32 | 0x8086_A201;

    #[test]
    fn qemus_hpet_runs_at_100_mhz_and_is_wide() {
        let mut fake = Fake {
            capabilities: QEMU,
            ..Fake::default()
        };
        let hpet = Hpet::new(&mut fake).unwrap();
        assert_eq!(hpet.hz(), 100_000_000);
        assert!(hpet.is_64bit());
    }

    #[test]
    fn a_14_318_mhz_hpet_rounds_to_the_nearest_hertz() {
        // 69,841,279 fs is the common 14.31818 MHz crystal.
        let mut fake = Fake {
            capabilities: 69_841_279 << 32,
            ..Fake::default()
        };
        let hpet = Hpet::new(&mut fake).unwrap();
        assert_eq!(hpet.hz(), 14_318_180);
        assert!(!hpet.is_64bit(), "bit 13 clear");
    }

    #[test]
    fn a_stopped_counter_is_started_and_a_running_one_left_alone() {
        let mut fake = Fake {
            capabilities: QEMU,
            configuration: 0b10,
            ..Fake::default()
        };
        Hpet::new(&mut fake).unwrap();
        assert_eq!(fake.writes, [(CONFIGURATION, 0b11)], "legacy bit kept");

        let mut fake = Fake {
            capabilities: QEMU,
            configuration: 1,
            ..Fake::default()
        };
        Hpet::new(&mut fake).unwrap();
        assert!(fake.writes.is_empty());
    }

    #[test]
    fn a_period_out_of_range_is_refused_before_anything_is_written() {
        for capabilities in [0, u64::MAX, (MAX_PERIOD_FS + 1) << 32] {
            let mut fake = Fake {
                capabilities,
                ..Fake::default()
            };
            assert!(matches!(Hpet::new(&mut fake), Err(Problem::Period(_))));
            assert!(fake.writes.is_empty());
        }
    }
}
