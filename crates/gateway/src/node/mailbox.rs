//! The gateway's end of the link over the PSE's IPC mailbox: one RTU frame
//! a message each way, in the format `governor_node::link::mailbox` gives
//! both ends, read and written through [`Registers`].
//!
//! The PSE raises no interrupt the gateway waits on: the gateway reads the
//! PSE-to-host doorbell every [`POLL`] while it waits for a reply. A read
//! or write that fails is logged once for each outage and tried again at
//! the next poll; the device isn't opened again, because opening it resets
//! it.

use std::io;
use std::time::Duration;

use governor_node::link::mailbox::{self, Doorbell, Message, WORDS, offset};
use tracing::warn;

use super::vfio::Registers;

/// How often the PSE-to-host doorbell is read while a reply is awaited.
pub const POLL: Duration = Duration::from_millis(2);

/// What a look at the PSE-to-host doorbell found.
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    /// A frame, this many bytes of it in the buffer given, and the doorbell
    /// cleared.
    Frame(usize),
    /// A message that isn't one of our frames, cleared unread.
    Foreign,
    /// Nothing yet, or the registers can't be read just now.
    Nothing,
}

/// The mailbox and what has been logged about it, so each trouble is
/// logged once until it clears.
pub struct Mailbox {
    registers: Box<dyn Registers>,
    /// The PCI function, for the log.
    device: String,
    /// A read or write failed.
    failing: bool,
    /// The registers read as all ones: the device is gone, or powered down.
    gone: bool,
    /// The PSE hadn't read the last request when the next was due.
    unread: bool,
}

impl Mailbox {
    pub fn new(registers: Box<dyn Registers>, device: String) -> Self {
        Self {
            registers,
            device,
            failing: false,
            gone: false,
            unread: false,
        }
    }

    /// The register at `at`, or None once a failure is logged.
    fn read(&mut self, at: u64) -> Option<u32> {
        match self.registers.read(at) {
            Ok(value) => {
                self.failing = false;
                Some(value)
            }
            Err(e) => {
                self.failed(e);
                None
            }
        }
    }

    fn write(&mut self, at: u64, value: u32) -> bool {
        match self.registers.write(at, value) {
            Ok(()) => {
                self.failing = false;
                true
            }
            Err(e) => {
                self.failed(e);
                false
            }
        }
    }

    fn failed(&mut self, e: io::Error) {
        if !self.failing {
            warn!(device = %self.device, "can't reach the PSE's mailbox: {e}");
            self.failing = true;
        }
    }

    /// Whether `value`, just read from a doorbell, is all ones, which no
    /// doorbell holds while the device is there and powered: logged once,
    /// and nothing is written back.
    fn all_ones(&mut self, value: u32) -> bool {
        if value == u32::MAX {
            if !self.gone {
                warn!(
                    device = %self.device,
                    "the PSE's mailbox reads as all ones: the device is gone or powered down"
                );
                self.gone = true;
            }
            return true;
        }
        self.gone = false;
        false
    }

    /// Sends `frame` to the PSE: the message registers first, then the
    /// doorbell. If the PSE hasn't read the last request yet, this one is
    /// dropped, and the master's timeout deals with it as with any request
    /// that goes unanswered.
    pub fn send(&mut self, frame: &[u8]) {
        let Some((words, n)) = mailbox::words(frame) else {
            warn!(device = %self.device, len = frame.len(), "a request too long for the mailbox");
            return;
        };
        let Some(bell) = self.read(offset::TO_PSE_DOORBELL) else {
            return;
        };
        if self.all_ones(bell) {
            return;
        }
        if Doorbell(bell).busy() {
            if !self.unread {
                warn!(device = %self.device, "the PSE hasn't read the last request; dropping this one");
                self.unread = true;
            }
            return;
        }
        self.unread = false;
        for (i, word) in words[..n].iter().enumerate() {
            if !self.write(offset::TO_PSE_MESSAGE + 4 * i as u64, *word) {
                return;
            }
        }
        self.write(offset::TO_PSE_DOORBELL, Doorbell::ring(frame.len()).0);
    }

    /// Looks at the PSE-to-host doorbell once, and takes what it rings for.
    /// A frame goes into `out`, which holds at least [`mailbox::MAX_LEN`]
    /// bytes.
    pub fn receive(&mut self, out: &mut [u8]) -> Poll {
        let Some(bell) = self.read(offset::TO_HOST_DOORBELL) else {
            return Poll::Nothing;
        };
        if self.all_ones(bell) {
            return Poll::Nothing;
        }
        match Doorbell(bell).message() {
            None => Poll::Nothing,
            Some(Message::Foreign) => {
                self.write(offset::TO_HOST_DOORBELL, Doorbell::CLEAR.0);
                Poll::Foreign
            }
            Some(Message::Frame(len)) => {
                let mut words = [0; WORDS];
                for (i, word) in words[..mailbox::words_for(len)].iter_mut().enumerate() {
                    let Some(value) = self.read(offset::TO_HOST_MESSAGE + 4 * i as u64) else {
                        // The doorbell stays as it is, and the next poll
                        // reads the frame again.
                        return Poll::Nothing;
                    };
                    *word = value;
                }
                mailbox::bytes(&words, &mut out[..len]);
                // Cleared only once the frame is read: the PSE may write the
                // registers again from then on.
                self.write(offset::TO_HOST_DOORBELL, Doorbell::CLEAR.0);
                Poll::Frame(len)
            }
        }
    }
}
