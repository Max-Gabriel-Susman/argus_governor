//! The driver: bring-up, receive, transmit and timestamps for one igb
//! device's queue 0, over descriptor rings and buffers in memory the caller
//! gives it.
//!
//! The memory is shared with the device, which reads and writes it by DMA,
//! so the driver touches it only through raw pointers with volatile reads
//! and writes, and fences before the tail writes that hand descriptors over.
//! The device needs bus addresses: the caller's `physical` function turns a
//! pointer into one (the kernel's memory is identity mapped, so it's the
//! pointer itself).

use crate::desc::{self, Desc};
use crate::mdio;
use crate::nvm;
use crate::ptp::{self, LaunchProblem};
use crate::regs::{self, ctrl_ext, dctl, icr, rah, rctl, srrctl, status, tctl, tsync};
use crate::ring::{RxRing, TxRing};
use crate::steps::{self, Clock, Registers, Timeout};
use crate::variant::Variant;
use crate::waker::WakerSlot;
use core::fmt;
use core::ptr::{NonNull, read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};
use core::task::Context;
use embassy_net_driver as net;

/// Descriptors in each ring, and the size of each frame buffer: one buffer
/// holds the largest frame the receiver takes, so a frame never spans two.
pub const RX_COUNT: usize = 32;
pub const TX_COUNT: usize = 32;
pub const BUFFER: usize = 2048;
/// The largest frame handed in or out: an untagged Ethernet frame without
/// its FCS, which the receiver strips and the transmitter adds.
pub const MTU: usize = 1514;

/// The rings and buffers. The rings come first, at the 128-byte alignment
/// the descriptor base registers want.
#[repr(C, align(128))]
pub struct Memory {
    rx_ring: [Desc; RX_COUNT],
    tx_ring: [Desc; TX_COUNT],
    rx_buffers: [[u8; BUFFER]; RX_COUNT],
    tx_buffers: [[u8; BUFFER]; TX_COUNT],
}

impl Memory {
    pub const fn new() -> Self {
        Memory {
            rx_ring: [[0; 2]; RX_COUNT],
            tx_ring: [[0; 2]; TX_COUNT],
            rx_buffers: [[0; BUFFER]; RX_COUNT],
            tx_buffers: [[0; BUFFER]; TX_COUNT],
        }
    }
}

impl Default for Memory {
    fn default() -> Self {
        Self::new()
    }
}

/// Why bring-up stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    Reset(Timeout),
    Nvm(nvm::Problem),
    Phy(mdio::Problem),
    /// The PHY isn't the one this part has.
    WrongPhy {
        read: u32,
        want: u32,
    },
    Link(Timeout),
    Queue(Timeout),
    Time(Timeout),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Reset(t) => write!(f, "reset: {t}"),
            Problem::Nvm(p) => write!(f, "{p}"),
            Problem::Phy(p) => write!(f, "{p}"),
            Problem::WrongPhy { read, want } => {
                write!(f, "the PHY says it is {read:#010x}, not {want:#010x}")
            }
            Problem::Link(t) => write!(f, "link: {t}"),
            Problem::Queue(t) => write!(f, "queue 0: {t}"),
            Problem::Time(t) => write!(f, "SYSTIM: {t}"),
        }
    }
}

impl From<nvm::Problem> for Problem {
    fn from(p: nvm::Problem) -> Self {
        Problem::Nvm(p)
    }
}

impl From<mdio::Problem> for Problem {
    fn from(p: mdio::Problem) -> Self {
        Problem::Phy(p)
    }
}

/// Why a frame wasn't sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendProblem {
    /// Every descriptor is in flight.
    Full,
    /// Longer than [`MTU`].
    TooLong(usize),
    /// This part has no LaunchTime.
    NoLaunchTime,
    Launch(LaunchProblem),
}

impl fmt::Display for SendProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendProblem::Full => write!(f, "every transmit descriptor is in flight"),
            SendProblem::TooLong(n) => write!(f, "a {n}-byte frame is over {MTU} bytes"),
            SendProblem::NoLaunchTime => write!(f, "this part can't launch frames at a set time"),
            SendProblem::Launch(p) => write!(f, "{p}"),
        }
    }
}

/// Which multicast table bit passes `address`, with the table's default
/// offset (RCTL.MO = 0, the address's bits 47 to 36): its word and bit.
pub const fn mta_bit(address: [u8; 6]) -> (u32, u32) {
    let hash = ((address[4] as u32) >> 4) | ((address[5] as u32) << 4);
    (hash >> 5, hash & 0x1F)
}

/// What a task waiting on the device can go on with, from [`Nic::check`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waiting {
    /// A received frame is waiting.
    pub frame: bool,
    /// A frame can be sent.
    pub room: bool,
    /// A launched frame, which takes two descriptors, can be sent.
    pub launch_room: bool,
    /// The link is up.
    pub link: bool,
}

/// The receive side: its ring, and a tail write left for the next call.
struct RxSide {
    memory: NonNull<Memory>,
    physical: fn(usize) -> u64,
    ring: RxRing,
    /// A descriptor given back whose tail write waits for the registers,
    /// which a receive token doesn't hold.
    pending_tail: Option<u16>,
    dropped: u32,
}

impl RxSide {
    fn desc(&self, i: usize) -> *mut Desc {
        unsafe { &raw mut (*self.memory.as_ptr()).rx_ring[i] }
    }

    fn buffer(&self, i: usize) -> *mut u8 {
        unsafe { (&raw mut (*self.memory.as_ptr()).rx_buffers[i]).cast() }
    }

    fn give_back(&mut self, i: usize) {
        let address = (self.physical)(self.buffer(i) as usize);
        unsafe { write_volatile(self.desc(i), desc::rx_ready(address)) };
        self.pending_tail = Some(self.ring.recycle());
    }

    /// Whether a good frame waits at the ring's next descriptor; frames the
    /// device marked bad are given back on the way.
    fn ready(&mut self) -> bool {
        loop {
            let i = usize::from(self.ring.next());
            let Some(done) = desc::rx_done(unsafe { read_volatile(self.desc(i)) }) else {
                return false;
            };
            if done.end_of_packet && done.errors == 0 && usize::from(done.length) <= MTU {
                return true;
            }
            self.dropped = self.dropped.wrapping_add(1);
            self.give_back(i);
        }
    }

    /// The frame at the next descriptor, which [`ready`](Self::ready) said
    /// is good, through `f`; then the descriptor goes back.
    fn take<T>(&mut self, f: impl FnOnce(&mut [u8]) -> T) -> T {
        let i = usize::from(self.ring.next());
        let done = desc::rx_done(unsafe { read_volatile(self.desc(i)) })
            .expect("take follows a ready that saw the done bit");
        // The frame's bytes were written before the done bit.
        fence(Ordering::Acquire);
        let frame =
            unsafe { core::slice::from_raw_parts_mut(self.buffer(i), usize::from(done.length)) };
        let result = f(frame);
        self.give_back(i);
        result
    }

    fn flush(&mut self, registers: &mut impl Registers) {
        if let Some(tail) = self.pending_tail.take() {
            // The descriptors' new buffers before the tail that gives them
            // to the device.
            fence(Ordering::SeqCst);
            registers.write(regs::RDT0, u32::from(tail));
        }
    }
}

/// The transmit side: its ring, and which descriptors are launch contexts.
struct TxSide {
    memory: NonNull<Memory>,
    physical: fn(usize) -> u64,
    ring: TxRing,
    /// A context descriptor gets no done bit; it is the device's until the
    /// data descriptor after it is done.
    context: [bool; TX_COUNT],
}

impl TxSide {
    fn desc(&self, i: usize) -> *mut Desc {
        unsafe { &raw mut (*self.memory.as_ptr()).tx_ring[i] }
    }

    fn buffer(&self, i: usize) -> *mut u8 {
        unsafe { (&raw mut (*self.memory.as_ptr()).tx_buffers[i]).cast() }
    }

    /// Takes back every descriptor the device is done with, oldest first.
    fn reclaim(&mut self) {
        while let Some(oldest) = self.ring.oldest() {
            let i = usize::from(oldest);
            let data = if self.context[i] {
                (i + 1) % TX_COUNT
            } else {
                i
            };
            if !desc::tx_done(unsafe { read_volatile(self.desc(data)) }) {
                return;
            }
            if self.context[i] {
                self.context[i] = false;
                self.ring.retire();
            }
            self.ring.retire();
        }
    }

    /// Sends a frame of `length` bytes that `f` writes: one data
    /// descriptor, after a launch context when `launch` holds a field.
    /// The caller has checked the room and the length.
    fn send<T>(
        &mut self,
        registers: &mut impl Registers,
        length: usize,
        timestamp: bool,
        launch: Option<u32>,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        let count = if launch.is_some() { 2 } else { 1 };
        let first = usize::from(self.ring.claim(count).expect("the caller checked the room"));
        let data = if let Some(field) = launch {
            self.context[first] = true;
            unsafe { write_volatile(self.desc(first), desc::tx_launch_context(field)) };
            (first + 1) % TX_COUNT
        } else {
            first
        };
        let buffer = self.buffer(data);
        let result = f(unsafe { core::slice::from_raw_parts_mut(buffer, length) });
        // The Ethernet minimum, 60 bytes before the FCS: pad short frames
        // with zeros (TCTL.PSP pads too, but the bytes would be whatever
        // the buffer held).
        let sent = length.max(60);
        if sent > length {
            unsafe { core::ptr::write_bytes(buffer.add(length), 0, sent - length) };
        }
        let address = (self.physical)(buffer as usize);
        unsafe {
            write_volatile(
                self.desc(data),
                desc::tx_frame(address, sent as u16, timestamp),
            )
        };
        // The frame and its descriptors before the tail that hands them
        // over.
        fence(Ordering::SeqCst);
        registers.write(regs::TDT0, u32::from(self.ring.tail()));
        result
    }
}

/// One igb device's queue 0, brought up.
pub struct Nic<R: Registers, V: Variant> {
    registers: R,
    variant: V,
    rx: RxSide,
    tx: TxSide,
    mac: [u8; 6],
    waker: &'static WakerSlot,
}

// The memory behind the two sides' pointers was handed over as a `&'static
// mut`, so it is the driver's alone wherever the driver goes.
unsafe impl<R: Registers + Send, V: Variant + Send> Send for Nic<R, V> {}

impl<R: Registers, V: Variant> Nic<R, V> {
    /// Resets the device and brings it up: the NVM's MAC address in receive
    /// address 0, the PTP multicast address passed, the PHY checked and the
    /// link set up, queue 0's rings, interrupts for received and sent
    /// frames and link changes, and SYSTIM counting nanoseconds with
    /// timestamps for sent frames that ask and for received PTP Sync
    /// messages. `waker` is the slot the device's interrupt handler wakes.
    pub fn new(
        mut registers: R,
        variant: V,
        memory: &'static mut Memory,
        physical: fn(usize) -> u64,
        waker: &'static WakerSlot,
        clock: &mut impl Clock,
    ) -> Result<Self, Problem> {
        let r = &mut registers;
        // Quiet, then reset.
        r.write(regs::IMC, !0);
        r.write(regs::EIMC, !0);
        r.set(regs::CTRL, regs::ctrl::RST);
        steps::run(variant.after_reset(), r, clock).map_err(Problem::Reset)?;
        r.write(regs::IMC, !0);
        r.write(regs::EIMC, !0);
        let _ = r.read(regs::ICR);
        if variant.pf_reset_done() {
            r.set(regs::CTRL_EXT, ctrl_ext::PFRSTD);
        }

        // The address: the NVM's, in receive address 0.
        let mac = nvm::read(r, clock, variant.nvm_semaphore())?.mac;
        r.write(
            regs::RAL0,
            u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]),
        );
        r.write(
            regs::RAH0,
            u32::from_le_bytes([mac[4], mac[5], 0, 0]) | rah::AV,
        );
        for word in 0..regs::MTA_WORDS {
            r.write(regs::MTA + 4 * word, 0);
        }
        let (word, bit) = mta_bit(ptp::MULTICAST);
        r.set(regs::MTA + 4 * word, 1 << bit);

        // The link: the MAC's side, then the PHY, which should be the
        // part's own and negotiating.
        steps::run(variant.link_steps(), r, clock).map_err(Problem::Link)?;
        let phy = variant.phy_address();
        let read = mdio::phy_id(r, clock, phy)?;
        let want = variant.phy_id();
        if !want.matches(read) {
            return Err(Problem::WrongPhy {
                read,
                want: want.id,
            });
        }
        // A real part's PHY keeps its link through the MAC's reset, so a
        // negotiated link is left alone rather than dropped for seconds.
        // QEMU's igb loses the negotiation in the reset, and a PHY set to a
        // fixed speed hasn't negotiated: both are told to negotiate.
        let bmcr = mdio::read(r, clock, phy, mdio::BMCR)?;
        let bmsr = mdio::read(r, clock, phy, mdio::BMSR)?;
        if bmcr & mdio::bmcr::AUTONEG_ENABLE == 0 || bmsr & mdio::bmsr::AUTONEG_COMPLETE == 0 {
            mdio::write(
                r,
                clock,
                phy,
                mdio::BMCR,
                bmcr | mdio::bmcr::AUTONEG_ENABLE | mdio::bmcr::RESTART_AUTONEG,
            )?;
        }

        let base = NonNull::from(memory);
        let mut rx = RxSide {
            memory: base,
            physical,
            ring: RxRing::new(RX_COUNT as u16),
            pending_tail: None,
            dropped: 0,
        };
        let mut tx = TxSide {
            memory: base,
            physical,
            ring: TxRing::new(TX_COUNT as u16),
            context: [false; TX_COUNT],
        };

        // Receive: every descriptor with its buffer, one buffer a frame.
        for i in 0..RX_COUNT {
            let address = physical(rx.buffer(i) as usize);
            unsafe { write_volatile(rx.desc(i), desc::rx_ready(address)) };
        }
        let ring = physical(rx.desc(0) as usize);
        r.write(regs::RDBAL0, ring as u32);
        r.write(regs::RDBAH0, (ring >> 32) as u32);
        r.write(regs::RDLEN0, (RX_COUNT * 16) as u32);
        r.write(
            regs::SRRCTL0,
            ((BUFFER / 1024) as u32) << srrctl::BSIZEPKT_SHIFT
                | srrctl::DESCTYPE_ADV_ONEBUF
                | srrctl::DROP_EN,
        );
        r.write(regs::RDH0, 0);
        r.write(regs::RDT0, 0);
        r.set(regs::RXDCTL0, dctl::ENABLE);
        steps::poll(
            r,
            clock,
            regs::RXDCTL0,
            dctl::ENABLE,
            dctl::ENABLE,
            10_000,
            "receive queue 0's enable",
        )
        .map_err(Problem::Queue)?;
        fence(Ordering::SeqCst);
        r.write(regs::RDT0, u32::from(rx.ring.first_tail()));
        r.write(regs::RCTL, rctl::EN | rctl::BAM | rctl::SECRC);

        // Transmit: an empty ring; LaunchTime's setup, where the part has
        // it, goes in before the queue is enabled.
        for i in 0..TX_COUNT {
            unsafe { write_volatile(tx.desc(i), [0, 0]) };
        }
        let ring = physical(tx.desc(0) as usize);
        r.write(regs::TDBAL0, ring as u32);
        r.write(regs::TDBAH0, (ring >> 32) as u32);
        r.write(regs::TDLEN0, (TX_COUNT * 16) as u32);
        r.write(regs::TDH0, 0);
        r.write(regs::TDT0, 0);
        if variant.launch_time() {
            steps::run(&ptp::launch_time_steps(), r, clock).map_err(Problem::Queue)?;
        }
        // Write back every descriptor's status as soon as it's done.
        r.set(regs::TXDCTL0, dctl::ENABLE | (1 << dctl::WTHRESH_SHIFT));
        steps::poll(
            r,
            clock,
            regs::TXDCTL0,
            dctl::ENABLE,
            dctl::ENABLE,
            10_000,
            "transmit queue 0's enable",
        )
        .map_err(Problem::Queue)?;
        r.write(
            regs::TCTL,
            tctl::EN | tctl::PSP | tctl::CT | tctl::COLD | tctl::RTLC,
        );
        tx.reclaim();
        rx.flush(r);

        // Time and timestamps.
        steps::run(variant.time_steps(), r, clock).map_err(Problem::Time)?;
        steps::run(&ptp::TX_TIMESTAMP_STEPS, r, clock).map_err(Problem::Time)?;
        steps::run(&ptp::rx_timestamp_steps(ptp::message::SYNC), r, clock)
            .map_err(Problem::Time)?;

        let _ = r.read(regs::ICR);
        r.write(regs::IMS, icr::RXT0 | icr::TXDW | icr::LSC);

        Ok(Nic {
            registers,
            variant,
            rx,
            tx,
            mac,
            waker,
        })
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    pub fn variant(&self) -> &V {
        &self.variant
    }

    /// Frames the device marked bad, or too long, and the driver dropped.
    pub fn dropped(&self) -> u32 {
        self.rx.dropped
    }

    pub fn link_up(&mut self) -> bool {
        self.registers.read(regs::STATUS) & status::LU != 0
    }

    /// The link's speed in Mb/s, when it's up.
    pub fn speed(&mut self) -> Option<u16> {
        let value = self.registers.read(regs::STATUS);
        if value & status::LU == 0 {
            return None;
        }
        Some(match (value & status::SPEED_MASK) >> status::SPEED_SHIFT {
            0 => 10,
            1 => 100,
            _ => 1000,
        })
    }

    /// Takes the interrupt causes, which re-arms the interrupt, finishes a
    /// tail write a receive token left, and takes back sent descriptors.
    /// The causes, though the rings are what say what to do.
    pub fn poll(&mut self) -> u32 {
        let causes = self.registers.read(regs::ICR);
        self.rx.flush(&mut self.registers);
        self.tx.reclaim();
        causes
    }

    /// Registers the task's waker for the device's interrupt, then polls,
    /// in that order so an interrupt between the two isn't missed.
    pub fn check(&mut self, cx: &mut Context<'_>) -> Waiting {
        self.waker.register(cx.waker());
        self.poll();
        Waiting {
            frame: self.rx.ready(),
            room: self.tx.ring.free() >= 1,
            launch_room: self.tx.ring.free() >= 2,
            link: self.link_up(),
        }
    }

    /// The next good received frame, through `f`.
    pub fn receive_with<T>(&mut self, f: impl FnOnce(&mut [u8]) -> T) -> Option<T> {
        if !self.rx.ready() {
            self.rx.flush(&mut self.registers);
            return None;
        }
        let result = self.rx.take(f);
        self.rx.flush(&mut self.registers);
        Some(result)
    }

    /// Sends a frame of `length` bytes that `f` writes, timestamped when it
    /// leaves when `timestamp` (read it with [`tx_timestamp`]).
    ///
    /// [`tx_timestamp`]: Self::tx_timestamp
    pub fn transmit_with<T>(
        &mut self,
        length: usize,
        timestamp: bool,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T, SendProblem> {
        if length > MTU {
            return Err(SendProblem::TooLong(length));
        }
        self.tx.reclaim();
        if self.tx.ring.free() < 1 {
            return Err(SendProblem::Full);
        }
        Ok(self
            .tx
            .send(&mut self.registers, length, timestamp, None, f))
    }

    /// Sends a frame to leave when SYSTIM reaches `at_ns` (the I210's
    /// LaunchTime), within the rules [`ptp::launch_field`] checks.
    pub fn transmit_at<T>(
        &mut self,
        length: usize,
        at_ns: u64,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T, SendProblem> {
        if !self.variant.launch_time() {
            return Err(SendProblem::NoLaunchTime);
        }
        if length > MTU {
            return Err(SendProblem::TooLong(length));
        }
        let field = ptp::launch_field(at_ns, self.now_ns()).map_err(SendProblem::Launch)?;
        self.tx.reclaim();
        if self.tx.ring.free() < 2 {
            return Err(SendProblem::Full);
        }
        Ok(self
            .tx
            .send(&mut self.registers, length, false, Some(field), f))
    }

    /// SYSTIM in nanoseconds. Reading the low word latches the high one.
    pub fn now_ns(&mut self) -> u64 {
        let low = self.registers.read(regs::SYSTIML);
        let high = self.registers.read(regs::SYSTIMH);
        self.variant.time_format().nanoseconds(low, high)
    }

    /// The last timestamped frame's transmit time, once; reading its high
    /// word frees the register for the next.
    pub fn tx_timestamp(&mut self) -> Option<u64> {
        if self.registers.read(regs::TSYNCTXCTL) & tsync::VALID == 0 {
            return None;
        }
        let low = self.registers.read(regs::TXSTMPL);
        let high = self.registers.read(regs::TXSTMPH);
        Some(self.variant.time_format().nanoseconds(low, high))
    }

    /// The last timestamped received frame's arrival time, once. The 82576
    /// holds the timestamp until RXSATRH is read and the I210 until RXSTMPH
    /// is; reading all four registers frees it on either.
    pub fn rx_timestamp(&mut self) -> Option<u64> {
        if self.registers.read(regs::TSYNCRXCTL) & tsync::VALID == 0 {
            return None;
        }
        let low = self.registers.read(regs::RXSTMPL);
        let high = self.registers.read(regs::RXSTMPH);
        let _ = self.registers.read(regs::RXSATRL);
        let _ = self.registers.read(regs::RXSATRH);
        Some(self.variant.time_format().nanoseconds(low, high))
    }

    /// Changes which PTP message type the receiver timestamps.
    pub fn timestamp_received(&mut self, message_type: u8, clock: &mut impl Clock) {
        // These steps have no polls, so they can't time out.
        let _ = steps::run(
            &ptp::rx_timestamp_steps(message_type),
            &mut self.registers,
            clock,
        );
    }
}

/// A received frame for a network stack, from [`Nic`]'s `Driver`
/// implementation. Its descriptor goes back to the device at once; the tail
/// write that tells the device waits for the driver's next call.
pub struct RxToken<'a> {
    rx: &'a mut RxSide,
}

impl net::RxToken for RxToken<'_> {
    fn consume<T, F>(self, f: F) -> T
    where
        F: FnOnce(&mut [u8]) -> T,
    {
        self.rx.take(f)
    }
}

/// Room for one frame, for a network stack.
pub struct TxToken<'a, R: Registers> {
    tx: &'a mut TxSide,
    registers: &'a mut R,
}

impl<R: Registers> net::TxToken for TxToken<'_, R> {
    fn consume<T, F>(self, length: usize, f: F) -> T
    where
        F: FnOnce(&mut [u8]) -> T,
    {
        // The stack keeps to the MTU it was given; a longer frame is cut
        // rather than overrunning the buffer.
        self.tx
            .send(self.registers, length.min(MTU), false, None, f)
    }
}

impl<R: Registers, V: Variant> net::Driver for Nic<R, V> {
    type RxToken<'a>
        = RxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = TxToken<'a, R>
    where
        Self: 'a;

    fn receive(&mut self, cx: &mut Context) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let waiting = self.check(cx);
        if !(waiting.frame && waiting.room) {
            return None;
        }
        Some((
            RxToken { rx: &mut self.rx },
            TxToken {
                tx: &mut self.tx,
                registers: &mut self.registers,
            },
        ))
    }

    fn transmit(&mut self, cx: &mut Context) -> Option<Self::TxToken<'_>> {
        if !self.check(cx).room {
            return None;
        }
        Some(TxToken {
            tx: &mut self.tx,
            registers: &mut self.registers,
        })
    }

    fn link_state(&mut self, cx: &mut Context) -> net::LinkState {
        if self.check(cx).link {
            net::LinkState::Up
        } else {
            net::LinkState::Down
        }
    }

    fn capabilities(&self) -> net::Capabilities {
        let mut capabilities = net::Capabilities::default();
        capabilities.max_transmission_unit = MTU;
        capabilities.max_burst_size = Some(TX_COUNT - 1);
        capabilities
    }

    fn hardware_address(&self) -> net::HardwareAddress {
        net::HardwareAddress::Ethernet(self.mac)
    }
}

#[cfg(test)]
mod tests;
