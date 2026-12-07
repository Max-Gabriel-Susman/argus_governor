//! What differs between QEMU's 82576 and the box's I210, behind one trait:
//! the device IDs, the NVM, the PHY's bring-up, the queue count, and the
//! system time's format. Everything else (the registers the driver programs,
//! the advanced descriptors, the timestamps' registers) is the same igb
//! family and lives in the driver.
//!
//! The 82576 here is the 82576 as QEMU models it, which is what the tests
//! run: QEMU leaves out the NVM's auto-read bit and the PHY's own reset, so
//! the steps below don't wait for them. The I210's steps follow its
//! datasheet, and haven't run on one yet (docs/nic.md).

use crate::regs::{self, ctrl, eecd, eemngctl, status};
use crate::steps::Step;

/// A PHY's identifier, from MII registers 2 and 3, and which bits of it name
/// the part (the low four are its revision).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhyId {
    pub id: u32,
    pub mask: u32,
}

impl PhyId {
    pub fn matches(&self, read: u32) -> bool {
        read & self.mask == self.id & self.mask
    }
}

/// How SYSTIM counts, so its two registers read as nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeFormat {
    /// One 64-bit count, high word in SYSTIMH, in units TIMINCA sets; the
    /// driver sets it to count nanoseconds.
    Count,
    /// Seconds in SYSTIMH and nanoseconds in SYSTIML, as the I210 keeps it.
    SecondsNanoseconds,
}

impl TimeFormat {
    /// The time in nanoseconds from SYSTIML (or a timestamp's low word) and
    /// SYSTIMH (its high word).
    pub fn nanoseconds(self, low: u32, high: u32) -> u64 {
        match self {
            TimeFormat::Count => (u64::from(high) << 32) | u64::from(low),
            TimeFormat::SecondsNanoseconds => {
                u64::from(high) * 1_000_000_000 + u64::from(low.min(999_999_999))
            }
        }
    }
}

/// What a member of the igb family needs from the driver.
pub trait Variant {
    /// The part's name, for the console.
    fn name(&self) -> &'static str;
    /// How many transmit queues it has, and as many receive queues.
    fn queues(&self) -> u8;
    /// What to wait for after a software reset, before anything else.
    fn after_reset(&self) -> &'static [Step];
    /// Whether NVM reads need the software-firmware semaphore, because
    /// firmware on the part shares the NVM.
    fn nvm_semaphore(&self) -> bool;
    /// The PHY's address on MDIO and what it should say it is.
    fn phy_address(&self) -> u8;
    fn phy_id(&self) -> PhyId;
    /// The MAC's side of bringing the link up: what goes in CTRL.
    fn link_steps(&self) -> &'static [Step];
    /// Whether the physical function says its reset is done in CTRL_EXT,
    /// as a part with virtual functions does.
    fn pf_reset_done(&self) -> bool;
    /// How SYSTIM counts.
    fn time_format(&self) -> TimeFormat;
    /// What starts SYSTIM counting in nanoseconds.
    fn time_steps(&self) -> &'static [Step];
    /// Whether it can launch frames at a set time (the I210's LaunchTime).
    fn launch_time(&self) -> bool;
}

/// QEMU's `igb` device: an Intel 82576 (device 0x10C9, copper).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Igb82576;

/// The box's Intel I210-IT (device 0x1533, copper, with a flash part).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct I210;

/// The reset bit clears itself when the reset is done; both parts take
/// under a millisecond, and the driver waits 1 ms first, as the datasheets
/// ask, before touching anything.
const RESET_DONE: Step = Step::Poll {
    offset: regs::CTRL,
    mask: ctrl::RST,
    want: 0,
    within_us: 100_000,
    what: "the software reset's end",
};

static RESET_82576: [Step; 2] = [Step::Pause { us: 1_000 }, RESET_DONE];

static RESET_I210: [Step; 5] = [
    Step::Pause { us: 1_000 },
    RESET_DONE,
    // The NVM's words are loaded into the part again after a reset.
    Step::Poll {
        offset: regs::EECD,
        mask: eecd::AUTO_RD,
        want: eecd::AUTO_RD,
        within_us: 100_000,
        what: "the I210's NVM auto-read",
    },
    Step::Poll {
        offset: regs::STATUS,
        mask: status::PF_RST_DONE,
        want: status::PF_RST_DONE,
        within_us: 100_000,
        what: "the I210's reset done",
    },
    // Its management firmware's configuration of the PHY.
    Step::Poll {
        offset: regs::EEMNGCTL_I210,
        mask: eemngctl::CFG_DONE0,
        want: eemngctl::CFG_DONE0,
        within_us: 100_000,
        what: "the I210's PHY configuration",
    },
];

/// Set link up, let the PHY choose speed and duplex, and take the link out
/// of reset.
static LINK_82576: [Step; 2] = [
    Step::Clear {
        offset: regs::CTRL,
        bits: ctrl::LRST | ctrl::FRCSPD | ctrl::FRCDPX,
    },
    Step::Set {
        offset: regs::CTRL,
        bits: ctrl::SLU,
    },
];

/// The I210 also takes its internal PHY through a reset of its own first:
/// PHY_RST high for at least 100 us, then low, then the configuration cycle
/// again.
static LINK_I210: [Step; 7] = [
    Step::Set {
        offset: regs::CTRL,
        bits: ctrl::PHY_RST,
    },
    Step::Pause { us: 1_000 },
    Step::Clear {
        offset: regs::CTRL,
        bits: ctrl::PHY_RST,
    },
    Step::Pause { us: 1_000 },
    Step::Poll {
        offset: regs::EEMNGCTL_I210,
        mask: eemngctl::CFG_DONE0,
        want: eemngctl::CFG_DONE0,
        within_us: 100_000,
        what: "the I210's PHY configuration after its reset",
    },
    Step::Clear {
        offset: regs::CTRL,
        bits: ctrl::LRST | ctrl::FRCSPD | ctrl::FRCDPX,
    },
    Step::Set {
        offset: regs::CTRL,
        bits: ctrl::SLU,
    },
];

/// SYSTIM adds TIMINCA's increment value every period times 16 ns: an
/// increment of 16 every period of 1 counts nanoseconds.
pub const TIMINCA_NANOSECONDS: u32 = (1 << regs::timinca::INCPERIOD_SHIFT) | 16;

static TIME_82576: [Step; 1] = [Step::Write {
    offset: regs::TIMINCA,
    value: TIMINCA_NANOSECONDS,
}];

/// The I210 counts nanoseconds by itself; TSAUXC's bit 31, set after a
/// reset on some parts, would hold it still.
static TIME_I210: [Step; 1] = [Step::Write {
    offset: regs::TSAUXC,
    value: 0,
}];

impl Variant for Igb82576 {
    fn name(&self) -> &'static str {
        "82576 (QEMU's igb)"
    }
    fn queues(&self) -> u8 {
        16
    }
    fn after_reset(&self) -> &'static [Step] {
        &RESET_82576
    }
    fn nvm_semaphore(&self) -> bool {
        false
    }
    fn phy_address(&self) -> u8 {
        1
    }
    fn phy_id(&self) -> PhyId {
        // The 82576's internal PHY, an IGP03 design.
        PhyId {
            id: 0x02A8_0390,
            mask: 0xFFFF_FFF0,
        }
    }
    fn link_steps(&self) -> &'static [Step] {
        &LINK_82576
    }
    fn pf_reset_done(&self) -> bool {
        true
    }
    fn time_format(&self) -> TimeFormat {
        TimeFormat::Count
    }
    fn time_steps(&self) -> &'static [Step] {
        &TIME_82576
    }
    fn launch_time(&self) -> bool {
        false
    }
}

impl Variant for I210 {
    fn name(&self) -> &'static str {
        "I210"
    }
    fn queues(&self) -> u8 {
        4
    }
    fn after_reset(&self) -> &'static [Step] {
        &RESET_I210
    }
    fn nvm_semaphore(&self) -> bool {
        true
    }
    fn phy_address(&self) -> u8 {
        1
    }
    fn phy_id(&self) -> PhyId {
        PhyId {
            id: 0x0141_0C00,
            mask: 0xFFFF_FFF0,
        }
    }
    fn link_steps(&self) -> &'static [Step] {
        &LINK_I210
    }
    fn pf_reset_done(&self) -> bool {
        false
    }
    fn time_format(&self) -> TimeFormat {
        TimeFormat::SecondsNanoseconds
    }
    fn time_steps(&self) -> &'static [Step] {
        &TIME_I210
    }
    fn launch_time(&self) -> bool {
        true
    }
}

/// Which part a PCI function is, chosen at run time from its IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    Igb82576(Igb82576),
    I210(I210),
}

/// An igb-family part this driver doesn't drive, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsupported {
    pub device: u16,
    pub why: &'static str,
}

pub const INTEL: u16 = 0x8086;

impl Model {
    /// The part with these PCI IDs: `None` for anything not in the igb
    /// family at all, an error for a member this driver doesn't take.
    pub fn from_ids(vendor: u16, device: u16) -> Option<Result<Model, Unsupported>> {
        if vendor != INTEL {
            return None;
        }
        let unsupported = |why| Some(Err(Unsupported { device, why }));
        match device {
            0x10C9 => Some(Ok(Model::Igb82576(Igb82576))),
            0x10E6 | 0x10E7 | 0x10E8 | 0x150A | 0x150D | 0x1518 | 0x1526 => {
                unsupported("an 82576 other than the copper part QEMU models")
            }
            0x1533 => Some(Ok(Model::I210(I210))),
            0x1536..=0x1538 => unsupported("an I210 with fiber, SerDes or SGMII"),
            0x157B | 0x157C | 0x15F6 => unsupported("an I210 without flash, whose NVM is its iNVM"),
            _ => None,
        }
    }

    fn inner(&self) -> &dyn Variant {
        match self {
            Model::Igb82576(v) => v,
            Model::I210(v) => v,
        }
    }
}

impl Variant for Model {
    fn name(&self) -> &'static str {
        self.inner().name()
    }
    fn queues(&self) -> u8 {
        self.inner().queues()
    }
    fn after_reset(&self) -> &'static [Step] {
        self.inner().after_reset()
    }
    fn nvm_semaphore(&self) -> bool {
        self.inner().nvm_semaphore()
    }
    fn phy_address(&self) -> u8 {
        self.inner().phy_address()
    }
    fn phy_id(&self) -> PhyId {
        self.inner().phy_id()
    }
    fn link_steps(&self) -> &'static [Step] {
        self.inner().link_steps()
    }
    fn pf_reset_done(&self) -> bool {
        self.inner().pf_reset_done()
    }
    fn time_format(&self) -> TimeFormat {
        self.inner().time_format()
    }
    fn time_steps(&self) -> &'static [Step] {
        self.inner().time_steps()
    }
    fn launch_time(&self) -> bool {
        self.inner().launch_time()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_box_s_i210_and_qemu_s_82576_are_taken_and_their_kin_named() {
        assert_eq!(Model::from_ids(0x8086, 0x1533), Some(Ok(Model::I210(I210))));
        assert_eq!(
            Model::from_ids(0x8086, 0x10C9),
            Some(Ok(Model::Igb82576(Igb82576)))
        );
        assert!(matches!(Model::from_ids(0x8086, 0x157B), Some(Err(_))));
        assert!(matches!(Model::from_ids(0x8086, 0x1538), Some(Err(_))));
        // The e1000e QEMU also has, and another vendor's 0x1533.
        assert_eq!(Model::from_ids(0x8086, 0x10D3), None);
        assert_eq!(Model::from_ids(0x1234, 0x1533), None);
    }

    #[test]
    fn the_differences_are_the_ones_the_parts_have() {
        let (qemu, box_) = (Model::Igb82576(Igb82576), Model::I210(I210));
        assert_eq!((qemu.queues(), box_.queues()), (16, 4));
        assert!(!qemu.nvm_semaphore() && box_.nvm_semaphore());
        assert!(!qemu.launch_time() && box_.launch_time());
        assert!(qemu.pf_reset_done() && !box_.pf_reset_done());
        assert!(qemu.phy_id().matches(0x02A8_0391));
        assert!(!qemu.phy_id().matches(0x0141_0C01));
        assert!(box_.phy_id().matches(0x0141_0C01));
        // Both wait for the reset to end; only the I210 waits for its NVM
        // and its firmware's PHY configuration.
        for model in [qemu, box_] {
            assert!(model.after_reset().contains(&RESET_DONE));
        }
        let waits_for = |m: &Model, offset| {
            m.after_reset()
                .iter()
                .any(|s| matches!(s, Step::Poll { offset: o, .. } if *o == offset))
        };
        assert!(!waits_for(&qemu, regs::EECD) && waits_for(&box_, regs::EECD));
        assert!(waits_for(&box_, regs::EEMNGCTL_I210));
    }

    #[test]
    fn systim_reads_as_nanoseconds_in_either_format() {
        assert_eq!(TimeFormat::Count.nanoseconds(5, 1), (1 << 32) + 5);
        assert_eq!(
            TimeFormat::SecondsNanoseconds.nanoseconds(250, 3),
            3_000_000_250
        );
        // A nanosecond word past a second (which the part never holds) can't
        // carry into the next second.
        assert_eq!(
            TimeFormat::SecondsNanoseconds.nanoseconds(u32::MAX, 0),
            999_999_999
        );
    }

    #[test]
    fn timinca_counts_nanoseconds_by_qemu_s_and_the_datasheet_s_formula() {
        // SYSTIM = elapsed ns * incvalue / (incperiod * 16).
        let incvalue = TIMINCA_NANOSECONDS & regs::timinca::INCVALUE_MASK;
        let incperiod = TIMINCA_NANOSECONDS >> regs::timinca::INCPERIOD_SHIFT;
        assert_eq!(
            1_000_000 * incvalue as u64 / (incperiod as u64 * 16),
            1_000_000
        );
    }
}
