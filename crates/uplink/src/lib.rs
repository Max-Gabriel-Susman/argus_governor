//! governor_uplink: the messages between the site and the primary host, one
//! JSON object per line over TCP.
//!
//! A stand-in, so the gateway and the drills have a link to work over until
//! Sparkplug B replaces it in milestone 4b. Its rules carry over: the site
//! speaks first, with a birth message; only the host issues leases; telemetry
//! is kept until the host acknowledges it; and each message stands on its
//! own, so a line that doesn't parse is skipped without losing the ones after
//! it.

use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// The longest line either side accepts, newline included. A peer that sends
/// more without a newline is broken or hostile, and the link ends rather than
/// buffering without limit.
pub const MAX_LINE: usize = 64 * 1024;

/// The site's state at one moment: one telemetry record.
///
/// A record from before reactive power has no `output_var` or `lease_var`.
/// It reads back with 0 var, and with a lease of 0 var if it had a lease,
/// since every lease then was 0 var.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SampleLine")]
pub struct Sample {
    /// When it was taken, in milliseconds since the Unix epoch by the site's
    /// clock, so a replay keeps its original time.
    pub time_ms: u64,
    pub output_w: i32,
    /// The reactive output, positive injecting.
    pub output_var: i32,
    pub soc_permille: u16,
    /// The real setpoint of the lease in force, if there is one.
    pub lease_w: Option<i32>,
    /// The reactive setpoint of the lease in force, if there is one.
    pub lease_var: Option<i32>,
}

/// A sample as it may arrive: from before reactive power, without its two
/// fields.
#[derive(Deserialize)]
struct SampleLine {
    time_ms: u64,
    output_w: i32,
    #[serde(default)]
    output_var: i32,
    soc_permille: u16,
    lease_w: Option<i32>,
    /// Missing, null, or a value: `None`, `Some(None)` and `Some(Some(_))`.
    #[serde(default, deserialize_with = "present")]
    lease_var: Option<Option<i32>>,
}

/// Tells a field that's there, even as null, from one that's missing.
fn present<'de, D: serde::Deserializer<'de>>(field: D) -> Result<Option<Option<i32>>, D::Error> {
    Option::<i32>::deserialize(field).map(Some)
}

impl From<SampleLine> for Sample {
    fn from(line: SampleLine) -> Self {
        Self {
            time_ms: line.time_ms,
            output_w: line.output_w,
            output_var: line.output_var,
            soc_permille: line.soc_permille,
            lease_w: line.lease_w,
            lease_var: line.lease_var.unwrap_or(line.lease_w.map(|_| 0)),
        }
    }
}

/// Where the site's lease stands, as `governor_core::lease::LeaseStatus`
/// says, without the setpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    /// No lease accepted since this start.
    #[default]
    NeverHeld,
    /// A lease in force.
    Valid,
    /// The last lease ran out.
    Lapsed,
}

impl LeaseState {
    /// The number Sparkplug carries it as: 0, 1 and 2, in the order above.
    pub fn code(self) -> u16 {
        match self {
            Self::NeverHeld => 0,
            Self::Valid => 1,
            Self::Lapsed => 2,
        }
    }

    pub fn from_code(code: u16) -> Option<Self> {
        match code {
            0 => Some(Self::NeverHeld),
            1 => Some(Self::Valid),
            2 => Some(Self::Lapsed),
            _ => None,
        }
    }
}

/// Where the PLC's trip stands, as the PLC numbers it in its state register
/// (docs/register-map.md, "The PLC's trip").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlcState {
    /// Latched, with both relays open, until a local reset.
    Tripped,
    /// The contactor closed, waiting for its feedback to settle.
    Starting,
    /// The contactor and the battery's enable both closed.
    Running,
    /// The enable dropped, waiting for the current to fall.
    Stopping,
}

impl PlcState {
    /// The number the PLC and Sparkplug carry it as: 0 to 3, in the order
    /// above.
    pub fn code(self) -> u16 {
        match self {
            Self::Tripped => 0,
            Self::Starting => 1,
            Self::Running => 2,
            Self::Stopping => 3,
        }
    }

    pub fn from_code(code: u16) -> Option<Self> {
        match code {
            0 => Some(Self::Tripped),
            1 => Some(Self::Starting),
            2 => Some(Self::Running),
            3 => Some(Self::Stopping),
            _ => None,
        }
    }

    /// Its name in the register map's state table.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tripped => "TRIPPED",
            Self::Starting => "STARTING",
            Self::Running => "RUNNING",
            Self::Stopping => "STOPPING",
        }
    }
}

impl core::fmt::Display for PlcState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// The site's health at one moment: what the host needs to tell a site
/// that's keeping up from one that's falling behind, beside the telemetry
/// itself. Unlike a telemetry record it isn't stored, numbered or
/// acknowledged: it says how things stand now, sent as each connection
/// opens and every 10 s while it stays up, and a health message lost with
/// the link is replaced by the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    /// When it was taken, in milliseconds since the Unix epoch by the site's
    /// clock.
    pub time_ms: u64,
    pub lease: LeaseState,
    /// How long ago the controller last accepted a lease, by its own clock;
    /// none since this start if absent.
    pub since_renewal_ms: Option<u64>,
    /// Records stored and not yet acknowledged.
    pub backlog: u64,
    /// How old the oldest of them is, from the time it was taken; absent
    /// when there are none.
    pub oldest_unacked_ms: Option<u64>,
    /// Records sent again as replays, per second, since the last health
    /// message on this connection.
    pub replay_per_s: u32,
    /// One sample kept in this many while the store is nearly full (1 when
    /// every sample is kept): see the store's policy when full.
    pub thinning: u32,
    /// Where the PLC's trip stands, as last read; absent with no PLC, or
    /// with none read in the last 500 ms. A site from before the PLC was
    /// read leaves it out of its JSON lines, which reads as absent.
    #[serde(default)]
    pub plc: Option<PlcState>,
}

/// What the site sends the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromSite {
    /// The first message on every connection: which site this is, the boot
    /// nonce its leases have to quote, the last lease sequence it accepted,
    /// so a host that restarted carries on above it, and its telemetry
    /// stream.
    Birth {
        site: String,
        boot_nonce: u64,
        last_lease_sequence: Option<u32>,
        stream: u64,
        /// How many samples the stream has lost so far: ones the site's store
        /// was too full or too broken to take, and ones its link fell too far
        /// behind to receive. A lost sample never gets a sequence number, so
        /// the host sees no gap where it would have been; this count is how
        /// it finds out. It only grows.
        lost: u64,
    },
    /// One record of the site's telemetry stream. `replay` marks a record
    /// that may have gone out before, Sparkplug's `is_historical`; the host
    /// drops any it already has, by (site, stream, sequence). `lost` is the
    /// stream's count of lost samples when the record was sent, as in the
    /// birth.
    Telemetry {
        stream: u64,
        sequence: u64,
        replay: bool,
        lost: u64,
        sample: Sample,
    },
    /// The site's health now, once a second while the link is up. Not a
    /// record: nothing acknowledges it, and a host from before it skips the
    /// line as one it doesn't know.
    Health(Health),
}

/// What the host sends the site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromHost {
    /// Permission to run at `setpoint_w` and `setpoint_var` for
    /// `duration_ms` from receipt. Positive watts discharge and positive
    /// vars inject. A host from before reactive power sends no
    /// `setpoint_var`, which means 0 var.
    Lease {
        issuer: u16,
        boot_nonce: u64,
        sequence: u32,
        setpoint_w: i32,
        #[serde(default)]
        setpoint_var: i32,
        duration_ms: u32,
    },
    /// The host has stored every record of `stream` through `through`, so
    /// the site can delete them.
    Ack { stream: u64, through: u64 },
}

/// Writes one message, as one line, and says how many bytes that took,
/// newline included.
pub async fn send<W, M>(writer: &mut W, message: &M) -> io::Result<usize>
where
    W: AsyncWrite + Unpin,
    M: Serialize,
{
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    Ok(line.len())
}

/// Reads messages a line at a time.
///
/// [`Receiver::next`] is safe to cancel, in a `select!` for example: a line
/// read halfway stays in the receiver for the next call.
pub struct Receiver<R> {
    reader: R,
    line: Vec<u8>,
    /// Every byte taken from the reader so far.
    taken: u64,
}

impl<R: AsyncBufRead + Unpin> Receiver<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
            taken: 0,
        }
    }

    /// How many bytes the receiver has taken from its reader: every line it
    /// has returned, as a message or as an error, newlines included, and
    /// whatever it holds of a line not finished yet. So the bytes of one
    /// line are what this grew by from the end of the line before it,
    /// however many calls it took.
    pub fn taken(&self) -> u64 {
        self.taken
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
            self.taken += take as u64;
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
            setpoint_var: 1100,
            duration_ms: 6000,
        }
    }

    #[test]
    fn a_birth_on_the_wire() {
        let birth = FromSite::Birth {
            site: "bench-1".into(),
            boot_nonce: 7,
            last_lease_sequence: None,
            stream: 9,
            lost: 0,
        };
        assert_eq!(
            serde_json::to_string(&birth).unwrap(),
            r#"{"type":"birth","site":"bench-1","boot_nonce":7,"last_lease_sequence":null,"stream":9,"lost":0}"#
        );
    }

    #[test]
    fn telemetry_on_the_wire() {
        let record = FromSite::Telemetry {
            stream: 9,
            sequence: 42,
            replay: true,
            lost: 2,
            sample: Sample {
                time_ms: 1_764_370_000_000,
                output_w: 3000,
                output_var: -1200,
                soc_permille: 496,
                lease_w: Some(3000),
                lease_var: Some(-1500),
            },
        };
        let line = r#"{"type":"telemetry","stream":9,"sequence":42,"replay":true,"lost":2,"sample":{"time_ms":1764370000000,"output_w":3000,"output_var":-1200,"soc_permille":496,"lease_w":3000,"lease_var":-1500}}"#;
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
        assert_eq!(serde_json::from_str::<FromSite>(line).unwrap(), record);
    }

    #[test]
    fn a_sample_without_a_lease_has_neither_setpoint() {
        let line = r#"{"time_ms":1,"output_w":0,"output_var":0,"soc_permille":496,"lease_w":null,"lease_var":null}"#;
        let sample: Sample = serde_json::from_str(line).unwrap();
        assert_eq!((sample.lease_w, sample.lease_var), (None, None));
    }

    #[test]
    fn a_sample_from_before_reactive_power_reads_back_with_0_var() {
        let leased = r#"{"time_ms":1,"output_w":3000,"soc_permille":496,"lease_w":3000}"#;
        let sample: Sample = serde_json::from_str(leased).unwrap();
        assert_eq!(sample.output_var, 0);
        assert_eq!(sample.lease_var, Some(0), "its lease was 0 var");

        let unleased = r#"{"time_ms":1,"output_w":0,"soc_permille":496,"lease_w":null}"#;
        let sample: Sample = serde_json::from_str(unleased).unwrap();
        assert_eq!(sample.output_var, 0);
        assert_eq!(sample.lease_var, None, "no lease, so no setpoint");
    }

    #[test]
    fn health_on_the_wire() {
        let health = FromSite::Health(Health {
            time_ms: 1_764_370_000_000,
            lease: LeaseState::Lapsed,
            since_renewal_ms: Some(12_500),
            backlog: 40,
            oldest_unacked_ms: None,
            replay_per_s: 0,
            thinning: 1,
            plc: Some(PlcState::Tripped),
        });
        let line = serde_json::to_string(&health).unwrap();
        assert_eq!(
            line,
            r#"{"type":"health","time_ms":1764370000000,"lease":"lapsed","since_renewal_ms":12500,"backlog":40,"oldest_unacked_ms":null,"replay_per_s":0,"thinning":1,"plc":"tripped"}"#
        );
        assert_eq!(serde_json::from_str::<FromSite>(&line).unwrap(), health);
        // Without a PLC it's null, and a line without it at all reads as
        // none.
        let older = r#"{"type":"health","time_ms":1,"lease":"valid","since_renewal_ms":5,"backlog":0,"oldest_unacked_ms":null,"replay_per_s":0,"thinning":1}"#;
        match serde_json::from_str::<FromSite>(older).unwrap() {
            FromSite::Health(h) => assert_eq!(h.plc, None),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_lease_state_reads_back_from_its_code() {
        for state in [LeaseState::NeverHeld, LeaseState::Valid, LeaseState::Lapsed] {
            assert_eq!(LeaseState::from_code(state.code()), Some(state));
        }
        assert_eq!(LeaseState::from_code(3), None);
    }

    #[test]
    fn a_plc_state_reads_back_from_its_code() {
        for code in 0..4 {
            assert_eq!(PlcState::from_code(code).map(PlcState::code), Some(code));
        }
        assert_eq!(PlcState::from_code(4), None);
        assert_eq!(PlcState::Stopping.to_string(), "STOPPING");
    }

    #[test]
    fn an_ack_on_the_wire() {
        let line = r#"{"type":"ack","stream":9,"through":42}"#;
        let ack = FromHost::Ack {
            stream: 9,
            through: 42,
        };
        assert_eq!(serde_json::from_str::<FromHost>(line).unwrap(), ack);
    }

    #[test]
    fn a_lease_on_the_wire() {
        let line = r#"{"type":"lease","issuer":1,"boot_nonce":7,"sequence":3,"setpoint_w":-2500,"setpoint_var":1100,"duration_ms":6000}"#;
        assert_eq!(serde_json::from_str::<FromHost>(line).unwrap(), lease(3));
        assert_eq!(serde_json::to_string(&lease(3)).unwrap(), line);
    }

    #[test]
    fn a_lease_without_vars_from_an_older_host_means_0_var() {
        let line = r#"{"type":"lease","issuer":1,"boot_nonce":7,"sequence":3,"setpoint_w":-2500,"duration_ms":6000}"#;
        let FromHost::Lease { setpoint_var, .. } = serde_json::from_str(line).unwrap() else {
            panic!("expected a lease");
        };
        assert_eq!(setpoint_var, 0);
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
    async fn sending_says_how_many_bytes_went_out() {
        let mut wire = Vec::new();
        let sent = send(&mut wire, &lease(1)).await.unwrap();
        assert_eq!(sent, wire.len(), "every byte written, newline included");
        let ack = FromHost::Ack {
            stream: 9,
            through: 42,
        };
        let more = send(&mut wire, &ack).await.unwrap();
        assert_eq!(more, r#"{"type":"ack","stream":9,"through":42}"#.len() + 1);
        assert_eq!(sent + more, wire.len());
    }

    #[tokio::test]
    async fn the_receiver_counts_every_byte_it_takes() {
        let mut wire = Vec::new();
        let first = send(&mut wire, &lease(1)).await.unwrap() as u64;
        wire.extend_from_slice(b"not json\n");
        let second = send(&mut wire, &lease(2)).await.unwrap() as u64;
        let mut receiver = Receiver::new(&wire[..]);
        assert_eq!(receiver.taken(), 0);
        receiver.next::<FromHost>().await.unwrap();
        assert_eq!(receiver.taken(), first, "one line, newline included");
        receiver.next::<FromHost>().await.unwrap_err();
        assert_eq!(receiver.taken(), first + 9, "a bad line counts too");
        receiver.next::<FromHost>().await.unwrap();
        assert_eq!(receiver.taken(), first + 9 + second);
        assert_eq!(receiver.next::<FromHost>().await.unwrap(), None);
        assert_eq!(receiver.taken(), wire.len() as u64, "the whole wire");
    }

    #[tokio::test]
    async fn a_line_taken_over_cancelled_reads_counts_once() {
        let (mut write, read) = tokio::io::duplex(1024);
        let mut receiver = Receiver::new(BufReader::new(read));
        let mut line = serde_json::to_vec(&lease(1)).unwrap();
        line.push(b'\n');
        let (first, rest) = line.split_at(20);

        write.write_all(first).await.unwrap();
        let waited = tokio::time::timeout(Duration::from_millis(20), receiver.next::<FromHost>());
        assert!(waited.await.is_err());
        assert_eq!(receiver.taken(), 20, "half a line, held for the next call");

        write.write_all(rest).await.unwrap();
        assert_eq!(receiver.next().await.unwrap(), Some(lease(1)));
        assert_eq!(receiver.taken(), line.len() as u64);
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
