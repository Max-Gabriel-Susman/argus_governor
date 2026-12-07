//! The kernel's time: the clock embassy-time reads, its timer queue, and the
//! local APIC timer that wakes the CPU when the next timer is due.
//!
//! [`init`] measures what it needs, picks the time base by
//! governor_platform::clock's rules, and programs the APIC timer. After that:
//!
//! - embassy-time asks the driver for [`now`], in microseconds, scaled from
//!   the TSC or the HPET's counter;
//! - a task awaiting a timer calls the driver's `schedule_wake`, which puts
//!   the task in the queue and, if it's now the earliest, arms the APIC
//!   timer for it;
//! - the timer's interrupt only raises a flag for that. The executor's loop
//!   sees it and calls [`service`], which wakes the due tasks and arms the
//!   timer for the next one.
//!
//! With the node running, the same timer also keeps the control step's
//! period ([`control_every`]): its interrupt runs the step itself when one
//! is due, so a task that holds the CPU can't hold the step back. The timer
//! is armed for whichever comes first, the queue's next timer or the next
//! step, and both are kept in atomics that only change with interrupts
//! masked.
//!
//! The queue is touched only from the executor's loop and the tasks it polls,
//! never from an interrupt, so it needs no lock, only a `RefCell`.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use core::task::Waker;

use embassy_time_queue_utils::Queue;
use governor_platform::apic;
use governor_platform::clock::{
    self, Against, Clock, Facts, Limits, NoTime, Plan, Reference, Sample, TICK_HZ, Wake,
};
use governor_platform::cpuid::{self, CpuInfo, Cpuid};
use governor_platform::devices::Devices;
use governor_platform::hpet::{self, Hpet, Registers as _};
use governor_platform::idt::{self, Frame};
use governor_platform::msr;

use crate::interrupts;

// embassy-time is built for microsecond ticks; the scaling here assumes it.
const _: () = assert!(embassy_time_driver::TICK_HZ == TICK_HZ);

/// How long each measurement at boot runs: 10 ms of its reference.
const WINDOWS_PER_SECOND: u64 = 100;
/// Reads of a reference before deciding it has stopped. Under TCG a read of
/// the HPET takes a few microseconds, so this is minutes, not milliseconds.
const MAX_READS: u64 = 100_000_000;

/// The clock, once [`init`] has run: which counter, its frequency, and the
/// HPET's address.
const CLOCK_NONE: u8 = 0;
const CLOCK_TSC: u8 = 1;
const CLOCK_HPET: u8 = 2;
static CLOCK_KIND: AtomicU8 = AtomicU8::new(CLOCK_NONE);
static CLOCK_HZ: AtomicU64 = AtomicU64::new(0);
static HPET_BASE: AtomicU64 = AtomicU64::new(0);

/// How the APIC timer is armed: 0 for TSC deadlines, otherwise the one-shot
/// count's frequency.
static ONE_SHOT_HZ: AtomicU64 = AtomicU64::new(0);

/// Raised by the timer's interrupt, lowered by the executor's loop.
static FIRED: AtomicBool = AtomicBool::new(false);

/// When the queue's next timer is due, in microseconds; `u64::MAX` for none.
static ALARM_US: AtomicU64 = AtomicU64::new(u64::MAX);
/// When the next control step is due, in microseconds; `u64::MAX` while the
/// node isn't running.
static CONTROL_US: AtomicU64 = AtomicU64::new(u64::MAX);
/// The control step's period in microseconds, once [`control_every`] ran.
static CONTROL_PERIOD_US: AtomicU64 = AtomicU64::new(0);

/// Why the time base couldn't be set up.
pub enum Problem {
    NoTime(NoTime),
    /// The HPET's table gave an address whose registers make no sense.
    Hpet(hpet::Problem),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoTime(problem) => problem.fmt(f),
            Self::Hpet(problem) => problem.fmt(f),
        }
    }
}

/// What [`init`] found and chose, for the boot log.
pub struct Setup {
    pub facts: Facts,
    pub plan: Plan,
}

/// Measures the TSC and the APIC timer, picks the time base and programs the
/// APIC timer, with interrupts masked. `limits` come from the QEMU image's
/// fw_cfg, and are all off on the box.
pub fn init(
    devices: &Devices,
    cpu: &CpuInfo<impl Cpuid>,
    limits: &Limits,
) -> Result<Setup, Problem> {
    let mut hpet = match devices.hpet {
        // SAFETY: the address is the HPET table's, mapped uncached by the
        // loader's tables, and only this module uses the HPET.
        Some(base) => Some((
            base,
            Hpet::new(unsafe { hpet::Mmio::new(base) }).map_err(Problem::Hpet)?,
        )),
        None => None,
    };
    let leaf_hz = cpu.tsc().and_then(|leaf| leaf.frequency_hz());

    // The TSC against the HPET, logged whether or not the leaf gave a
    // frequency.
    let measured_tsc_hz = hpet.as_mut().and_then(|(_, hpet)| {
        let hz = hpet.hz();
        let sample = clock::measure(
            || hpet.counter(),
            hz / WINDOWS_PER_SECOND,
            msr::rdtsc,
            MAX_READS,
        )?;
        clock::frequency(sample.subject, sample.reference, hz)
    });

    // The APIC timer, at divide-by-1, against the HPET, or against the TSC
    // where there's no HPET and the leaf gives the TSC's frequency.
    let mut lapic = interrupts::local_apic();
    lapic.free_run();
    let apic = match (hpet.as_mut(), leaf_hz) {
        (Some((_, hpet)), _) => {
            let hz = hpet.hz();
            clock::measure(
                || hpet.counter(),
                hz / WINDOWS_PER_SECOND,
                || u64::from(lapic.counted()),
                MAX_READS,
            )
            .and_then(|Sample { subject, reference }| clock::frequency(subject, reference, hz))
            .map(|hz| (hz, Against::Hpet))
        }
        (None, Some(tsc_hz)) => clock::measure(
            msr::rdtsc,
            tsc_hz / WINDOWS_PER_SECOND,
            || u64::from(lapic.counted()),
            MAX_READS,
        )
        .and_then(|Sample { subject, reference }| clock::frequency(subject, reference, tsc_hz))
        .map(|hz| (hz, Against::Tsc)),
        (None, None) => None,
    };
    lapic.mask_timer();

    let facts = Facts {
        leaf_hz,
        invariant: cpu.has(&cpuid::INVARIANT_TSC),
        tsc_deadline: cpu.has(&cpuid::TSC_DEADLINE),
        hpet: hpet.as_ref().map(|(_, hpet)| Reference {
            hz: hpet.hz(),
            wide: hpet.is_64bit(),
        }),
        measured_tsc_hz,
        apic,
    };
    let plan = clock::choose(&facts, limits).map_err(Problem::NoTime)?;

    match plan.clock {
        Clock::Tsc { .. } => CLOCK_KIND.store(CLOCK_TSC, Ordering::Relaxed),
        Clock::Hpet { .. } => {
            // choose() picks the HPET only when there is one.
            let (base, _) = hpet.expect("the HPET is the clock");
            HPET_BASE.store(base, Ordering::Relaxed);
            CLOCK_KIND.store(CLOCK_HPET, Ordering::Relaxed);
        }
    }
    CLOCK_HZ.store(plan.clock.hz(), Ordering::Relaxed);

    idt::set_handler(interrupts::TIMER_VECTOR, timer_interrupt);
    match plan.wake {
        Wake::TscDeadline => lapic.timer_tsc_deadline(interrupts::TIMER_VECTOR),
        Wake::OneShot { hz } => {
            ONE_SHOT_HZ.store(hz, Ordering::Relaxed);
            lapic.timer_one_shot(interrupts::TIMER_VECTOR);
        }
    }
    Ok(Setup { facts, plan })
}

/// The time in microseconds since the clock's counter started, or 0 before
/// [`init`].
pub fn now() -> u64 {
    at_hz(TICK_HZ)
}

/// The time in nanoseconds, on the same clock, for the RTU lines, whose
/// silences are counted in fractions of a millisecond.
pub fn now_ns() -> u64 {
    at_hz(1_000_000_000)
}

fn at_hz(to_hz: u64) -> u64 {
    let hz = CLOCK_HZ.load(Ordering::Relaxed);
    match CLOCK_KIND.load(Ordering::Relaxed) {
        CLOCK_TSC => clock::scale(msr::rdtsc(), hz, to_hz),
        CLOCK_HPET => {
            // SAFETY: init stored the address of the HPET it checked, which
            // stays mapped; reading the counter changes nothing.
            let mut hpet = unsafe { hpet::Mmio::new(HPET_BASE.load(Ordering::Relaxed)) };
            clock::scale(hpet.read(hpet::MAIN_COUNTER), hz, to_hz)
        }
        _ => 0,
    }
}

/// Whether the timer has fired since the last call. The executor's loop
/// calls it with interrupts masked.
pub fn take_fired() -> bool {
    FIRED.swap(false, Ordering::AcqRel)
}

/// Wakes the tasks whose timers are due and arms the timer for the next.
/// Only the executor's loop calls it, outside `poll`.
pub fn service() {
    let next = QUEUE.0.borrow_mut().next_expiration(now());
    arm(next);
}

/// Runs the node's control step from the timer's interrupt every `period`,
/// the first one period from now.
pub fn control_every(period: core::time::Duration) {
    let period = u64::try_from(period.as_micros()).unwrap_or(u64::MAX).max(1);
    let unmasked = interrupts::mask();
    CONTROL_PERIOD_US.store(period, Ordering::Relaxed);
    CONTROL_US.store(now().saturating_add(period), Ordering::Relaxed);
    program();
    interrupts::restore(unmasked);
}

/// Keeps `at` microseconds as the queue's next timer and arms the APIC
/// timer for it or for the next control step, whichever comes first;
/// `u64::MAX` means no timer is waiting.
fn arm(at: u64) {
    // Masked, so the timer's interrupt can't change the step's time, or
    // arm the timer itself, between the two lines.
    let unmasked = interrupts::mask();
    ALARM_US.store(at, Ordering::Relaxed);
    program();
    interrupts::restore(unmasked);
}

/// Arms the APIC timer for the earlier of the queue's timer and the control
/// step. Called with interrupts masked.
fn program() {
    let at = ALARM_US
        .load(Ordering::Relaxed)
        .min(CONTROL_US.load(Ordering::Relaxed));
    let one_shot_hz = ONE_SHOT_HZ.load(Ordering::Relaxed);
    if one_shot_hz == 0 {
        let deadline = clock::deadline(at, CLOCK_HZ.load(Ordering::Relaxed));
        // SAFETY: init chose TSC deadlines only where CPUID offers them, and
        // put the timer's LVT entry in that mode.
        unsafe { apic::arm_tsc_deadline(deadline) };
    } else {
        let count = clock::one_shot_count(at, now(), one_shot_hz);
        interrupts::local_apic().start(count);
    }
}

/// The timer's interrupt. It never fires early, so whatever is due at
/// `now` is due: the control step runs, once however many periods have gone
/// by (the runtime steps across the whole gap, and the telemetry's widest
/// gap shows it); the queue's timer raises the flag for the executor's
/// loop. Then it arms the timer for what comes next, since a one-shot count
/// stops by itself and a TSC deadline disarms itself once it fires.
fn timer_interrupt(_frame: &Frame) {
    let now = now();
    let control = CONTROL_US.load(Ordering::Relaxed);
    if now >= control {
        crate::node::control_step(now_ns());
        let period = CONTROL_PERIOD_US.load(Ordering::Relaxed);
        let missed = (now - control) / period;
        CONTROL_US.store(
            control.saturating_add(period.saturating_mul(missed + 1)),
            Ordering::Relaxed,
        );
    }
    if now >= ALARM_US.load(Ordering::Relaxed) {
        ALARM_US.store(u64::MAX, Ordering::Relaxed);
        FIRED.store(true, Ordering::Release);
    }
    program();
    interrupts::end_of_interrupt();
}

/// The timer queue, shared by the driver and [`service`].
struct Shared(RefCell<Queue>);

// SAFETY: one CPU, and the queue is only borrowed from the executor's loop
// and the tasks it polls, never from an interrupt handler, so two borrows
// never overlap.
unsafe impl Sync for Shared {}

static QUEUE: Shared = Shared(RefCell::new(Queue::new()));

struct Driver;

impl embassy_time_driver::Driver for Driver {
    fn now(&self) -> u64 {
        now()
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        let mut queue = QUEUE.0.borrow_mut();
        if queue.schedule_wake(at, waker) {
            // next_expiration may wake tasks already due; that only marks
            // them ready, and calls the executor's pender, never this.
            let next = queue.next_expiration(now());
            arm(next);
        }
    }
}

embassy_time_driver::time_driver_impl!(static DRIVER: Driver = Driver);
