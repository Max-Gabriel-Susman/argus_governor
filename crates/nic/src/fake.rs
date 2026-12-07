//! A simulated igb, for the driver's tests: the registers the driver uses,
//! with the behavior of QEMU's 82576 model and of the I210 as the datasheets
//! describe it, and DMA into the test's memory (whose bus addresses are its
//! pointers). It's written from the same sources as the driver, so what it
//! checks is that the driver does what those sources say, in order; QEMU
//! checks the 82576 path again for real (scripts/nic-check.sh).

use crate::desc::{self, Desc};
use crate::mdio;
use crate::nvm;
use crate::ptp;
use crate::regs::{
    self, ctrl, dctl, eecd, eemngctl, eerd, icr, mdic, rah, rctl, status, swsm, tsync,
};
use crate::steps::Registers;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

pub const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// A frame the device sent, with the launch field of the context before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub bytes: Vec<u8>,
    pub launch: Option<u32>,
    pub timestamped: bool,
}

pub struct Device {
    pub i210: bool,
    regs: HashMap<u32, u32>,
    pub nvm: Vec<u16>,
    pub phy_address: u8,
    pub phy: HashMap<u8, u16>,
    /// A cable is in: the link comes up once the MAC sets it up.
    pub cable: bool,
    /// The reset never finishes.
    pub stuck_reset: bool,
    /// The MAC's reset also loses the PHY's negotiation, as QEMU's igb
    /// does; a real part's PHY keeps its link through a MAC reset.
    pub reset_loses_negotiation: bool,
    /// How many times the PHY was told to negotiate again.
    pub restarts: u32,
    /// The device holds frames it was given to send.
    pub hold_tx: bool,
    /// Firmware holds the NVM (the I210's semaphore).
    pub firmware_holds_nvm: bool,
    /// SYSTIM's time in nanoseconds, which the test moves.
    pub now_ns: u64,
    latched_high: u32,
    pub sent: Vec<Sent>,
    pending_launch: Option<u32>,
    /// Frames the receiver had no descriptor for.
    pub missed: u32,
    /// Every register write, in order.
    pub writes: Vec<(u32, u32)>,
}

impl Device {
    pub fn new(i210: bool) -> Self {
        let mut device = Device {
            i210,
            regs: HashMap::new(),
            nvm: image(MAC),
            phy_address: 1,
            phy: HashMap::new(),
            cable: true,
            stuck_reset: false,
            reset_loses_negotiation: false,
            restarts: 0,
            hold_tx: false,
            firmware_holds_nvm: false,
            now_ns: 0,
            latched_high: 0,
            sent: Vec::new(),
            pending_launch: None,
            missed: 0,
            writes: Vec::new(),
        };
        let id: u32 = if i210 { 0x0141_0C00 } else { 0x02A8_0391 };
        device.phy.insert(mdio::PHYID1, (id >> 16) as u16);
        device.phy.insert(mdio::PHYID2, id as u16);
        device.phy.insert(mdio::BMCR, mdio::bmcr::AUTONEG_ENABLE);
        device
            .phy
            .insert(mdio::BMSR, mdio::bmsr::AUTONEG_COMPLETE | mdio::bmsr::LINK);
        device.reset();
        device
    }

    pub fn get(&self, offset: u32) -> u32 {
        self.regs.get(&offset).copied().unwrap_or(0)
    }

    fn put(&mut self, offset: u32, value: u32) {
        self.regs.insert(offset, value);
    }

    fn reset(&mut self) {
        self.regs.clear();
        self.put(
            regs::CTRL,
            ctrl::LRST | if self.stuck_reset { ctrl::RST } else { 0 },
        );
        if self.i210 {
            self.put(regs::EECD, eecd::AUTO_RD);
            self.put(regs::STATUS, status::PF_RST_DONE);
            self.put(regs::EEMNGCTL_I210, eemngctl::CFG_DONE0);
            self.put(regs::TSAUXC, 1 << 31);
        }
        self.pending_launch = None;
        if self.reset_loses_negotiation {
            let bmsr = self.phy.get(&mdio::BMSR).copied().unwrap_or(0);
            self.phy.insert(
                mdio::BMSR,
                bmsr & !(mdio::bmsr::AUTONEG_COMPLETE | mdio::bmsr::LINK),
            );
        }
    }

    fn negotiated(&self) -> bool {
        let bmsr = self.phy.get(&mdio::BMSR).copied().unwrap_or(0);
        bmsr & mdio::bmsr::AUTONEG_COMPLETE != 0
    }

    fn update_link(&mut self) {
        let control = self.get(regs::CTRL);
        let up = self.cable
            && self.negotiated()
            && control & ctrl::SLU != 0
            && control & ctrl::LRST == 0;
        let was = self.get(regs::STATUS) & status::LU != 0;
        let mut value = self.get(regs::STATUS) & !(status::LU | status::SPEED_MASK);
        if up {
            value |= status::LU | (2 << status::SPEED_SHIFT);
        }
        self.put(regs::STATUS, value);
        if up != was {
            self.cause(icr::LSC);
        }
    }

    fn cause(&mut self, bits: u32) {
        let value = self.get(regs::ICR) | bits;
        self.put(regs::ICR, value);
    }

    /// The causes the device would raise an interrupt for.
    pub fn pending(&self) -> u32 {
        self.get(regs::ICR) & self.get(regs::IMS)
    }

    fn systim(&self) -> (u32, u32) {
        if self.i210 {
            (
                (self.now_ns % 1_000_000_000) as u32,
                (self.now_ns / 1_000_000_000) as u32,
            )
        } else {
            // The 82576 adds TIMINCA's increment every period: counting
            // nanoseconds only once the driver set it so.
            let counting = self.get(regs::TIMINCA) == crate::variant::TIMINCA_NANOSECONDS;
            let n = if counting { self.now_ns } else { 0 };
            (n as u32, (n >> 32) as u32)
        }
    }

    fn ring(&self, low: u32, high: u32) -> *mut Desc {
        ((u64::from(self.get(high)) << 32) | u64::from(self.get(low))) as usize as *mut Desc
    }

    /// Delivers a frame from the wire; whether the device took it into a
    /// descriptor. `errors` marks it bad, as a CRC error would.
    pub fn deliver(&mut self, frame: &[u8], errors: bool) -> bool {
        let running = self.get(regs::RCTL) & rctl::EN != 0
            && self.get(regs::RXDCTL0) & dctl::ENABLE != 0
            && self.get(regs::STATUS) & status::LU != 0;
        if !running || !self.accepts(frame) {
            return false;
        }
        let count = self.get(regs::RDLEN0) / 16;
        let head = self.get(regs::RDH0);
        if head == self.get(regs::RDT0) {
            self.missed += 1;
            return false;
        }
        let size = (self.get(regs::SRRCTL0) & 0x7F) as usize * 1024;
        assert!(frame.len() <= size, "the test's frame is over the buffer");
        let at = unsafe { self.ring(regs::RDBAL0, regs::RDBAH0).add(head as usize) };
        let [buffer, _] = unsafe { at.read_volatile() };
        unsafe {
            std::ptr::copy_nonoverlapping(frame.as_ptr(), buffer as usize as *mut u8, frame.len())
        };
        let error_bits: u64 = if errors { 1 << 29 } else { 0 };
        let written = ((frame.len() as u64) << 32) | error_bits | 0b11;
        unsafe { at.write_volatile([buffer, written]) };
        self.put(regs::RDH0, (head + 1) % count);
        self.timestamp_received(frame);
        self.cause(icr::RXT0);
        true
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        let to: [u8; 6] = frame[0..6].try_into().unwrap();
        if to == [0xFF; 6] {
            return self.get(regs::RCTL) & rctl::BAM != 0;
        }
        if to[0] & 1 != 0 {
            let (word, bit) = crate::device::mta_bit(to);
            return self.get(regs::MTA + 4 * word) & (1 << bit) != 0;
        }
        let low = self.get(regs::RAL0).to_le_bytes();
        let high = self.get(regs::RAH0);
        high & rah::AV != 0 && to[..4] == low && to[4..] == high.to_le_bytes()[..2]
    }

    fn timestamp_received(&mut self, frame: &[u8]) {
        let filter = self.get(regs::ETQF0);
        let enabled = filter & regs::etqf::FILTER_ENABLE != 0
            && filter & regs::etqf::TIMESTAMP_1588 != 0
            && self.get(regs::TSYNCRXCTL) & tsync::ENABLED != 0
            && self.get(regs::TSYNCRXCTL) & tsync::VALID == 0;
        let Some(header) = ptp::header(frame) else {
            return;
        };
        let wanted = (self.get(regs::TSYNCRXCFG) >> 8) & 0xFF;
        if enabled
            && filter & 0xFFFF == u32::from(ptp::ETHERTYPE)
            && u32::from(header.message_type) == wanted
        {
            let (low, high) = self.systim();
            self.put(regs::RXSTMPL, low);
            self.put(regs::RXSTMPH, high);
            let value = self.get(regs::TSYNCRXCTL) | tsync::VALID;
            self.put(regs::TSYNCRXCTL, value);
        }
    }

    /// Sends what's between the transmit head and tail.
    fn transmit(&mut self) {
        let running = self.get(regs::TCTL) & regs::tctl::EN != 0
            && self.get(regs::TXDCTL0) & dctl::ENABLE != 0;
        if !running || self.hold_tx {
            return;
        }
        let count = self.get(regs::TDLEN0) / 16;
        while self.get(regs::TDH0) != self.get(regs::TDT0) {
            let head = self.get(regs::TDH0);
            let at = unsafe { self.ring(regs::TDBAL0, regs::TDBAH0).add(head as usize) };
            let [first, second] = unsafe { at.read_volatile() };
            let kind = second as u32 & (0xF << 20);
            if kind == desc::DTYP_CONTEXT {
                self.pending_launch = Some((first >> 32) as u32 & ptp::LAUNCH_MASK);
            } else {
                assert_eq!(kind, desc::DTYP_DATA, "an unknown descriptor type");
                let command = second as u32;
                let length = (command & 0xFFFF) as usize;
                let mut bytes = vec![0; length];
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        first as usize as *const u8,
                        bytes.as_mut_ptr(),
                        length,
                    )
                };
                let wants = command & desc::MAC_TSTAMP != 0;
                let timestamped = wants
                    && self.get(regs::TSYNCTXCTL) & tsync::ENABLED != 0
                    && self.get(regs::TSYNCTXCTL) & tsync::VALID == 0;
                if timestamped {
                    let (low, high) = self.systim();
                    self.put(regs::TXSTMPL, low);
                    self.put(regs::TXSTMPH, high);
                    let value = self.get(regs::TSYNCTXCTL) | tsync::VALID;
                    self.put(regs::TSYNCTXCTL, value);
                }
                self.sent.push(Sent {
                    bytes,
                    launch: self.pending_launch.take(),
                    timestamped,
                });
                if command & desc::DCMD_RS != 0 {
                    unsafe { at.write_volatile([first, second | (1 << 32)]) };
                }
                self.cause(icr::TXDW);
            }
            self.put(regs::TDH0, (head + 1) % count);
        }
    }

    /// Lets held frames go.
    pub fn release_tx(&mut self) {
        self.hold_tx = false;
        self.transmit();
    }
}

/// An NVM image with `mac` in words 0 to 2 and a good checksum.
pub fn image(mac: [u8; 6]) -> Vec<u16> {
    let mut words = vec![0u16; usize::from(nvm::CHECKSUM_WORDS)];
    for i in 0..3 {
        words[i] = u16::from_le_bytes([mac[2 * i], mac[2 * i + 1]]);
    }
    words[5] = 0x1234;
    words[0x3F] = nvm::checksum_for(&words[..0x3F]);
    words
}

/// The driver's handle on the device; the test keeps another.
#[derive(Clone)]
pub struct Handle(pub Rc<RefCell<Device>>);

impl Handle {
    pub fn new(i210: bool) -> Self {
        Handle(Rc::new(RefCell::new(Device::new(i210))))
    }
}

impl Registers for Handle {
    fn read(&mut self, offset: u32) -> u32 {
        let mut d = self.0.borrow_mut();
        match offset {
            regs::ICR => {
                let value = d.get(regs::ICR);
                d.put(regs::ICR, 0);
                value
            }
            regs::SWSM => {
                // Reading SMBI sets it.
                let value = d.get(regs::SWSM);
                d.put(regs::SWSM, value | swsm::SMBI);
                value
            }
            regs::SW_FW_SYNC => {
                let value = d.get(regs::SW_FW_SYNC);
                if d.firmware_holds_nvm {
                    value | regs::sw_fw_sync::FW_EEP
                } else {
                    value
                }
            }
            regs::SYSTIML => {
                let (low, high) = d.systim();
                d.latched_high = high;
                low
            }
            regs::SYSTIMH => d.latched_high,
            regs::TXSTMPH => {
                let value = d.get(regs::TSYNCTXCTL) & !tsync::VALID;
                d.put(regs::TSYNCTXCTL, value);
                d.get(regs::TXSTMPH)
            }
            regs::RXSTMPH if d.i210 => {
                let value = d.get(regs::TSYNCRXCTL) & !tsync::VALID;
                d.put(regs::TSYNCRXCTL, value);
                d.get(regs::RXSTMPH)
            }
            regs::RXSATRH if !d.i210 => {
                let value = d.get(regs::TSYNCRXCTL) & !tsync::VALID;
                d.put(regs::TSYNCRXCTL, value);
                d.get(regs::RXSATRH)
            }
            _ => d.get(offset),
        }
    }

    fn write(&mut self, offset: u32, value: u32) {
        let mut d = self.0.borrow_mut();
        d.writes.push((offset, value));
        match offset {
            regs::CTRL => {
                if value & ctrl::RST != 0 {
                    d.reset();
                    if d.stuck_reset {
                        return;
                    }
                    let stored = value & !ctrl::RST & !ctrl::PHY_RST;
                    d.put(regs::CTRL, stored | ctrl::LRST);
                } else {
                    d.put(regs::CTRL, value);
                }
                d.update_link();
            }
            regs::EERD => {
                if value & eerd::START != 0 {
                    let address = (value >> eerd::ADDR_SHIFT) as usize & 0x3FFF;
                    let word = d.nvm.get(address).copied().unwrap_or(0xFFFF);
                    d.put(
                        regs::EERD,
                        (u32::from(word) << eerd::DATA_SHIFT) | eerd::DONE,
                    );
                }
            }
            regs::MDIC => {
                let phy = ((value >> mdic::PHY_SHIFT) & 0x1F) as u8;
                let register = ((value >> mdic::REG_SHIFT) & 0x1F) as u8;
                let mut result = value & !mdic::DATA_MASK;
                if phy != d.phy_address {
                    result |= mdic::ERROR;
                } else if value & mdic::OP_READ == mdic::OP_READ {
                    result |= u32::from(d.phy.get(&register).copied().unwrap_or(0));
                } else {
                    let mut data = value as u16;
                    if register == mdio::BMCR
                        && data & mdio::bmcr::RESTART_AUTONEG != 0
                        && data & mdio::bmcr::AUTONEG_ENABLE != 0
                    {
                        // Negotiation, which takes no time here; the bit
                        // clears itself.
                        data &= !mdio::bmcr::RESTART_AUTONEG;
                        d.restarts += 1;
                        let bmsr = d.phy.get(&mdio::BMSR).copied().unwrap_or(0);
                        d.phy.insert(
                            mdio::BMSR,
                            bmsr | mdio::bmsr::AUTONEG_COMPLETE | mdio::bmsr::LINK,
                        );
                    }
                    d.phy.insert(register, data);
                    result |= value & mdic::DATA_MASK;
                }
                d.put(regs::MDIC, result | mdic::READY);
                d.update_link();
            }
            regs::ICR => {
                let left = d.get(regs::ICR) & !value;
                d.put(regs::ICR, left);
            }
            regs::IMS => {
                let mask = d.get(regs::IMS) | value;
                d.put(regs::IMS, mask);
            }
            regs::IMC => {
                let mask = d.get(regs::IMS) & !value;
                d.put(regs::IMS, mask);
            }
            regs::SYSTIML | regs::SYSTIMH => {
                // Writes don't move SYSTIM, as in QEMU's model.
            }
            regs::TDT0 => {
                d.put(regs::TDT0, value);
                d.transmit();
            }
            regs::TSYNCTXCTL | regs::TSYNCRXCTL => {
                // VALID is the device's; the driver's write keeps it.
                let valid = d.get(offset) & tsync::VALID;
                d.put(offset, (value & !tsync::VALID) | valid);
            }
            _ => d.put(offset, value),
        }
    }
}
