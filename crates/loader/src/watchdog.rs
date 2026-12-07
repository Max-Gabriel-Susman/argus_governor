//! The watchdog for a kernel on trial (governor_boot::choice::on_trial).
//!
//! A new kernel that hangs before its node starts, or never starts it, never
//! arms the watchdog, and the updater can't restart a node that doesn't
//! answer: its rollback would wait for a power cycle. So before the loader
//! jumps to an unconfirmed slot it arms the watchdog the kernel would have
//! taken, for [`TRIAL_WATCHDOG_S`] seconds: the box's NCT6106D when it
//! answers, the firmware's WDAT otherwise, as the kernel chooses
//! (crates/kernel/src/watchdog.rs). A kernel that starts its node arms the
//! same watchdog for its own timeout, which takes over. One that doesn't is
//! reset, and the loader then boots what the try file names by then: the
//! same slot while the trial lasts, the confirmed one once the updater has
//! rolled it back. The chipset's TCO, behind the WDAT under QEMU, resets at
//! its second timeout, so there the reset comes twice the timeout after.

use core::fmt;
use core::num::NonZeroU8;
use core::time::Duration;

use governor_boot::choice::TRIAL_WATCHDOG_S;
use governor_platform::devices::Devices;
use governor_platform::superio::{self, Nct6106d};
use governor_platform::wdat;

/// What arming found, for the boot log.
pub enum Trial {
    SuperIo {
        chip: Nct6106d,
        fired_before: bool,
    },
    Firmware {
        counts: u32,
        period_ms: u32,
        fired_before: Option<bool>,
    },
    /// No watchdog to arm, or the WDAT's can't be used.
    Unwatched(&'static str),
    Fault(wdat::Fault),
}

/// Arms the watchdog for a kernel on trial.
pub fn arm(devices: &Devices) -> Trial {
    let seconds = NonZeroU8::new(TRIAL_WATCHDOG_S).expect("the trial timeout isn't 0");
    if let Some(chip) = Nct6106d::probe(&mut superio::PortIo) {
        let armed = chip.arm(&mut superio::PortIo, seconds);
        return Trial::SuperIo {
            chip,
            fired_before: armed.fired_before,
        };
    }
    let table = match &devices.wdat {
        Some(Ok(table)) => table,
        Some(Err(_)) => return Trial::Unwatched("no NCT6106D, and the WDAT can't be used"),
        None => return Trial::Unwatched("no NCT6106D answered, and the firmware has no WDAT"),
    };
    let Some(counts) = table.counts_for(Duration::from_secs(u64::from(seconds.get()))) else {
        return Trial::Unwatched("no NCT6106D, and the WDAT can't count the trial's timeout");
    };
    // SAFETY: the registers are the firmware's watchdog's, as its WDAT gives
    // them; nothing else drives them before the kernel, and the loader's
    // tables map its memory registers one to one (Devices::ranges).
    let mut registers = unsafe { wdat::Direct::new() };
    let fired_before = match table.fired(&mut registers) {
        Some(Ok(fired)) => Some(fired),
        Some(Err(fault)) => return Trial::Fault(fault),
        None => None,
    };
    match table.arm(counts, &mut registers) {
        Ok(()) => Trial::Firmware {
            counts,
            period_ms: table.period_ms,
            fired_before,
        },
        Err(fault) => Trial::Fault(fault),
    }
}

impl fmt::Display for Trial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fired = |f: &mut fmt::Formatter<'_>, fired: Option<bool>| match fired {
            Some(true) => f.write_str("; the last reset was the watchdog's"),
            Some(false) => f.write_str("; it hadn't fired"),
            None => Ok(()),
        };
        match self {
            Self::SuperIo { chip, fired_before } => {
                write!(
                    f,
                    "The kernel is on trial: the watchdog is armed for it, {chip}, {TRIAL_WATCHDOG_S} s"
                )?;
                fired(f, Some(*fired_before))
            }
            Self::Firmware {
                counts,
                period_ms,
                fired_before,
            } => {
                write!(
                    f,
                    "The kernel is on trial: the watchdog is armed for it, the firmware's (WDAT), {counts} counts ({} ms)",
                    u64::from(*counts) * u64::from(*period_ms)
                )?;
                fired(f, *fired_before)
            }
            Self::Unwatched(why) => write!(
                f,
                "The kernel is on trial, with no watchdog armed for it: {why}"
            ),
            Self::Fault(fault) => write!(
                f,
                "The kernel is on trial, with no watchdog armed for it: arming the WDAT's failed: {fault}"
            ),
        }
    }
}
