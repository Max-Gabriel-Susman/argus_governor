//! The node's hardware watchdog: which one, armed once the node runs, and
//! fed from the control step (src/node.rs) by governor_node::watchdog's
//! rules.
//!
//! The box's Super I/O, an NCT6106D, has one, which the board's JWD1 jumper
//! connects to the reset line; firmware that describes a watchdog in a WDAT
//! has another. The node takes the Super I/O's when the chip answers, and
//! the WDAT's otherwise. QEMU's q35 has no Super I/O, so under QEMU it's a
//! WDAT the run hands in for the chipset's TCO watchdog
//! (`scripts/watchdog-check.sh`). Without either, the node runs unwatched
//! and says so.
//!
//! A watchdog's first timeout may raise an NMI before its second resets the
//! machine (the TCO's does), so once one is armed the NMI is counted and
//! the node carries on.

use core::fmt;
use core::num::NonZeroU8;
use core::sync::atomic::{AtomicU32, Ordering};

use governor_node::watchdog::Rules;
use governor_platform::devices::Devices;
use governor_platform::idt::{self, Frame};
use governor_platform::port;
use governor_platform::superio::{self, Nct6106d};
use governor_platform::wdat::{self, Register, Space, Wdat, Width};

/// The armed watchdog.
///
/// The firmware's carries its table, about 1 KiB. There's one of these, kept
/// in the node's state for good, and no allocator to box it in, so the size
/// difference costs nothing.
#[allow(clippy::large_enum_variant)]
pub enum Watchdog {
    SuperIo { chip: Nct6106d, seconds: NonZeroU8 },
    Firmware { table: Wdat, counts: u32 },
}

/// What arming found, for the boot log.
pub struct Armed {
    /// Whether the watchdog's status said it fired before this boot, where
    /// it can say.
    pub fired_before: Option<bool>,
}

/// Why the node runs unwatched.
pub enum Unwatched {
    /// No NCT6106D answered and there's no WDAT.
    NoWatchdog,
    /// No NCT6106D, and the WDAT can't be used.
    Table(wdat::Problem),
    /// The WDAT can't count the timeout.
    Range { shortest_ms: u64, longest_ms: u64 },
    /// The timeout isn't a whole number of seconds from 1 to 255, as the
    /// Super I/O counts.
    Seconds,
    /// Arming went wrong.
    Fault(wdat::Fault),
}

impl fmt::Display for Unwatched {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("No watchdog, so nothing resets a node that hangs: ")?;
        match self {
            Self::NoWatchdog => write!(
                f,
                "no NCT6106D answered at {:#x} or {:#x}, and the firmware has no WDAT",
                superio::CONFIG_PORTS[0],
                superio::CONFIG_PORTS[1]
            ),
            Self::Table(problem) => write!(f, "no NCT6106D, and the WDAT can't be used: {problem}"),
            Self::Range {
                shortest_ms,
                longest_ms,
            } => write!(
                f,
                "no NCT6106D, and the WDAT counts only {shortest_ms} ms to {longest_ms} ms"
            ),
            Self::Seconds => f.write_str("the timeout isn't 1 to 255 whole seconds"),
            Self::Fault(fault) => write!(f, "arming the WDAT's watchdog failed: {fault}"),
        }
    }
}

/// NMIs since one was armed.
static NMIS: AtomicU32 = AtomicU32::new(0);

fn nmi(_frame: &Frame) {
    NMIS.fetch_add(1, Ordering::Relaxed);
}

/// How many NMIs have arrived since the watchdog was armed.
pub fn nmis() -> u32 {
    NMIS.load(Ordering::Relaxed)
}

/// Finds the watchdog and arms it for `rules.timeout`.
pub fn arm(devices: &Devices, rules: &Rules) -> Result<(Watchdog, Armed), Unwatched> {
    let watchdog = match Nct6106d::probe(&mut superio::PortIo) {
        Some(chip) => {
            let seconds = u8::try_from(rules.timeout.as_secs())
                .ok()
                .filter(|_| rules.timeout.subsec_nanos() == 0)
                .and_then(NonZeroU8::new)
                .ok_or(Unwatched::Seconds)?;
            Watchdog::SuperIo { chip, seconds }
        }
        None => {
            let table = match devices.wdat {
                Some(Ok(table)) => table,
                Some(Err(problem)) => return Err(Unwatched::Table(problem)),
                None => return Err(Unwatched::NoWatchdog),
            };
            let Some(counts) = table.counts_for(rules.timeout) else {
                let (shortest, longest) = table.range();
                return Err(Unwatched::Range {
                    shortest_ms: shortest.as_millis() as u64,
                    longest_ms: longest.as_millis() as u64,
                });
            };
            Watchdog::Firmware { table, counts }
        }
    };
    idt::set_nmi_handler(nmi);
    let armed = match &watchdog {
        Watchdog::SuperIo { chip, seconds } => Armed {
            fired_before: Some(chip.arm(&mut superio::PortIo, *seconds).fired_before),
        },
        Watchdog::Firmware { table, counts } => {
            let fired_before = match table.fired(&mut Registers) {
                Some(Ok(fired)) => Some(fired),
                Some(Err(fault)) => return Err(Unwatched::Fault(fault)),
                None => None,
            };
            table
                .arm(*counts, &mut Registers)
                .map_err(Unwatched::Fault)?;
            Armed { fired_before }
        }
    };
    Ok((watchdog, armed))
}

impl Watchdog {
    /// Starts the countdown again.
    pub fn feed(&self) -> Result<(), wdat::Fault> {
        match self {
            Self::SuperIo { chip, seconds } => {
                chip.feed(&mut superio::PortIo, *seconds);
                Ok(())
            }
            Self::Firmware { table, counts } => table.feed(*counts, &mut Registers),
        }
    }
}

/// The boot log's line: which watchdog, its timeout, and how it's fed.
pub struct Report<'a> {
    pub watchdog: &'a Watchdog,
    pub armed: &'a Armed,
    pub rules: &'a Rules,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The watchdog: ")?;
        match self.watchdog {
            Watchdog::SuperIo { chip, seconds } => write!(f, "{chip}, {seconds} s")?,
            Watchdog::Firmware { table, counts } => write!(
                f,
                "the firmware's (WDAT: {}), {counts} counts ({} ms)",
                wdat::Summary(table),
                u64::from(*counts) * u64::from(table.period_ms),
            )?,
        }
        write!(
            f,
            ", fed every {} ms from the control step while the tasks have run within {} ms",
            self.rules.feed_every.as_millis(),
            self.rules.task_grace.as_millis(),
        )?;
        match self.armed.fired_before {
            Some(true) => f.write_str("; the last reset was the watchdog's"),
            Some(false) => f.write_str("; it hadn't fired"),
            None => f.write_str("; it can't say whether it fired before"),
        }
    }
}

/// The WDAT's registers: I/O ports, or memory the loader's tables map
/// uncached (governor_platform::devices::Devices::ranges).
struct Registers;

impl wdat::Registers for Registers {
    fn read(&mut self, register: &Register) -> Option<u32> {
        // SAFETY: the registers are the firmware's watchdog's, as its WDAT
        // gives them, which nothing else on the node touches.
        unsafe {
            match register.space {
                Space::Io => {
                    let at = u16::try_from(register.address).ok()?;
                    Some(match register.width {
                        Width::Byte => u32::from(port::inb(at)),
                        Width::Word => u32::from(port::inw(at)),
                        Width::Dword => port::inl(at),
                    })
                }
                Space::Memory => {
                    let at = register.address as usize;
                    Some(match register.width {
                        Width::Byte => u32::from(core::ptr::read_volatile(at as *const u8)),
                        Width::Word => u32::from(core::ptr::read_volatile(at as *const u16)),
                        Width::Dword => core::ptr::read_volatile(at as *const u32),
                    })
                }
            }
        }
    }

    fn write(&mut self, register: &Register, value: u32) -> bool {
        // SAFETY: as for read.
        unsafe {
            match register.space {
                Space::Io => {
                    let Ok(at) = u16::try_from(register.address) else {
                        return false;
                    };
                    match register.width {
                        Width::Byte => port::outb(at, value as u8),
                        Width::Word => port::outw(at, value as u16),
                        Width::Dword => port::outl(at, value),
                    }
                }
                Space::Memory => {
                    let at = register.address as usize;
                    match register.width {
                        Width::Byte => core::ptr::write_volatile(at as *mut u8, value as u8),
                        Width::Word => core::ptr::write_volatile(at as *mut u16, value as u16),
                        Width::Dword => core::ptr::write_volatile(at as *mut u32, value),
                    }
                }
            }
        }
        true
    }
}
