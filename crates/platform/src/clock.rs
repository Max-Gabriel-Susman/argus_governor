//! The time base: which counter is the clock, at what frequency, and what
//! wakes the CPU when a timer is due. Pure rules, so every path is tested
//! here, whatever the machine running the tests has.
//!
//! The clock is the TSC when it's invariant (CPUID leaf 0x8000_0007, EDX bit
//! 8: one rate in every power and performance state) and its frequency is
//! known: from CPUID leaf 0x15 (the core crystal clock times a ratio), or
//! measured against the HPET where the leaf gives none. Otherwise it's the
//! HPET's counter, if that is 64 bits wide. Otherwise there is no clock the
//! node can trust, and it refuses to run rather than keep time badly.
//!
//! Wake-ups come from the local APIC timer: in TSC-deadline mode where the
//! CPU has it and the clock is the TSC (a deadline is a TSC value), in
//! one-shot mode otherwise, counting at the frequency measured against the
//! HPET or the TSC.
//!
//! On the box, leaf 0x15 should give 19.2 MHz times 249/3, so 1,593.6 MHz.
//! QEMU gives zeros there, its Denverton-v2 model has no invariant TSC, and
//! TCG offers neither TSC-deadline mode nor x2APIC, so QEMU under TCG runs
//! the HPET clock with one-shot wake-ups. [`Limits`] lets a QEMU run turn
//! paths off (and, under TCG, treat the TSC as invariant) to check the rest.

use core::fmt;

/// The tick rate of the time the kernel hands to Embassy: microseconds.
pub const TICK_HZ: u64 = 1_000_000;

/// `count` ticks at `from_hz` in ticks at `to_hz`, rounded down, saturating
/// at `u64::MAX`.
pub fn scale(count: u64, from_hz: u64, to_hz: u64) -> u64 {
    let scaled = u128::from(count) * u128::from(to_hz) / u128::from(from_hz.max(1));
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// As [`scale`], rounded up: for deadlines, which may fire late but never
/// early.
pub fn scale_up(count: u64, from_hz: u64, to_hz: u64) -> u64 {
    let from = u128::from(from_hz.max(1));
    let scaled = (u128::from(count) * u128::from(to_hz)).div_ceil(from);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// The TSC value at which to arm a TSC-deadline timer for `at`
/// microseconds, on a TSC running at `clock_hz`: rounded up, so it never
/// fires early. `u64::MAX` (nothing waiting) gives 0, which disarms the
/// timer; a deadline already passed gives 1, which fires at once.
pub fn deadline(at: u64, clock_hz: u64) -> u64 {
    if at == u64::MAX {
        0
    } else {
        scale_up(at, TICK_HZ, clock_hz).max(1)
    }
}

/// The initial count for a one-shot APIC timer counting at `apic_hz` to
/// reach `at` microseconds from `now`: rounded up, so it never fires early.
/// `u64::MAX` (nothing waiting) gives 0, which stops the timer; a deadline
/// already passed gives 1, the shortest count. A count runs out at most
/// `u32::MAX` ticks on (about four seconds at 1 GHz); past that the timer
/// fires early, finds nothing due, and is armed again.
pub fn one_shot_count(at: u64, now: u64, apic_hz: u64) -> u32 {
    if at == u64::MAX {
        0
    } else {
        let ticks = scale_up(at.saturating_sub(now), TICK_HZ, apic_hz);
        u32::try_from(ticks).unwrap_or(u32::MAX).max(1)
    }
}

/// The frequency of a counter that advanced `counted` while a reference at
/// `reference_hz` advanced `reference`, to the nearest hertz.
pub fn frequency(counted: u64, reference: u64, reference_hz: u64) -> Option<u64> {
    if reference == 0 {
        return None;
    }
    let reference = u128::from(reference);
    let hz = (u128::from(counted) * u128::from(reference_hz) + reference / 2) / reference;
    u64::try_from(hz).ok()
}

/// How far `measured` is from `expected`, in parts per million.
pub fn ppm(measured: u64, expected: u64) -> i64 {
    if expected == 0 {
        return 0;
    }
    let difference = i128::from(measured) - i128::from(expected);
    (difference * 1_000_000 / i128::from(expected)) as i64
}

/// What two counters advanced by over one measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub subject: u64,
    pub reference: u64,
}

/// Counts how far `subject` advances while `reference` advances by at least
/// `window`. The subject's two reads fall between the reference's first and
/// last, so the error is the time one read takes, against a window of
/// milliseconds. None if the reference hasn't moved `window` after
/// `max_reads` reads: a counter that has stopped, which waiting longer won't
/// fix.
pub fn measure(
    mut reference: impl FnMut() -> u64,
    window: u64,
    mut subject: impl FnMut() -> u64,
    max_reads: u64,
) -> Option<Sample> {
    let start = reference();
    let subject_start = subject();
    let mut reads = 0;
    while reference().wrapping_sub(start) < window {
        reads += 1;
        if reads >= max_reads {
            return None;
        }
        core::hint::spin_loop();
    }
    let subject_end = subject();
    let end = reference();
    Some(Sample {
        subject: subject_end.wrapping_sub(subject_start),
        reference: end.wrapping_sub(start),
    })
}

/// What the CPU and the HPET offer, measured or read at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    /// The TSC's frequency from CPUID leaf 0x15, if it gives one.
    pub leaf_hz: Option<u64>,
    /// Whether the TSC is invariant.
    pub invariant: bool,
    /// Whether the local APIC timer has TSC-deadline mode.
    pub tsc_deadline: bool,
    /// The HPET's counter, if there is a usable one.
    pub hpet: Option<Reference>,
    /// The TSC's frequency measured against the HPET.
    pub measured_tsc_hz: Option<u64>,
    /// The local APIC timer's frequency at divide-by-1, and what it was
    /// measured against.
    pub apic: Option<(u64, Against)>,
}

/// The HPET's counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reference {
    pub hz: u64,
    pub wide: bool,
}

/// What a frequency was measured against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Against {
    Hpet,
    Tsc,
}

/// Paths a QEMU run turns off, from fw_cfg's `opt/governor/time`: words
/// separated by spaces or commas (QEMU reads a comma in `string=` as the
/// start of its next option, so on its command line a comma is doubled, or
/// a space used instead). Only the QEMU image reads it; the box always
/// takes the paths its hardware offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// `hpet-clock`: the HPET is the clock, even with an invariant TSC.
    pub hpet_clock: bool,
    /// `tsc-clock`: treat the TSC as invariant even though CPUID says it
    /// isn't, so a TCG run (whose model has no invariant TSC) can check the
    /// TSC clock. The time it keeps is right only while the TSC's rate
    /// holds, which under QEMU it does.
    pub tsc_clock: bool,
    /// `one-shot`: one-shot wake-ups, even with TSC-deadline mode.
    pub one_shot: bool,
    /// `xapic`: the APIC stays in xAPIC mode, even with x2APIC.
    pub xapic: bool,
}

impl Limits {
    /// The limits `text` names. An unknown word is an error, so a typo in a
    /// test doesn't quietly check the default path instead.
    pub fn parse(text: &str) -> Result<Self, &str> {
        let mut limits = Self::default();
        let words = text.split(|c: char| c == ',' || c.is_whitespace());
        for word in words.filter(|w| !w.is_empty()) {
            match word {
                "hpet-clock" => limits.hpet_clock = true,
                "tsc-clock" => limits.tsc_clock = true,
                "one-shot" => limits.one_shot = true,
                "xapic" => limits.xapic = true,
                unknown => return Err(unknown),
            }
        }
        Ok(limits)
    }
}

/// The clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// The TSC, at `hz`, from leaf 0x15 or as measured.
    Tsc { hz: u64, from_leaf: bool },
    /// The HPET's 64-bit counter.
    Hpet { hz: u64 },
}

impl Clock {
    pub fn hz(&self) -> u64 {
        match *self {
            Self::Tsc { hz, .. } | Self::Hpet { hz } => hz,
        }
    }
}

/// What wakes the CPU for a timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The APIC timer in TSC-deadline mode.
    TscDeadline,
    /// The APIC timer in one-shot mode, counting at `hz`.
    OneShot { hz: u64 },
}

/// The time base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub clock: Clock,
    pub wake: Wake,
}

/// Why there's no time base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoTime {
    /// No invariant TSC with a known frequency, and no 64-bit HPET.
    Clock,
    /// One-shot wake-ups are needed and the APIC timer's frequency couldn't
    /// be measured.
    Wake,
}

impl fmt::Display for NoTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Clock => "no clock: the TSC isn't invariant or its frequency is unknown, and there's no 64-bit HPET",
            Self::Wake => "no wake-ups: the local APIC timer's frequency couldn't be measured",
        })
    }
}

/// Picks the time base from `facts`, within `limits`.
pub fn choose(facts: &Facts, limits: &Limits) -> Result<Plan, NoTime> {
    let tsc_usable = (facts.invariant || limits.tsc_clock) && !limits.hpet_clock;
    let clock = match (facts.leaf_hz, facts.measured_tsc_hz, facts.hpet) {
        (Some(hz), _, _) if tsc_usable => Clock::Tsc {
            hz,
            from_leaf: true,
        },
        (None, Some(hz), _) if tsc_usable => Clock::Tsc {
            hz,
            from_leaf: false,
        },
        (_, _, Some(Reference { hz, wide: true })) => Clock::Hpet { hz },
        _ => return Err(NoTime::Clock),
    };
    let tsc_clock = matches!(clock, Clock::Tsc { .. });
    let wake = if tsc_clock && facts.tsc_deadline && !limits.one_shot {
        Wake::TscDeadline
    } else {
        match facts.apic {
            Some((hz, _)) if hz > 0 => Wake::OneShot { hz },
            _ => return Err(NoTime::Wake),
        }
    };
    Ok(Plan { clock, wake })
}

/// A frequency in MHz to the kHz, as "1593.600 MHz".
pub struct Mhz(pub u64);

impl fmt::Display for Mhz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let khz = (self.0 + 500) / 1000;
        write!(f, "{}.{:03} MHz", khz / 1000, khz % 1000)
    }
}

/// The boot log's time line: what was found, both TSC frequencies where
/// there are two, and what was chosen.
pub struct Report<'a> {
    pub facts: &'a Facts,
    pub limits: &'a Limits,
    pub plan: &'a Plan,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Report {
            facts,
            limits,
            plan,
        } = *self;
        f.write_str("Time: ")?;
        match facts.leaf_hz {
            Some(hz) => write!(f, "CPUID leaf 0x15 gives the TSC {}", Mhz(hz))?,
            None => f.write_str("CPUID leaf 0x15 gives no TSC frequency")?,
        }
        match (facts.hpet, facts.measured_tsc_hz) {
            (Some(hpet), Some(measured)) => {
                write!(
                    f,
                    "; the HPET ({}, {}-bit) measures it at {}",
                    Mhz(hpet.hz),
                    if hpet.wide { 64 } else { 32 },
                    Mhz(measured)
                )?;
                if let Some(leaf) = facts.leaf_hz {
                    write!(f, ", {} ppm from the leaf's", ppm(measured, leaf))?;
                }
            }
            (Some(hpet), None) => write!(f, "; the HPET ({}) couldn't measure it", Mhz(hpet.hz))?,
            (None, _) => f.write_str("; there's no HPET to measure it against")?,
        }
        match (facts.invariant, limits.tsc_clock) {
            (true, _) => f.write_str("; the TSC is invariant")?,
            (false, false) => f.write_str("; the TSC isn't invariant")?,
            (false, true) => f.write_str(
                "; the TSC isn't invariant, but the tsc-clock test option treats it as if it were",
            )?,
        }
        match plan.clock {
            Clock::Tsc { hz, from_leaf } => write!(
                f,
                ". The clock is the TSC at {}, {}",
                Mhz(hz),
                if from_leaf {
                    "from leaf 0x15"
                } else {
                    "as measured"
                }
            )?,
            Clock::Hpet { hz } => {
                write!(f, ". The clock is the HPET at {}", Mhz(hz))?;
                if limits.hpet_clock && facts.invariant {
                    f.write_str(", by the hpet-clock test option")?;
                }
            }
        }
        match plan.wake {
            Wake::TscDeadline => {
                f.write_str("; wake-ups come from the local APIC timer in TSC-deadline mode")
            }
            Wake::OneShot { hz } => {
                write!(
                    f,
                    "; wake-ups come from the local APIC timer in one-shot mode at {}",
                    Mhz(hz)
                )?;
                if let Some((_, against)) = facts.apic {
                    f.write_str(match against {
                        Against::Hpet => ", measured against the HPET",
                        Against::Tsc => ", measured against the TSC",
                    })?;
                }
                if limits.one_shot && facts.tsc_deadline {
                    f.write_str(", by the one-shot test option")?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const HPET: Reference = Reference {
        hz: 100_000_000,
        wide: true,
    };

    /// The box as its datasheets describe it: 19.2 MHz times 249/3, an
    /// invariant TSC, TSC-deadline mode, a 19.2 MHz HPET.
    fn the_box() -> Facts {
        Facts {
            leaf_hz: Some(1_593_600_000),
            invariant: true,
            tsc_deadline: true,
            hpet: Some(Reference {
                hz: 19_200_000,
                wide: true,
            }),
            measured_tsc_hz: Some(1_593_605_000),
            apic: Some((19_200_000, Against::Hpet)),
        }
    }

    /// QEMU under TCG with Denverton-v2.
    fn tcg() -> Facts {
        Facts {
            leaf_hz: None,
            invariant: false,
            tsc_deadline: false,
            hpet: Some(HPET),
            measured_tsc_hz: Some(2_994_123_000),
            apic: Some((1_000_000_000, Against::Hpet)),
        }
    }

    fn none() -> Limits {
        Limits::default()
    }

    #[test]
    fn the_box_takes_the_tsc_from_leaf_0x15_with_deadlines() {
        let plan = choose(&the_box(), &none()).unwrap();
        assert_eq!(
            plan,
            Plan {
                clock: Clock::Tsc {
                    hz: 1_593_600_000,
                    from_leaf: true
                },
                wake: Wake::TscDeadline
            }
        );
    }

    #[test]
    fn without_the_leaf_the_measured_frequency_is_used() {
        let facts = Facts {
            leaf_hz: None,
            ..the_box()
        };
        let plan = choose(&facts, &none()).unwrap();
        assert_eq!(
            plan.clock,
            Clock::Tsc {
                hz: 1_593_605_000,
                from_leaf: false
            }
        );
    }

    #[test]
    fn tcg_takes_the_hpet_and_one_shot_wake_ups() {
        let plan = choose(&tcg(), &none()).unwrap();
        assert_eq!(
            plan,
            Plan {
                clock: Clock::Hpet { hz: 100_000_000 },
                wake: Wake::OneShot { hz: 1_000_000_000 }
            }
        );
    }

    #[test]
    fn deadlines_need_the_tsc_to_be_the_clock() {
        // KVM's Denverton-v2: TSC-deadline mode, but no invariant TSC.
        let facts = Facts {
            tsc_deadline: true,
            ..tcg()
        };
        let plan = choose(&facts, &none()).unwrap();
        assert_eq!(plan.clock, Clock::Hpet { hz: 100_000_000 });
        assert_eq!(plan.wake, Wake::OneShot { hz: 1_000_000_000 });
    }

    #[test]
    fn the_test_options_turn_each_path_off() {
        let hpet = Limits {
            hpet_clock: true,
            ..none()
        };
        let plan = choose(&the_box(), &hpet).unwrap();
        assert_eq!(plan.clock, Clock::Hpet { hz: 19_200_000 });
        assert_eq!(plan.wake, Wake::OneShot { hz: 19_200_000 });

        let one_shot = Limits {
            one_shot: true,
            ..none()
        };
        let plan = choose(&the_box(), &one_shot).unwrap();
        assert!(matches!(plan.clock, Clock::Tsc { .. }));
        assert_eq!(plan.wake, Wake::OneShot { hz: 19_200_000 });

        let tsc = Limits {
            tsc_clock: true,
            ..none()
        };
        let plan = choose(&tcg(), &tsc).unwrap();
        assert_eq!(
            plan.clock,
            Clock::Tsc {
                hz: 2_994_123_000,
                from_leaf: false
            }
        );
        assert_eq!(plan.wake, Wake::OneShot { hz: 1_000_000_000 });
    }

    #[test]
    fn with_nothing_trustworthy_there_is_no_clock() {
        // A TSC that isn't invariant and an HPET too narrow to be a clock.
        let narrow = Facts {
            hpet: Some(Reference {
                hz: 14_318_180,
                wide: false,
            }),
            ..tcg()
        };
        assert_eq!(choose(&narrow, &none()), Err(NoTime::Clock));
        // An invariant TSC whose frequency nothing can give or measure.
        let unknown = Facts {
            leaf_hz: None,
            measured_tsc_hz: None,
            hpet: None,
            ..the_box()
        };
        assert_eq!(choose(&unknown, &none()), Err(NoTime::Clock));
        // No TSC-deadline mode and no measured APIC timer.
        let no_apic = Facts {
            apic: None,
            ..tcg()
        };
        assert_eq!(choose(&no_apic, &none()), Err(NoTime::Wake));
        let zero = Facts {
            apic: Some((0, Against::Hpet)),
            ..tcg()
        };
        assert_eq!(choose(&zero, &none()), Err(NoTime::Wake));
    }

    #[test]
    fn limits_parse_and_refuse_unknown_words() {
        assert_eq!(Limits::parse(""), Ok(none()));
        assert_eq!(
            Limits::parse(" one-shot,xapic  hpet-clock\n"),
            Ok(Limits {
                one_shot: true,
                xapic: true,
                hpet_clock: true,
                ..none()
            })
        );
        assert_eq!(Limits::parse("hpet-clock,oneshot"), Err("oneshot"));
    }

    #[test]
    fn the_report_logs_both_frequencies() {
        let facts = the_box();
        let plan = choose(&facts, &none()).unwrap();
        let line = format!(
            "{}",
            Report {
                facts: &facts,
                limits: &none(),
                plan: &plan
            }
        );
        assert_eq!(
            line,
            "Time: CPUID leaf 0x15 gives the TSC 1593.600 MHz; the HPET (19.200 MHz, 64-bit) \
             measures it at 1593.605 MHz, 3 ppm from the leaf's; the TSC is invariant. The \
             clock is the TSC at 1593.600 MHz, from leaf 0x15; wake-ups come from the local \
             APIC timer in TSC-deadline mode"
        );

        let facts = tcg();
        let plan = choose(&facts, &none()).unwrap();
        let line = format!(
            "{}",
            Report {
                facts: &facts,
                limits: &none(),
                plan: &plan
            }
        );
        assert_eq!(
            line,
            "Time: CPUID leaf 0x15 gives no TSC frequency; the HPET (100.000 MHz, 64-bit) \
             measures it at 2994.123 MHz; the TSC isn't invariant. The clock is the HPET at \
             100.000 MHz; wake-ups come from the local APIC timer in one-shot mode at \
             1000.000 MHz, measured against the HPET"
        );
    }

    #[test]
    fn measuring_counts_the_subject_over_the_window() {
        // A reference that steps 10 a read and a subject that steps 3.
        let mut r = 0u64;
        let mut s = u64::MAX - 5;
        let sample = measure(
            || {
                r += 10;
                r
            },
            1000,
            || {
                s = s.wrapping_add(3);
                s
            },
            10_000,
        )
        .unwrap();
        assert_eq!(sample.subject, 3, "two reads, across the wrap");
        // From the first read (10) to the one past the window (1020).
        assert_eq!(sample.reference, 1010);
        assert_eq!(frequency(3000, 1010, 100), Some(297));
    }

    #[test]
    fn a_stopped_reference_gives_no_measurement() {
        assert_eq!(measure(|| 7, 1000, || 0, 10_000), None);
    }

    #[test]
    fn frequencies_and_ppm() {
        // 10 ms of a 100 MHz HPET against 15,936,000 TSC ticks.
        assert_eq!(
            frequency(15_936_000, 1_000_000, 100_000_000),
            Some(1_593_600_000)
        );
        assert_eq!(frequency(1, 0, 100), None);
        assert_eq!(frequency(2, 3, 1), Some(1), "to the nearest hertz");
        assert_eq!(frequency(1, 3, 1), Some(0), "to the nearest hertz");
        assert_eq!(ppm(1_000_001_000, 1_000_000_000), 1);
        assert_eq!(ppm(999_000_000, 1_000_000_000), -1000);
        assert_eq!(format!("{}", Mhz(19_200_000)), "19.200 MHz");
        assert_eq!(format!("{}", Mhz(1_593_599_600)), "1593.600 MHz");
    }

    #[test]
    fn scaling() {
        assert_eq!(scale(100_000_000, 100_000_000, TICK_HZ), 1_000_000);
        assert_eq!(scale(1, 3, 1), 0);
        assert_eq!(scale_up(1, 3, 1), 1);
        assert_eq!(scale(u64::MAX, 1, 2), u64::MAX, "saturates");
        assert_eq!(scale_up(u64::MAX, 1, 2), u64::MAX, "saturates");
    }

    #[test]
    fn arming() {
        // The box's TSC: 1,593.6 ticks a microsecond, rounded up.
        assert_eq!(deadline(1, 1_593_600_000), 1594);
        assert_eq!(deadline(100_000, 1_593_600_000), 159_360_000);
        assert_eq!(deadline(u64::MAX, 1_593_600_000), 0, "disarms");
        assert_eq!(deadline(0, 1_593_600_000), 1, "a passed deadline fires");
        assert_eq!(one_shot_count(1_100, 1_000, 996_000_000), 99_600);
        assert_eq!(one_shot_count(1, 0, 1_500_000), 2, "1.5 ticks, rounded up");
        assert_eq!(one_shot_count(u64::MAX, 0, 996_000_000), 0, "stops");
        assert_eq!(
            one_shot_count(5, 9, 996_000_000),
            1,
            "a passed deadline fires"
        );
        assert_eq!(one_shot_count(9, 9, 996_000_000), 1, "a due deadline fires");
        assert_eq!(
            one_shot_count(10_000_000, 0, 996_000_000),
            u32::MAX,
            "ten seconds on, the longest count, and armed again"
        );
    }

    proptest! {
        #[test]
        fn scaling_keeps_order_and_rounds_the_right_way(
            a in any::<u64>(), b in any::<u64>(),
            from in 1u64..=10_000_000_000, to in 1u64..=10_000_000_000,
        ) {
            let (low, high) = (a.min(b), a.max(b));
            prop_assert!(scale(low, from, to) <= scale(high, from, to));
            prop_assert!(scale_up(low, from, to) <= scale_up(high, from, to));
            let down = scale(a, from, to);
            let up = scale_up(a, from, to);
            prop_assert!(down <= up && up - down <= 1);
            // A deadline in microseconds, armed in counter ticks rounded up,
            // reads as due when the counter gets there: the clock, rounding
            // down, gives back at least the deadline. Otherwise a timer would
            // fire, find nothing due, and be armed again for the same tick.
            if up < u64::MAX {
                prop_assert!(scale(up, to, from) >= a);
            }
        }

        #[test]
        fn timers_never_fire_early(
            at in 0u64..u64::MAX, now in any::<u64>(), wait in 0u64..10_000_000,
            hz in 1_000_000u64..=10_000_000_000,
        ) {
            // A TSC deadline, read back as microseconds, is at or after the
            // deadline, and never 0, which would disarm a waiting timer.
            let tsc = deadline(at, hz);
            prop_assert!(tsc >= 1);
            if tsc < u64::MAX {
                prop_assert!(scale(tsc, hz, TICK_HZ) >= at);
            }
            // A one-shot count never stops a waiting timer, and unless it is
            // clamped it covers the whole wait.
            // Waits of up to ten seconds, where rounding matters, as well as
            // any deadline at all.
            for (at, now) in [(at, now), (now.saturating_add(wait).min(u64::MAX - 1), now)] {
                let count = one_shot_count(at, now, hz);
                prop_assert!(count >= 1);
                if count < u32::MAX {
                    prop_assert!(scale(u64::from(count), hz, TICK_HZ) >= at.saturating_sub(now));
                }
            }
        }
    }
}
