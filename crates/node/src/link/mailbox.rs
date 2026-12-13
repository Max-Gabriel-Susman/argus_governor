//! The link's frames over the PSE's host IPC mailbox: what the gateway and
//! the PSE firmware agree on, with no register access. Each side does its
//! own reads and writes.
//!
//! The block has a doorbell and 128 bytes of message registers each way.
//! The sender waits until its doorbell's busy bit is clear, writes the
//! message, then writes the doorbell with the busy bit set; the receiver
//! reads the message and writes the doorbell back to zero, which clears
//! the busy bit, to say it has. The doorbell's fields are the ones Linux's
//! ISH driver (`drivers/hid/intel-ish-hid/ipc/hw-ish-regs.h`), the PSE's
//! SEDI headers and Chromium EC's ISH firmware (`chip/ish/ipc_heci.c`)
//! agree on: busy in bit 31, a protocol in bits 13 to 10 and the message's
//! length in bits 9 to 0. The protocol number is ours; Intel's public
//! sources use 0 to 3. A message with any other protocol isn't ours, and
//! the receiver clears it unread.
//!
//! One message is one RTU frame, unchanged: address, PDU and CRC. So the
//! master's and the slave's rules are the same as on a serial line, and the
//! CRC still catches a torn read. Every frame the PSE node answers fits:
//! the longest the link uses without attestation is the telemetry read's
//! reply, 77 bytes. The attestation's parts don't fit (213 bytes), so the
//! gateway doesn't ask for them over this wire.
//!
//! In the message registers, byte `i` of the frame is in the register at
//! `4 * (i / 4)` from the area's start, in bits `8 * (i % 4)` and up: each
//! word little-endian, as both ends are.

use governor_modbus::rtu::MIN_ADU;

/// The registers' offsets in the block, the same from both sides. The
/// host-to-PSE pair carries requests, the PSE-to-host pair replies.
pub mod offset {
    /// The PSE firmware's status, which it writes as it starts.
    pub const FIRMWARE_STATUS: u64 = 0x34;
    /// The doorbell for a message from the host to the PSE.
    pub const TO_PSE_DOORBELL: u64 = 0x48;
    /// The doorbell for a message from the PSE to the host.
    pub const TO_HOST_DOORBELL: u64 = 0x54;
    /// The PSE-to-host message registers, [`super::MAX_LEN`] bytes.
    pub const TO_HOST_MESSAGE: u64 = 0x60;
    /// The host-to-PSE message registers, [`super::MAX_LEN`] bytes.
    pub const TO_PSE_MESSAGE: u64 = 0xE0;
    /// The end of the last register the link uses.
    pub const END: u64 = TO_PSE_MESSAGE + super::MAX_LEN as u64;
}

/// Our protocol number in the doorbell.
pub const PROTOCOL: u32 = 0xA;
/// The most a message carries, in bytes.
pub const MAX_LEN: usize = 128;
/// The message registers, in 32-bit words.
pub const WORDS: usize = MAX_LEN / 4;

const BUSY: u32 = 1 << 31;
const PROTOCOL_SHIFT: u32 = 10;
const PROTOCOL_MASK: u32 = 0xF << PROTOCOL_SHIFT;
const LENGTH_MASK: u32 = 0x3FF;

/// A doorbell register's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Doorbell(pub u32);

/// What a doorbell that's busy rings for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    /// A frame of ours, this many bytes long.
    Frame(usize),
    /// Another protocol's message, or one of ours too short or too long to
    /// be a frame: cleared unread.
    Foreign,
}

impl Doorbell {
    /// What the receiver writes to say it has read the message.
    pub const CLEAR: Self = Self(0);

    /// The doorbell for a frame of `len` bytes, at most [`MAX_LEN`].
    pub const fn ring(len: usize) -> Self {
        assert!(len <= MAX_LEN);
        Self(BUSY | (PROTOCOL << PROTOCOL_SHIFT) | len as u32)
    }

    /// Whether the receiver has yet to clear it.
    pub const fn busy(self) -> bool {
        self.0 & BUSY != 0
    }

    /// What it rings for, or `None` if it isn't busy.
    pub fn message(self) -> Option<Message> {
        if !self.busy() {
            return None;
        }
        let len = (self.0 & LENGTH_MASK) as usize;
        let ours = (self.0 & PROTOCOL_MASK) >> PROTOCOL_SHIFT == PROTOCOL;
        Some(if ours && (MIN_ADU..=MAX_LEN).contains(&len) {
            Message::Frame(len)
        } else {
            Message::Foreign
        })
    }
}

/// `frame` as the message registers hold it: the words to write, and how
/// many of them. `None` if it's longer than [`MAX_LEN`].
pub fn words(frame: &[u8]) -> Option<([u32; WORDS], usize)> {
    if frame.len() > MAX_LEN {
        return None;
    }
    let mut out = [0; WORDS];
    for (word, chunk) in out.iter_mut().zip(frame.chunks(4)) {
        let mut bytes = [0; 4];
        bytes[..chunk.len()].copy_from_slice(chunk);
        *word = u32::from_le_bytes(bytes);
    }
    Some((out, frame.len().div_ceil(4)))
}

/// The registers it takes to carry `len` bytes.
pub const fn words_for(len: usize) -> usize {
    len.div_ceil(4)
}

/// The first `out.len()` bytes held in `words`, the reverse of [`words`].
/// `out` is at most 4 times as long as `words`.
pub fn bytes(words: &[u32], out: &mut [u8]) {
    for (chunk, word) in out.chunks_mut(4).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_doorbell_reads_back_the_frame_that_rang_it() {
        let bell = Doorbell::ring(77);
        assert!(bell.busy());
        assert_eq!(bell.message(), Some(Message::Frame(77)));
        // Busy, protocol 0xA in bits 13 to 10, length 77.
        assert_eq!(bell.0, 0x8000_284D);
    }

    #[test]
    fn a_clear_doorbell_rings_for_nothing() {
        assert_eq!(Doorbell::CLEAR.message(), None);
        assert_eq!(Doorbell(0x0000_284D).message(), None);
    }

    #[test]
    fn other_protocols_and_impossible_lengths_are_foreign() {
        // A management message (protocol 3), as Linux's ISH driver sends one.
        assert_eq!(Doorbell(0x8000_0C04).message(), Some(Message::Foreign));
        // Ours, but shorter than any frame, or longer than the registers.
        assert_eq!(
            Doorbell(BUSY | (PROTOCOL << 10) | 3).message(),
            Some(Message::Foreign)
        );
        assert_eq!(
            Doorbell(BUSY | (PROTOCOL << 10) | 129).message(),
            Some(Message::Foreign)
        );
        // What a device that's gone, or in D3, reads as.
        assert_eq!(Doorbell(u32::MAX).message(), Some(Message::Foreign));
    }

    #[test]
    fn frames_go_into_words_and_back() {
        let frame: std::vec::Vec<u8> = (1..=77).collect();
        let (words, n) = words(&frame).expect("77 bytes fit");
        assert_eq!(n, 20);
        assert_eq!(words[0], 0x0403_0201);
        // The last word holds byte 77 alone, the rest zero.
        assert_eq!(words[19], 0x0000_004D);
        let mut back = [0; 77];
        bytes(&words[..n], &mut back);
        assert_eq!(&back[..], &frame[..]);
        assert_eq!(words_for(77), 20);
    }

    #[test]
    fn a_frame_too_long_for_the_registers_is_refused() {
        assert!(words(&[0; MAX_LEN]).is_some());
        assert!(words(&[0; MAX_LEN + 1]).is_none());
    }
}
