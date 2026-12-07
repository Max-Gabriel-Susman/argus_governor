//! The igb family's registers, as byte offsets into BAR 0, and the bits this
//! driver uses. The family is the 82575, 82576, 82580, I350, I210 and I211;
//! QEMU's `igb` device models the 82576. Where the I210 differs, the name
//! says so. Sources: the Intel 82576EB and I210 datasheets (docs/nic.md and
//! docs/references.md).

/// Device control.
pub const CTRL: u32 = 0x0000;
/// Device status.
pub const STATUS: u32 = 0x0008;
/// NVM (EEPROM or flash) control; the I210 calls it EEC.
pub const EECD: u32 = 0x0010;
/// NVM read, one 16-bit word at a time.
pub const EERD: u32 = 0x0014;
/// Extended device control.
pub const CTRL_EXT: u32 = 0x0018;
/// MDI control: the PHY's registers.
pub const MDIC: u32 = 0x0020;
/// Interrupt cause read; reading clears it.
pub const ICR: u32 = 0x00C0;
/// Interrupt mask set.
pub const IMS: u32 = 0x00D0;
/// Interrupt mask clear.
pub const IMC: u32 = 0x00D8;
/// Receive control.
pub const RCTL: u32 = 0x0100;
/// Transmit control.
pub const TCTL: u32 = 0x0400;
/// MSI-X and general interrupt enable.
pub const GPIE: u32 = 0x1514;
/// Extended interrupt mask clear.
pub const EIMC: u32 = 0x1528;
/// Management's NVM control, the I210's copy, with the config-done bits.
pub const EEMNGCTL_I210: u32 = 0x12030;
/// Software semaphore (the I210 shares the NVM with its firmware).
pub const SWSM: u32 = 0x5B50;
/// Software and firmware synchronization, one bit each per resource.
pub const SW_FW_SYNC: u32 = 0x5B5C;
/// The multicast table: 128 words.
pub const MTA: u32 = 0x5200;
pub const MTA_WORDS: u32 = 128;
/// Receive address 0, low and high.
pub const RAL0: u32 = 0x5400;
pub const RAH0: u32 = 0x5404;

/// Queue 0's receive registers; queue n is 0x40 bytes further on.
pub const RDBAL0: u32 = 0xC000;
pub const RDBAH0: u32 = 0xC004;
pub const RDLEN0: u32 = 0xC008;
pub const SRRCTL0: u32 = 0xC00C;
pub const RDH0: u32 = 0xC010;
pub const RDT0: u32 = 0xC018;
pub const RXDCTL0: u32 = 0xC028;
/// Queue 0's transmit registers; queue n is 0x40 bytes further on.
pub const TDBAL0: u32 = 0xE000;
pub const TDBAH0: u32 = 0xE004;
pub const TDLEN0: u32 = 0xE008;
pub const TDH0: u32 = 0xE010;
pub const TDT0: u32 = 0xE018;
pub const TXDCTL0: u32 = 0xE028;
/// The distance from one queue's registers to the next one's.
pub const QUEUE_STRIDE: u32 = 0x40;

/// Statistics, cleared when read.
pub const CRCERRS: u32 = 0x4000;
pub const MPC: u32 = 0x4010;
pub const GPRC: u32 = 0x4074;
pub const GPTC: u32 = 0x4080;

/// IEEE 1588: the system time, its increment, and the timestamps.
pub const SYSTIML: u32 = 0xB600;
pub const SYSTIMH: u32 = 0xB604;
pub const TIMINCA: u32 = 0xB608;
pub const TSYNCTXCTL: u32 = 0xB614;
pub const TXSTMPL: u32 = 0xB618;
pub const TXSTMPH: u32 = 0xB61C;
pub const TSYNCRXCTL: u32 = 0xB620;
pub const RXSTMPL: u32 = 0xB624;
pub const RXSTMPH: u32 = 0xB628;
pub const RXSATRL: u32 = 0xB62C;
pub const RXSATRH: u32 = 0xB630;
/// The I210's auxiliary time control, whose bit 31 stops SYSTIM.
pub const TSAUXC: u32 = 0xB640;
/// Which PTP version 2 message gets a receive timestamp.
pub const TSYNCRXCFG: u32 = 0x5F50;
/// Ethertype filter 0.
pub const ETQF0: u32 = 0x5CB0;

/// The I210's transmit modes: Qav (credit-based shaping) and LaunchTime.
pub const TQAVCTRL_I210: u32 = 0x3570;
/// The I210's offset added to every launch time, in 32 ns units.
pub const LAUNCH_OS0_I210: u32 = 0x3578;
/// The I210's per-queue Qav credit control; queue n is 0x40 further on.
pub const TQAVCC0_I210: u32 = 0x3004;
/// The I210's per-queue high credit; queue n is 0x40 further on.
pub const TQAVHC0_I210: u32 = 0x300C;
/// The I210's largest packet the transmit buffers take, in 64-byte units.
pub const DTXMXPKTSZ_I210: u32 = 0x355C;
/// The packet buffer sizes.
pub const RXPBS: u32 = 0x2404;
pub const TXPBS: u32 = 0x3404;

pub mod ctrl {
    pub const FD: u32 = 1 << 0;
    pub const LRST: u32 = 1 << 3;
    pub const SLU: u32 = 1 << 6;
    pub const FRCSPD: u32 = 1 << 11;
    pub const FRCDPX: u32 = 1 << 12;
    pub const RST: u32 = 1 << 26;
    pub const PHY_RST: u32 = 1 << 31;
}

pub mod status {
    pub const FD: u32 = 1 << 0;
    pub const LU: u32 = 1 << 1;
    pub const SPEED_SHIFT: u32 = 6;
    pub const SPEED_MASK: u32 = 3 << 6;
    /// The I210's "software reset done".
    pub const PF_RST_DONE: u32 = 1 << 21;
}

pub mod eecd {
    /// The NVM's contents have been read into the device after a reset.
    pub const AUTO_RD: u32 = 1 << 9;
    /// The I210 found a flash part; one without runs from its small iNVM.
    pub const FLASH_DETECTED_I210: u32 = 1 << 19;
}

pub mod eerd {
    pub const START: u32 = 1 << 0;
    pub const DONE: u32 = 1 << 1;
    pub const ADDR_SHIFT: u32 = 2;
    pub const DATA_SHIFT: u32 = 16;
}

pub mod ctrl_ext {
    /// The physical function's reset is done, which tells QEMU's 82576
    /// model (and a real one's virtual functions) the driver is up.
    pub const PFRSTD: u32 = 1 << 14;
}

pub mod mdic {
    pub const DATA_MASK: u32 = 0xFFFF;
    pub const REG_SHIFT: u32 = 16;
    pub const PHY_SHIFT: u32 = 21;
    pub const OP_WRITE: u32 = 1 << 26;
    pub const OP_READ: u32 = 2 << 26;
    pub const READY: u32 = 1 << 28;
    pub const ERROR: u32 = 1 << 30;
}

pub mod icr {
    pub const TXDW: u32 = 1 << 0;
    pub const LSC: u32 = 1 << 2;
    pub const RXO: u32 = 1 << 6;
    pub const RXT0: u32 = 1 << 7;
}

pub mod rctl {
    pub const EN: u32 = 1 << 1;
    pub const SBP: u32 = 1 << 2;
    pub const UPE: u32 = 1 << 3;
    pub const MPE: u32 = 1 << 4;
    pub const LPE: u32 = 1 << 5;
    pub const BAM: u32 = 1 << 15;
    pub const SECRC: u32 = 1 << 26;
}

pub mod tctl {
    pub const EN: u32 = 1 << 1;
    pub const PSP: u32 = 1 << 3;
    pub const CT: u32 = 0x0F << 4;
    pub const COLD: u32 = 0x3F << 12;
    pub const RTLC: u32 = 1 << 24;
}

pub mod srrctl {
    /// The packet buffer's size, in KiB.
    pub const BSIZEPKT_SHIFT: u32 = 0;
    /// One buffer per packet, advanced descriptors.
    pub const DESCTYPE_ADV_ONEBUF: u32 = 1 << 25;
    /// Drop packets when no descriptor is free, rather than stall.
    pub const DROP_EN: u32 = 1 << 31;
}

pub mod dctl {
    /// RXDCTL's and TXDCTL's queue enable.
    pub const ENABLE: u32 = 1 << 25;
    pub const PTHRESH_SHIFT: u32 = 0;
    pub const HTHRESH_SHIFT: u32 = 8;
    pub const WTHRESH_SHIFT: u32 = 16;
    /// The I210's high-priority descriptor fetch, for a queue with
    /// LaunchTime or credit-based shaping.
    pub const PRIORITY_I210: u32 = 1 << 27;
}

pub mod rah {
    /// Address valid.
    pub const AV: u32 = 1 << 31;
}

pub mod swsm {
    pub const SMBI: u32 = 1 << 0;
    pub const SWESMBI: u32 = 1 << 1;
}

pub mod sw_fw_sync {
    /// The NVM, software's bit; firmware's is 16 bits up.
    pub const SW_EEP: u32 = 1 << 0;
    pub const FW_EEP: u32 = 1 << 16;
}

pub mod eemngctl {
    /// The I210's management configuration cycle for port 0 is done.
    pub const CFG_DONE0: u32 = 1 << 18;
}

pub mod tsync {
    pub const VALID: u32 = 1 << 0;
    pub const ENABLED: u32 = 1 << 4;
    /// TSYNCRXCTL's type field: layer 2 PTP version 2 messages only.
    pub const RX_TYPE_L2_V2: u32 = 0;
    pub const RX_TYPE_MASK: u32 = 0x0E;
    /// TSYNCRXCFG's version 2 message type, bits 15:8.
    pub const RXCFG_MSGT_SHIFT: u32 = 8;
}

pub mod etqf {
    pub const ETYPE_MASK: u32 = 0xFFFF;
    pub const FILTER_ENABLE: u32 = 1 << 26;
    pub const TIMESTAMP_1588: u32 = 1 << 30;
}

pub mod timinca {
    pub const INCPERIOD_SHIFT: u32 = 24;
    pub const INCVALUE_MASK: u32 = 0x00FF_FFFF;
}

pub mod tqavctrl {
    /// Qav mode rather than legacy.
    pub const XMIT_MODE: u32 = 1 << 0;
    pub const DATAFETCHARB: u32 = 1 << 4;
    pub const DATATRANARB: u32 = 1 << 8;
    /// Launch frames at their LaunchTime.
    pub const DATATRANTIM: u32 = 1 << 9;
    pub const SP_WAIT_SR: u32 = 1 << 10;
    /// How long before a launch time the frame is fetched, in 32 ns units.
    pub const FETCHTIME_DELTA_SHIFT: u32 = 16;
}

pub mod tqavcc {
    pub const IDLESLOPE_MASK: u32 = 0xFFFF;
    /// Stream reservation rather than strict priority.
    pub const QUEUEMODE: u32 = 1 << 31;
}

/// The offset of queue `n`'s copy of a per-queue register.
pub const fn queue(register: u32, n: u8) -> u32 {
    register + QUEUE_STRIDE * n as u32
}
