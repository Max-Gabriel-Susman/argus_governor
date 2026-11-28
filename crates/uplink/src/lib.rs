//! governor_uplink: the messages between the site and the primary host, one
//! JSON object per line over TCP.
//!
//! A stand-in, so the gateway and the drills have a link to work over until
//! Sparkplug B replaces it in milestone 4b. Its rules carry over: the site
//! speaks first, with a birth message; only the host issues leases; and each
//! message stands on its own, so a line that doesn't parse is skipped without
//! losing the ones after it.

use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// The longest line either side accepts, newline included. A peer that sends
/// more without a newline is broken or hostile, and the link ends rather than
/// buffering without limit.
pub const MAX_LINE: usize = 64 * 1024;

/// What the site sends the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromSite {
    /// The first message on every connection: which site this is, the boot
    /// nonce its leases have to quote, and the last lease sequence it
    /// accepted, so a host that restarted carries on above it.
    Birth {
        site: String,
        boot_nonce: u64,
        last_lease_sequence: Option<u32>,
    },
}

/// What the host sends the site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromHost {
    /// Permission to run at `setpoint_w` for `duration_ms` from receipt.
    Lease {
        issuer: u16,
        boot_nonce: u64,
        sequence: u32,
        setpoint_w: i32,
        duration_ms: u32,
    },
}

/// Writes one message, as one line.
pub async fn send<W, M>(writer: &mut W, message: &M) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    M: Serialize,
{
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await
}

/// Reads messages a line at a time.
///
/// [`Receiver::next`] is safe to cancel, in a `select!` for example: a line
/// read halfway stays in the receiver for the next call.
pub struct Receiver<R> {
    reader: R,
    line: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> Receiver<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
        }
    }

    /// The next message, or `None` once the peer has closed the link. A line
    /// that isn't a message is an error of kind `InvalidData`, and the
    /// receiver can carry on after it. Any other error ends the link.
    pub async fn next<M: DeserializeOwned>(&mut self) -> io::Result<Option<M>> {
        loop {
            // fill_buf consumes nothing, so a cancel here loses nothing, and
            // there's no await between taking bytes and keeping them.
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.line.is_empty() {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the link closed in the middle of a line",
                ));
            }
            let newline = available.iter().position(|&byte| byte == b'\n');
            let take = newline.map_or(available.len(), |at| at + 1);
            if self.line.len() + take > MAX_LINE {
                return Err(io::Error::other("a line longer than the limit"));
            }
            self.line.extend_from_slice(&available[..take]);
            self.reader.consume(take);
            if newline.is_some() {
                let message = serde_json::from_slice(&self.line);
                self.line.clear();
                return message
                    .map(Some)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::BufReader;

    fn lease(sequence: u32) -> FromHost {
        FromHost::Lease {
            issuer: 1,
            boot_nonce: 7,
            sequence,
            setpoint_w: -2500,
            duration_ms: 6000,
        }
    }

    #[test]
    fn a_birth_on_the_wire() {
        let birth = FromSite::Birth {
            site: "bench-1".into(),
            boot_nonce: 7,
            last_lease_sequence: None,
        };
        assert_eq!(
            serde_json::to_string(&birth).unwrap(),
            r#"{"type":"birth","site":"bench-1","boot_nonce":7,"last_lease_sequence":null}"#
        );
    }

    #[test]
    fn a_lease_on_the_wire() {
        let line = r#"{"type":"lease","issuer":1,"boot_nonce":7,"sequence":3,"setpoint_w":-2500,"duration_ms":6000}"#;
        assert_eq!(serde_json::from_str::<FromHost>(line).unwrap(), lease(3));
    }

    #[tokio::test]
    async fn messages_arrive_a_line_at_a_time() {
        let mut wire = Vec::new();
        send(&mut wire, &lease(1)).await.unwrap();
        send(&mut wire, &lease(2)).await.unwrap();
        let mut receiver = Receiver::new(&wire[..]);
        assert_eq!(receiver.next().await.unwrap(), Some(lease(1)));
        assert_eq!(receiver.next().await.unwrap(), Some(lease(2)));
        assert_eq!(receiver.next::<FromHost>().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_line_that_isnt_a_message_is_skipped() {
        let mut wire = b"not json\n".to_vec();
        send(&mut wire, &lease(1)).await.unwrap();
        let mut receiver = Receiver::new(&wire[..]);
        let error = receiver.next::<FromHost>().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(receiver.next().await.unwrap(), Some(lease(1)));
    }

    #[tokio::test]
    async fn a_line_over_the_limit_ends_the_link() {
        let wire = vec![b'x'; MAX_LINE + 1];
        let mut receiver = Receiver::new(&wire[..]);
        let error = receiver.next::<FromHost>().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
    }

    #[tokio::test]
    async fn closing_mid_line_is_an_error() {
        let wire = br#"{"type":"lease""#;
        let mut receiver = Receiver::new(&wire[..]);
        let error = receiver.next::<FromHost>().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn a_line_in_pieces_comes_out_whole() {
        // A pipe that holds 8 bytes, so the line crosses it in pieces.
        let (mut write, read) = tokio::io::duplex(8);
        tokio::spawn(async move { send(&mut write, &lease(1)).await.unwrap() });
        let mut receiver = Receiver::new(BufReader::new(read));
        assert_eq!(receiver.next().await.unwrap(), Some(lease(1)));
    }

    #[tokio::test]
    async fn a_cancelled_read_loses_nothing() {
        let (mut write, read) = tokio::io::duplex(1024);
        let mut receiver = Receiver::new(BufReader::new(read));
        let mut line = serde_json::to_vec(&lease(1)).unwrap();
        line.push(b'\n');
        let (first, rest) = line.split_at(20);

        write.write_all(first).await.unwrap();
        let waited = tokio::time::timeout(Duration::from_millis(20), receiver.next::<FromHost>());
        assert!(waited.await.is_err(), "half a line isn't a message yet");

        write.write_all(rest).await.unwrap();
        assert_eq!(receiver.next().await.unwrap(), Some(lease(1)));
    }
}
