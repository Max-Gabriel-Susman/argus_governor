//! The client's session, as a state machine with no I/O: the caller hands
//! it the bytes the broker sent, the time and what it wants to send, and
//! writes out the bytes it gets back and acts on the events.
//!
//! | Phase | What happens | What the client does | Next phase |
//! | --- | --- | --- | --- |
//! | Down | `connect` | queue a CONNECT, clean session, with the will | Waiting for CONNACK |
//! | Waiting for CONNACK | CONNACK, accepted, no session present | `Connected` | Connected |
//! | Waiting for CONNACK | CONNACK, refused | `Closed(Refused)` | Down |
//! | Waiting for CONNACK | any other packet, or a session present | `Closed(Violation)` | Down |
//! | Waiting for CONNACK | no CONNACK within `connack_timeout` | `Closed(ConnAckTimeout)` | Down |
//! | Connected | `publish` at QoS 1 | queue it with a packet identifier, held until its PUBACK | Connected |
//! | Connected | PUBACK, SUBACK or UNSUBACK | `Published`, `Subscribed` or `Unsubscribed` | Connected |
//! | Connected | a PUBLISH | `Message`, and a PUBACK first if it's QoS 1 | Connected |
//! | Connected | nothing sent, or nothing heard, for the keepalive | queue a PINGREQ | Connected |
//! | Connected | no PINGRESP within `pingresp_timeout` of a PINGREQ | `Closed(PingTimeout)` | Down |
//! | Connected | `disconnect` | queue a DISCONNECT, `Closed(Disconnected)` | Down |
//! | any but Down | `connection_lost` | `Closed(Lost)` | Down |
//! | any but Down | bytes that aren't a packet | `Closed(Malformed)` | Down |
//!
//! Whenever the session goes down, each QoS 1 publish still waiting for its
//! PUBACK is reported as `Undelivered`, in the order they were sent (not
//! by identifier, which wraps round), before the `Closed` event. Sessions
//! are always clean (3.1.2.4), so the broker keeps nothing for the next
//! connection and the client resends nothing: what to do with an
//! undelivered message is the caller's decision. Subscriptions end with
//! the connection for the same reason, so the caller subscribes again
//! after each `Connected`.
//!
//! The keepalive counts from the last packet queued: the I/O writes out
//! what [`Client::take_outgoing`] returns as soon as it can, so queued is
//! taken as sent. It also counts from the last packet heard. 3.1.2.10 asks
//! only for the first, which keeps the broker from giving up on the
//! client, but a client that publishes at QoS 0 more often than the
//! keepalive would then never ping, and nothing would tell it that a link
//! that drops packets without closing has lost the broker until TCP gave
//! up. Pinging once nothing has been heard for the keepalive bounds that at
//! the keepalive plus `pingresp_timeout`. A broker closes a connection that's been quiet for one
//! and a half keepalives (3.1.2.10), so `pingresp_timeout` should be well
//! under half the keepalive. It must at least be under the keepalive, or
//! the client would wait in silence for longer than the keepalive, which
//! 3.1.2.10 forbids: `connect` refuses a configuration where it isn't.
//!
//! Section numbers are the MQTT Version 3.1.1 OASIS Standard's.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::Duration;

use governor_core::time::Instant;

use crate::packet::{
    Connect, ConnectReturnCode, DecodeError, EncodeError, Packet, Publish, QoS, Will,
};

/// How the client connects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub client_id: String,
    /// Seconds; 0 turns the keepalive off.
    pub keep_alive_s: u16,
    pub will: Option<Will>,
    pub username: Option<String>,
    pub password: Option<Vec<u8>>,
    /// How long to wait for the CONNACK (3.2: "a reasonable amount of
    /// time").
    pub connack_timeout: Duration,
    /// How long to wait for a PINGRESP (3.1.2.10: "a reasonable amount of
    /// time"). With a keepalive it must be under the keepalive, or
    /// `connect` refuses it.
    pub pingresp_timeout: Duration,
    /// The largest remaining length the client reads. Anything longer
    /// closes the connection as malformed.
    pub max_incoming: usize,
    /// How many QoS 1 publishes, subscriptions and unsubscriptions may wait
    /// for their acknowledgment at once.
    pub max_in_flight: usize,
}

impl Config {
    /// A 30 s keepalive, 10 s for the CONNACK and for each PINGRESP,
    /// packets up to 1 MiB, and 64 packets in flight.
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            keep_alive_s: 30,
            will: None,
            username: None,
            password: None,
            connack_timeout: Duration::from_secs(10),
            pingresp_timeout: Duration::from_secs(10),
            max_incoming: 1 << 20,
            max_in_flight: 64,
        }
    }
}

/// What happened, for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The broker accepted the connection.
    Connected,
    /// A message on a topic the client subscribed to. Its PUBACK, at QoS 1,
    /// is queued already.
    Message(Publish),
    /// The broker acknowledged the QoS 1 publish with this identifier.
    Published {
        packet_id: u16,
    },
    /// The broker answered a subscription: one result per filter, in order,
    /// the QoS granted or None for a refusal.
    Subscribed {
        packet_id: u16,
        results: Vec<Option<QoS>>,
    },
    Unsubscribed {
        packet_id: u16,
    },
    /// A QoS 1 publish whose PUBACK never came before the session went down.
    Undelivered(Publish),
    /// The session is down; `connect` starts a new one.
    Closed(Closed),
}

/// Why the session went down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    /// The caller disconnected.
    Disconnected,
    /// The connection ended under it.
    Lost,
    Refused(ConnectReturnCode),
    ConnAckTimeout,
    PingTimeout,
    /// The broker sent bytes that aren't a packet this client reads.
    Malformed(DecodeError),
    /// The broker sent a packet it shouldn't have.
    Violation(Violation),
}

/// A broker breaking the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    /// Something before the CONNACK (3.2: the first packet from the server
    /// is a CONNACK).
    ConnAckNotFirst,
    /// A session present for a clean session (3.2.2.2).
    SessionPresent,
    /// A second CONNACK.
    SecondConnAck,
    /// An acknowledgment for an identifier with nothing of its kind waiting.
    UnknownPacketId(u16),
    /// A SUBACK without one return code per filter (3.9.3).
    SubAckCount { asked: usize, answered: usize },
    /// A packet only a client sends: CONNECT, SUBSCRIBE, UNSUBSCRIBE,
    /// PINGREQ or DISCONNECT.
    ClientPacket,
}

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("disconnected"),
            Self::Lost => f.write_str("the connection was lost"),
            Self::Refused(code) => write!(f, "the broker refused the connection: {code}"),
            Self::ConnAckTimeout => f.write_str("no CONNACK in time"),
            Self::PingTimeout => f.write_str("no PINGRESP in time"),
            Self::Malformed(e) => write!(f, "the broker sent a malformed packet: {e}"),
            Self::Violation(v) => write!(f, "the broker broke the protocol: {v:?}"),
        }
    }
}

/// Why the client won't do what it was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `connect` while a session is up or starting.
    AlreadyConnected,
    /// A publish, subscription or unsubscription while not connected.
    NotConnected,
    /// `max_in_flight` packets are waiting for acknowledgments already.
    TooManyInFlight,
    /// `connect` with a `pingresp_timeout` not under the keepalive.
    PingRespTimeoutNotUnderKeepAlive,
    Encode(EncodeError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyConnected => f.write_str("already connected"),
            Self::NotConnected => f.write_str("not connected"),
            Self::TooManyInFlight => f.write_str("too many packets waiting for acknowledgments"),
            Self::PingRespTimeoutNotUnderKeepAlive => {
                f.write_str("the PINGRESP timeout must be under the keepalive")
            }
            Self::Encode(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Down,
    AwaitingConnAck { since: Instant },
    Connected,
}

#[derive(Clone, Debug)]
enum Pending {
    /// A QoS 1 publish, with its place in the order publishes were sent.
    Publish {
        publish: Publish,
        sent: u64,
    },
    Subscribe {
        filters: usize,
    },
    Unsubscribe,
}

/// One MQTT 3.1.1 client session after another, on one client ID.
#[derive(Clone, Debug)]
pub struct Client {
    config: Config,
    phase: Phase,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    events: VecDeque<Event>,
    /// Everything waiting for an acknowledgment, by packet identifier.
    pending: BTreeMap<u16, Pending>,
    last_packet_id: u16,
    /// How many QoS 1 publishes have been sent, to order those pending.
    publishes_sent: u64,
    last_sent: Instant,
    /// When the last whole packet came from the broker.
    last_heard: Instant,
    ping_sent: Option<Instant>,
}

impl Client {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            phase: Phase::Down,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            events: VecDeque::new(),
            pending: BTreeMap::new(),
            last_packet_id: 0,
            publishes_sent: 0,
            last_sent: Instant::ZERO,
            last_heard: Instant::ZERO,
            ping_sent: None,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Whether the broker has accepted the connection, and it hasn't ended.
    pub fn is_connected(&self) -> bool {
        self.phase == Phase::Connected
    }

    /// Whether the session is down: never started, or ended.
    pub fn is_down(&self) -> bool {
        self.phase == Phase::Down
    }

    /// Starts a session on a connection the caller has just opened: queues
    /// the CONNECT, and forgets anything left from the last connection.
    pub fn connect(&mut self, now: Instant) -> Result<(), Error> {
        if self.phase != Phase::Down {
            return Err(Error::AlreadyConnected);
        }
        if let Some(keep_alive) = self.keep_alive()
            && self.config.pingresp_timeout >= keep_alive
        {
            return Err(Error::PingRespTimeoutNotUnderKeepAlive);
        }
        let connect = Packet::Connect(Connect {
            client_id: self.config.client_id.clone(),
            clean_session: true,
            keep_alive_s: self.config.keep_alive_s,
            will: self.config.will.clone(),
            username: self.config.username.clone(),
            password: self.config.password.clone(),
        });
        let mut out = Vec::new();
        connect.encode(&mut out).map_err(Error::Encode)?;
        self.outgoing = out;
        self.incoming.clear();
        self.ping_sent = None;
        self.last_sent = now;
        self.last_heard = now;
        self.phase = Phase::AwaitingConnAck { since: now };
        Ok(())
    }

    /// Queues a PUBLISH. At QoS 1 it gets a packet identifier, returned
    /// here, and is held until its PUBACK.
    pub fn publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        qos: QoS,
        retain: bool,
        now: Instant,
    ) -> Result<Option<u16>, Error> {
        self.require_connected()?;
        let packet_id = match qos {
            QoS::AtMostOnce => None,
            QoS::AtLeastOnce => Some(self.next_packet_id()?),
        };
        let publish = Publish {
            topic: topic.to_owned(),
            qos,
            packet_id,
            retain,
            dup: false,
            payload: payload.to_vec(),
        };
        self.queue(&Packet::Publish(publish.clone()), now)?;
        if let Some(id) = packet_id {
            self.publishes_sent += 1;
            let sent = self.publishes_sent;
            self.pending.insert(id, Pending::Publish { publish, sent });
        }
        Ok(packet_id)
    }

    /// Queues a SUBSCRIBE for these filters, and returns its identifier.
    pub fn subscribe(&mut self, filters: &[(&str, QoS)], now: Instant) -> Result<u16, Error> {
        self.require_connected()?;
        let packet_id = self.next_packet_id()?;
        let packet = Packet::Subscribe {
            packet_id,
            filters: filters
                .iter()
                .map(|(filter, qos)| ((*filter).to_owned(), *qos))
                .collect(),
        };
        self.queue(&packet, now)?;
        self.pending.insert(
            packet_id,
            Pending::Subscribe {
                filters: filters.len(),
            },
        );
        Ok(packet_id)
    }

    /// Queues an UNSUBSCRIBE for these filters, and returns its identifier.
    pub fn unsubscribe(&mut self, filters: &[&str], now: Instant) -> Result<u16, Error> {
        self.require_connected()?;
        let packet_id = self.next_packet_id()?;
        let packet = Packet::Unsubscribe {
            packet_id,
            filters: filters.iter().map(|f| (*f).to_owned()).collect(),
        };
        self.queue(&packet, now)?;
        self.pending.insert(packet_id, Pending::Unsubscribe);
        Ok(packet_id)
    }

    /// Ends the session cleanly: queues a DISCONNECT, which the caller
    /// writes out before closing the connection, so the broker discards the
    /// will (3.14.4).
    pub fn disconnect(&mut self, now: Instant) {
        if self.phase == Phase::Down {
            return;
        }
        let _ = self.queue(&Packet::Disconnect, now);
        self.close(Closed::Disconnected);
    }

    /// The connection ended, or failed, under the session.
    pub fn connection_lost(&mut self) {
        if self.phase != Phase::Down {
            self.close(Closed::Lost);
        }
    }

    /// Bytes the broker sent. Anything after the session went down is
    /// ignored.
    pub fn received(&mut self, bytes: &[u8], now: Instant) {
        if self.phase == Phase::Down {
            return;
        }
        self.incoming.extend_from_slice(bytes);
        while self.phase != Phase::Down {
            match Packet::decode(&self.incoming, self.config.max_incoming) {
                Ok(None) => break,
                Ok(Some((packet, used))) => {
                    self.incoming.drain(..used);
                    self.last_heard = now;
                    self.handle(packet, now);
                }
                Err(e) => self.close(Closed::Malformed(e)),
            }
        }
    }

    /// Runs the timers: the CONNACK's, the keepalive and the PINGRESP's.
    /// Call it by [`Client::next_deadline`], and whenever else is handy.
    pub fn tick(&mut self, now: Instant) {
        match self.phase {
            Phase::Down => {}
            Phase::AwaitingConnAck { since } => {
                if now.saturating_duration_since(since) >= self.config.connack_timeout {
                    self.close(Closed::ConnAckTimeout);
                }
            }
            Phase::Connected => {
                if let Some(sent) = self.ping_sent {
                    if now.saturating_duration_since(sent) >= self.config.pingresp_timeout {
                        self.close(Closed::PingTimeout);
                    }
                } else if let Some(keep_alive) = self.keep_alive()
                    && now.saturating_duration_since(self.quiet_since()) >= keep_alive
                {
                    let _ = self.queue(&Packet::PingReq, now);
                    self.ping_sent = Some(now);
                }
            }
        }
    }

    /// When `tick` next has something to do, if ever.
    pub fn next_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Down => None,
            Phase::AwaitingConnAck { since } => {
                Some(since.saturating_add(self.config.connack_timeout))
            }
            Phase::Connected => match self.ping_sent {
                Some(sent) => Some(sent.saturating_add(self.config.pingresp_timeout)),
                None => self
                    .keep_alive()
                    .map(|keep_alive| self.quiet_since().saturating_add(keep_alive)),
            },
        }
    }

    /// The bytes to write to the broker, in order. Taking them empties the
    /// queue.
    pub fn take_outgoing(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }

    /// The next event, oldest first.
    pub fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// What the keepalive counts from: the last packet sent or the last
    /// heard, whichever came first.
    fn quiet_since(&self) -> Instant {
        self.last_sent.min(self.last_heard)
    }

    fn keep_alive(&self) -> Option<Duration> {
        match self.config.keep_alive_s {
            0 => None,
            s => Some(Duration::from_secs(u64::from(s))),
        }
    }

    fn require_connected(&self) -> Result<(), Error> {
        if self.phase == Phase::Connected {
            Ok(())
        } else {
            Err(Error::NotConnected)
        }
    }

    /// The next free identifier after the last one given out, from 1 to
    /// 65,535 and round again (2.3.1).
    fn next_packet_id(&mut self) -> Result<u16, Error> {
        if self.pending.len() >= self.config.max_in_flight {
            return Err(Error::TooManyInFlight);
        }
        let mut id = self.last_packet_id;
        for _ in 0..u16::MAX {
            id = id.checked_add(1).unwrap_or(1);
            if !self.pending.contains_key(&id) {
                self.last_packet_id = id;
                return Ok(id);
            }
        }
        Err(Error::TooManyInFlight)
    }

    fn queue(&mut self, packet: &Packet, now: Instant) -> Result<(), Error> {
        packet.encode(&mut self.outgoing).map_err(Error::Encode)?;
        self.last_sent = now;
        Ok(())
    }

    fn handle(&mut self, packet: Packet, now: Instant) {
        match self.phase {
            Phase::Down => {}
            Phase::AwaitingConnAck { .. } => match packet {
                Packet::ConnAck {
                    code: ConnectReturnCode::Accepted,
                    session_present,
                } => {
                    if session_present {
                        self.close(Closed::Violation(Violation::SessionPresent));
                    } else {
                        self.phase = Phase::Connected;
                        self.events.push_back(Event::Connected);
                    }
                }
                Packet::ConnAck { code, .. } => self.close(Closed::Refused(code)),
                _ => self.close(Closed::Violation(Violation::ConnAckNotFirst)),
            },
            Phase::Connected => self.handle_connected(packet, now),
        }
    }

    fn handle_connected(&mut self, packet: Packet, now: Instant) {
        match packet {
            Packet::ConnAck { .. } => self.close(Closed::Violation(Violation::SecondConnAck)),
            Packet::Publish(publish) => {
                if let Some(packet_id) = publish.packet_id {
                    let _ = self.queue(&Packet::PubAck { packet_id }, now);
                }
                self.events.push_back(Event::Message(publish));
            }
            Packet::PubAck { packet_id } => {
                if let Some(Pending::Publish { .. }) = self.pending.get(&packet_id) {
                    self.pending.remove(&packet_id);
                    self.events.push_back(Event::Published { packet_id });
                } else {
                    self.unknown(packet_id);
                }
            }
            Packet::SubAck { packet_id, results } => {
                if let Some(&Pending::Subscribe { filters }) = self.pending.get(&packet_id) {
                    if results.len() == filters {
                        self.pending.remove(&packet_id);
                        self.events
                            .push_back(Event::Subscribed { packet_id, results });
                    } else {
                        self.close(Closed::Violation(Violation::SubAckCount {
                            asked: filters,
                            answered: results.len(),
                        }));
                    }
                } else {
                    self.unknown(packet_id);
                }
            }
            Packet::UnsubAck { packet_id } => {
                if let Some(Pending::Unsubscribe) = self.pending.get(&packet_id) {
                    self.pending.remove(&packet_id);
                    self.events.push_back(Event::Unsubscribed { packet_id });
                } else {
                    self.unknown(packet_id);
                }
            }
            Packet::PingResp => self.ping_sent = None,
            Packet::Connect(_)
            | Packet::Subscribe { .. }
            | Packet::Unsubscribe { .. }
            | Packet::PingReq
            | Packet::Disconnect => self.close(Closed::Violation(Violation::ClientPacket)),
        }
    }

    fn unknown(&mut self, packet_id: u16) {
        self.close(Closed::Violation(Violation::UnknownPacketId(packet_id)));
    }

    fn close(&mut self, reason: Closed) {
        // A clean disconnect still has its DISCONNECT to write; any other
        // end means the connection is gone, and so is what was queued.
        if reason != Closed::Disconnected {
            self.outgoing.clear();
        }
        self.incoming.clear();
        self.ping_sent = None;
        self.phase = Phase::Down;
        let mut undelivered: Vec<(u64, Publish)> = std::mem::take(&mut self.pending)
            .into_values()
            .filter_map(|pending| match pending {
                Pending::Publish { publish, sent } => Some((sent, publish)),
                Pending::Subscribe { .. } | Pending::Unsubscribe => None,
            })
            .collect();
        undelivered.sort_unstable_by_key(|(sent, _)| *sent);
        self.events.extend(
            undelivered
                .into_iter()
                .map(|(_, publish)| Event::Undelivered(publish)),
        );
        self.events.push_back(Event::Closed(reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 1 << 20;

    fn at(ms: u64) -> Instant {
        Instant::from_millis(ms)
    }

    /// Every packet in the client's outgoing bytes.
    fn sent(client: &mut Client) -> Vec<Packet> {
        let bytes = client.take_outgoing();
        let mut rest = &bytes[..];
        let mut packets = Vec::new();
        while !rest.is_empty() {
            let (packet, used) = Packet::decode(rest, LIMIT).unwrap().unwrap();
            packets.push(packet);
            rest = &rest[used..];
        }
        packets
    }

    #[test]
    fn why_a_session_closed_or_a_call_failed_reads_as_a_sentence() {
        assert_eq!(
            Closed::Refused(ConnectReturnCode::NotAuthorized).to_string(),
            "the broker refused the connection: not authorized"
        );
        assert_eq!(Closed::PingTimeout.to_string(), "no PINGRESP in time");
        assert_eq!(
            Error::PingRespTimeoutNotUnderKeepAlive.to_string(),
            "the PINGRESP timeout must be under the keepalive"
        );
        assert_eq!(
            Error::Encode(EncodeError::ZeroPacketId).to_string(),
            "a packet identifier of 0"
        );
    }

    fn events(client: &mut Client) -> Vec<Event> {
        std::iter::from_fn(|| client.next_event()).collect()
    }

    fn feed(client: &mut Client, packet: Packet, now: Instant) {
        client.received(&packet.to_bytes().unwrap(), now);
    }

    fn accepted() -> Packet {
        Packet::ConnAck {
            session_present: false,
            code: ConnectReturnCode::Accepted,
        }
    }

    fn config() -> Config {
        let mut config = Config::new("site-1");
        config.keep_alive_s = 5;
        config.pingresp_timeout = Duration::from_secs(2);
        config.connack_timeout = Duration::from_secs(3);
        config
    }

    fn connected(config: Config) -> Client {
        let mut client = Client::new(config);
        client.connect(at(0)).unwrap();
        sent(&mut client);
        feed(&mut client, accepted(), at(0));
        assert_eq!(events(&mut client), [Event::Connected]);
        client
    }

    fn message(topic: &str, qos: QoS, packet_id: Option<u16>) -> Publish {
        Publish {
            topic: topic.into(),
            qos,
            packet_id,
            retain: false,
            dup: false,
            payload: b"x".to_vec(),
        }
    }

    #[test]
    fn connect_sends_a_clean_session_with_the_will_and_credentials() {
        let mut config = config();
        config.will = Some(Will {
            topic: "spBv1.0/g/NDEATH/site-1".into(),
            message: vec![1, 2],
            qos: QoS::AtLeastOnce,
            retain: false,
        });
        config.username = Some("site-1".into());
        config.password = Some(b"secret".to_vec());
        let mut client = Client::new(config.clone());
        client.connect(at(0)).unwrap();
        assert_eq!(
            sent(&mut client),
            [Packet::Connect(Connect {
                client_id: "site-1".into(),
                clean_session: true,
                keep_alive_s: 5,
                will: config.will,
                username: config.username,
                password: config.password,
            })]
        );
        assert!(!client.is_connected());
        feed(&mut client, accepted(), at(10));
        assert!(client.is_connected());
        assert_eq!(events(&mut client), [Event::Connected]);
    }

    #[test]
    fn a_second_connect_while_up_is_refused() {
        let mut client = Client::new(config());
        client.connect(at(0)).unwrap();
        assert_eq!(client.connect(at(1)), Err(Error::AlreadyConnected));
        feed(&mut client, accepted(), at(2));
        assert_eq!(client.connect(at(3)), Err(Error::AlreadyConnected));
    }

    #[test]
    fn a_refused_connection_reports_its_return_code() {
        let mut client = Client::new(config());
        client.connect(at(0)).unwrap();
        feed(
            &mut client,
            Packet::ConnAck {
                session_present: false,
                code: ConnectReturnCode::NotAuthorized,
            },
            at(1),
        );
        assert!(client.is_down());
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Refused(
                ConnectReturnCode::NotAuthorized
            ))]
        );
    }

    #[test]
    fn a_session_present_on_a_clean_session_is_a_violation() {
        let mut client = Client::new(config());
        client.connect(at(0)).unwrap();
        feed(
            &mut client,
            Packet::ConnAck {
                session_present: true,
                code: ConnectReturnCode::Accepted,
            },
            at(1),
        );
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Violation(Violation::SessionPresent))]
        );
    }

    #[test]
    fn anything_before_the_connack_is_a_violation() {
        let mut client = Client::new(config());
        client.connect(at(0)).unwrap();
        feed(&mut client, Packet::PingResp, at(1));
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Violation(Violation::ConnAckNotFirst))]
        );
    }

    #[test]
    fn no_connack_in_time_closes_the_session() {
        let mut client = Client::new(config());
        client.connect(at(1_000)).unwrap();
        assert_eq!(client.next_deadline(), Some(at(4_000)));
        client.tick(at(3_999));
        assert!(events(&mut client).is_empty());
        client.tick(at(4_000));
        assert_eq!(events(&mut client), [Event::Closed(Closed::ConnAckTimeout)]);
        assert_eq!(client.next_deadline(), None);
    }

    #[test]
    fn nothing_goes_out_before_the_connection_is_accepted() {
        let mut client = Client::new(config());
        assert_eq!(
            client.publish("t", b"", QoS::AtMostOnce, false, at(0)),
            Err(Error::NotConnected)
        );
        client.connect(at(0)).unwrap();
        assert_eq!(
            client.subscribe(&[("t", QoS::AtMostOnce)], at(0)),
            Err(Error::NotConnected)
        );
        assert_eq!(client.unsubscribe(&["t"], at(0)), Err(Error::NotConnected));
    }

    #[test]
    fn a_qos_0_publish_goes_out_with_no_identifier_and_nothing_held() {
        let mut client = connected(config());
        assert_eq!(
            client.publish("a/b", b"x", QoS::AtMostOnce, true, at(1)),
            Ok(None)
        );
        let mut expected = message("a/b", QoS::AtMostOnce, None);
        expected.retain = true;
        assert_eq!(sent(&mut client), [Packet::Publish(expected)]);
        client.connection_lost();
        assert_eq!(events(&mut client), [Event::Closed(Closed::Lost)]);
    }

    #[test]
    fn a_qos_1_publish_is_held_until_its_puback() {
        let mut client = connected(config());
        let id = client
            .publish("a/b", b"x", QoS::AtLeastOnce, false, at(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            sent(&mut client),
            [Packet::Publish(message("a/b", QoS::AtLeastOnce, Some(id)))]
        );
        feed(&mut client, Packet::PubAck { packet_id: id }, at(2));
        assert_eq!(events(&mut client), [Event::Published { packet_id: id }]);
        client.connection_lost();
        assert_eq!(events(&mut client), [Event::Closed(Closed::Lost)]);
    }

    #[test]
    fn unacknowledged_publishes_are_reported_when_the_connection_drops() {
        let mut client = connected(config());
        let a = client
            .publish("a", b"x", QoS::AtLeastOnce, false, at(1))
            .unwrap();
        let b = client
            .publish("b", b"x", QoS::AtLeastOnce, false, at(1))
            .unwrap();
        feed(
            &mut client,
            Packet::PubAck {
                packet_id: a.unwrap(),
            },
            at(2),
        );
        client.connection_lost();
        assert_eq!(
            events(&mut client),
            [
                Event::Published {
                    packet_id: a.unwrap()
                },
                Event::Undelivered(message("b", QoS::AtLeastOnce, b)),
                Event::Closed(Closed::Lost),
            ]
        );
        // The next session starts with nothing held.
        client.connect(at(3)).unwrap();
        feed(&mut client, accepted(), at(3));
        client.disconnect(at(4));
        assert_eq!(
            events(&mut client),
            [Event::Connected, Event::Closed(Closed::Disconnected)]
        );
    }

    #[test]
    fn a_clean_disconnect_reports_what_was_unacknowledged_and_keeps_its_disconnect() {
        let mut client = connected(config());
        let id = client
            .publish("a", b"x", QoS::AtLeastOnce, false, at(1))
            .unwrap();
        sent(&mut client);
        client.disconnect(at(2));
        assert_eq!(sent(&mut client), [Packet::Disconnect]);
        assert_eq!(
            events(&mut client),
            [
                Event::Undelivered(message("a", QoS::AtLeastOnce, id)),
                Event::Closed(Closed::Disconnected),
            ]
        );
        assert!(client.is_down());
    }

    #[test]
    fn a_lost_connection_drops_what_was_still_to_be_written() {
        let mut client = connected(config());
        client
            .publish("a", b"x", QoS::AtMostOnce, false, at(1))
            .unwrap();
        client.connection_lost();
        assert!(client.take_outgoing().is_empty());
    }

    #[test]
    fn undelivered_publishes_come_out_in_send_order_after_identifiers_wrap() {
        let mut client = connected(config());
        client.last_packet_id = u16::MAX - 2;
        let mut ids = Vec::new();
        for topic in ["first", "second", "third", "fourth"] {
            let id = client
                .publish(topic, b"x", QoS::AtLeastOnce, false, at(1))
                .unwrap();
            ids.push(id);
        }
        assert_eq!(
            ids,
            [Some(u16::MAX - 1), Some(u16::MAX), Some(1), Some(2)],
            "the identifiers should wrap past 65,535 to 1"
        );
        feed(
            &mut client,
            Packet::PubAck {
                packet_id: u16::MAX,
            },
            at(2),
        );
        client.connection_lost();
        assert_eq!(
            events(&mut client),
            [
                Event::Published {
                    packet_id: u16::MAX
                },
                Event::Undelivered(message("first", QoS::AtLeastOnce, ids[0])),
                Event::Undelivered(message("third", QoS::AtLeastOnce, ids[2])),
                Event::Undelivered(message("fourth", QoS::AtLeastOnce, ids[3])),
                Event::Closed(Closed::Lost),
            ]
        );
    }

    #[test]
    fn packet_identifiers_are_never_0_and_skip_those_in_use() {
        let mut config = config();
        config.max_in_flight = 3;
        let mut client = connected(config);
        client.last_packet_id = u16::MAX - 1;
        let first = client
            .publish("a", b"", QoS::AtLeastOnce, false, at(1))
            .unwrap();
        assert_eq!(first, Some(u16::MAX));
        let second = client.subscribe(&[("a", QoS::AtLeastOnce)], at(1)).unwrap();
        assert_eq!(second, 1);
        // Then 2, which fills the limit of three. Once 1's SUBACK frees
        // it, the next identifier after 65,534 skips 65,535, still in use,
        // and 0, and takes 1.
        let third = client.unsubscribe(&["a"], at(1)).unwrap();
        assert_eq!(third, 2);
        assert_eq!(
            client.publish("a", b"", QoS::AtLeastOnce, false, at(1)),
            Err(Error::TooManyInFlight)
        );
        feed(
            &mut client,
            Packet::SubAck {
                packet_id: 1,
                results: vec![Some(QoS::AtLeastOnce)],
            },
            at(2),
        );
        client.last_packet_id = u16::MAX - 1;
        assert_eq!(
            client.publish("a", b"", QoS::AtLeastOnce, false, at(3)),
            Ok(Some(1))
        );
    }

    #[test]
    fn a_qos_1_message_is_acknowledged_and_handed_on() {
        let mut client = connected(config());
        let incoming = message("cmd", QoS::AtLeastOnce, Some(77));
        feed(&mut client, Packet::Publish(incoming.clone()), at(1));
        assert_eq!(sent(&mut client), [Packet::PubAck { packet_id: 77 }]);
        assert_eq!(events(&mut client), [Event::Message(incoming)]);
    }

    #[test]
    fn a_resent_qos_1_message_is_acknowledged_and_handed_on_again() {
        // The broker resends with DUP set when it didn't see the PUBACK
        // (4.3.2), so the client acknowledges it again, and hands it on
        // again: at least once means the caller may see a message twice.
        let mut client = connected(config());
        let first = message("cmd", QoS::AtLeastOnce, Some(77));
        let mut again = first.clone();
        again.dup = true;
        feed(&mut client, Packet::Publish(first.clone()), at(1));
        feed(&mut client, Packet::Publish(again.clone()), at(2));
        assert_eq!(
            sent(&mut client),
            [
                Packet::PubAck { packet_id: 77 },
                Packet::PubAck { packet_id: 77 }
            ]
        );
        assert_eq!(
            events(&mut client),
            [Event::Message(first), Event::Message(again)]
        );
    }

    #[test]
    fn a_qos_0_message_is_handed_on_with_no_acknowledgment() {
        let mut client = connected(config());
        let incoming = message("cmd", QoS::AtMostOnce, None);
        feed(&mut client, Packet::Publish(incoming.clone()), at(1));
        assert!(sent(&mut client).is_empty());
        assert_eq!(events(&mut client), [Event::Message(incoming)]);
    }

    #[test]
    fn subscribe_and_unsubscribe_are_answered_by_identifier() {
        let mut client = connected(config());
        let id = client
            .subscribe(&[("a/#", QoS::AtLeastOnce), ("b", QoS::AtMostOnce)], at(1))
            .unwrap();
        assert_eq!(
            sent(&mut client),
            [Packet::Subscribe {
                packet_id: id,
                filters: vec![
                    ("a/#".into(), QoS::AtLeastOnce),
                    ("b".into(), QoS::AtMostOnce)
                ],
            }]
        );
        let results = vec![Some(QoS::AtLeastOnce), None];
        feed(
            &mut client,
            Packet::SubAck {
                packet_id: id,
                results: results.clone(),
            },
            at(2),
        );
        let un = client.unsubscribe(&["a/#"], at(3)).unwrap();
        feed(&mut client, Packet::UnsubAck { packet_id: un }, at(4));
        assert_eq!(
            events(&mut client),
            [
                Event::Subscribed {
                    packet_id: id,
                    results
                },
                Event::Unsubscribed { packet_id: un },
            ]
        );
    }

    #[test]
    fn a_suback_with_the_wrong_number_of_results_is_a_violation() {
        let mut client = connected(config());
        let id = client
            .subscribe(&[("a", QoS::AtLeastOnce), ("b", QoS::AtLeastOnce)], at(1))
            .unwrap();
        feed(
            &mut client,
            Packet::SubAck {
                packet_id: id,
                results: vec![Some(QoS::AtLeastOnce)],
            },
            at(2),
        );
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Violation(Violation::SubAckCount {
                asked: 2,
                answered: 1
            }))]
        );
    }

    #[test]
    fn an_acknowledgment_for_nothing_of_its_kind_is_a_violation() {
        let mut client = connected(config());
        let publish = client
            .publish("a", b"x", QoS::AtLeastOnce, false, at(1))
            .unwrap();
        let sub = client.subscribe(&[("a", QoS::AtMostOnce)], at(1)).unwrap();
        // An UNSUBACK for the subscription: it stays a violation, and the
        // publish is still reported undelivered.
        feed(&mut client, Packet::UnsubAck { packet_id: sub }, at(2));
        assert_eq!(
            events(&mut client),
            [
                Event::Undelivered(message("a", QoS::AtLeastOnce, publish)),
                Event::Closed(Closed::Violation(Violation::UnknownPacketId(sub))),
            ]
        );
        let mut client = connected(config());
        let sub = client.subscribe(&[("a", QoS::AtMostOnce)], at(1)).unwrap();
        feed(&mut client, Packet::PubAck { packet_id: sub }, at(2));
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Violation(
                Violation::UnknownPacketId(sub)
            ))]
        );
        let mut client = connected(config());
        feed(&mut client, Packet::PubAck { packet_id: 9 }, at(2));
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Violation(
                Violation::UnknownPacketId(9)
            ))]
        );
    }

    #[test]
    fn packets_only_a_client_sends_are_violations() {
        let client_packets = [
            Packet::PingReq,
            Packet::Disconnect,
            Packet::Subscribe {
                packet_id: 1,
                filters: vec![("a".into(), QoS::AtMostOnce)],
            },
            Packet::Unsubscribe {
                packet_id: 1,
                filters: vec!["a".into()],
            },
        ];
        for packet in client_packets {
            let mut client = connected(config());
            feed(&mut client, packet, at(1));
            assert_eq!(
                events(&mut client),
                [Event::Closed(Closed::Violation(Violation::ClientPacket))]
            );
        }
        let mut client = connected(config());
        feed(&mut client, accepted(), at(1));
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Violation(Violation::SecondConnAck))]
        );
    }

    #[test]
    fn a_pingreq_goes_out_when_nothing_has_been_sent_for_the_keepalive() {
        let mut client = connected(config());
        assert_eq!(client.next_deadline(), Some(at(5_000)));
        client.tick(at(4_999));
        assert!(sent(&mut client).is_empty());
        client.tick(at(5_000));
        assert_eq!(sent(&mut client), [Packet::PingReq]);
        assert_eq!(client.next_deadline(), Some(at(7_000)));
        // Only one PINGREQ at a time.
        client.tick(at(6_000));
        assert!(sent(&mut client).is_empty());
        feed(&mut client, Packet::PingResp, at(6_500));
        assert_eq!(client.next_deadline(), Some(at(10_000)));
        client.tick(at(9_999));
        assert!(sent(&mut client).is_empty());
        client.tick(at(10_000));
        assert_eq!(sent(&mut client), [Packet::PingReq]);
        assert!(events(&mut client).is_empty());
    }

    #[test]
    fn any_packet_sent_puts_the_pingreq_off() {
        let mut client = connected(config());
        feed(
            &mut client,
            Packet::Publish(message("b", QoS::AtMostOnce, None)),
            at(4_500),
        );
        events(&mut client);
        client
            .publish("a", b"x", QoS::AtMostOnce, false, at(4_000))
            .unwrap();
        sent(&mut client);
        assert_eq!(client.next_deadline(), Some(at(9_000)));
        client.tick(at(8_999));
        assert!(sent(&mut client).is_empty());
        client.tick(at(9_000));
        assert_eq!(sent(&mut client), [Packet::PingReq]);
    }

    #[test]
    fn any_packet_heard_puts_the_pingreq_off() {
        let mut client = connected(config());
        client
            .publish("a", b"x", QoS::AtMostOnce, false, at(4_500))
            .unwrap();
        sent(&mut client);
        feed(
            &mut client,
            Packet::Publish(message("b", QoS::AtMostOnce, None)),
            at(4_000),
        );
        events(&mut client);
        assert_eq!(client.next_deadline(), Some(at(9_000)));
        client.tick(at(8_999));
        assert!(sent(&mut client).is_empty());
        client.tick(at(9_000));
        assert_eq!(sent(&mut client), [Packet::PingReq]);
    }

    #[test]
    fn a_client_that_keeps_publishing_still_pings_a_broker_it_hasnt_heard_from() {
        // A link that drops packets without closing: the client publishes
        // at QoS 0 every second and hears nothing back. It pings once
        // nothing has been heard for the keepalive, and ends the session
        // when the PINGRESP doesn't come, rather than waiting for TCP.
        let mut client = connected(config());
        for second in 1..5 {
            client
                .publish("a", b"x", QoS::AtMostOnce, false, at(second * 1_000))
                .unwrap();
            sent(&mut client);
            client.tick(at(second * 1_000));
            assert!(sent(&mut client).is_empty());
        }
        assert_eq!(client.next_deadline(), Some(at(5_000)));
        client.tick(at(5_000));
        assert_eq!(sent(&mut client), [Packet::PingReq]);
        client
            .publish("a", b"x", QoS::AtMostOnce, false, at(6_000))
            .unwrap();
        sent(&mut client);
        client.tick(at(6_999));
        assert!(client.is_connected());
        client.tick(at(7_000));
        assert!(client.is_down());
        assert_eq!(events(&mut client), [Event::Closed(Closed::PingTimeout)]);
    }

    #[test]
    fn an_unanswered_pingreq_closes_the_session() {
        let mut client = connected(config());
        let id = client
            .publish("a", b"x", QoS::AtLeastOnce, false, at(0))
            .unwrap();
        client.tick(at(5_000));
        client.tick(at(6_999));
        assert!(client.is_connected());
        client.tick(at(7_000));
        assert!(client.is_down());
        assert_eq!(
            events(&mut client),
            [
                Event::Undelivered(message("a", QoS::AtLeastOnce, id)),
                Event::Closed(Closed::PingTimeout),
            ]
        );
    }

    #[test]
    fn a_pingresp_timeout_not_under_the_keepalive_is_refused() {
        // Waiting 5 s for a PINGRESP on a 5 s keepalive would leave the
        // client quiet for longer than the keepalive (3.1.2.10).
        for timeout_ms in [5_000, 5_001, 60_000] {
            let mut over = config();
            over.pingresp_timeout = Duration::from_millis(timeout_ms);
            let mut client = Client::new(over);
            assert_eq!(
                client.connect(at(0)),
                Err(Error::PingRespTimeoutNotUnderKeepAlive),
                "{timeout_ms} ms"
            );
            assert!(client.is_down());
            assert!(client.take_outgoing().is_empty(), "nothing goes out");
            assert_eq!(client.next_deadline(), None);
        }
        let mut under = config();
        under.pingresp_timeout = Duration::from_millis(4_999);
        assert_eq!(Client::new(under).connect(at(0)), Ok(()));
        // With no keepalive there are no PINGREQs, and no wait to bound.
        let mut no_keep_alive = config();
        no_keep_alive.keep_alive_s = 0;
        no_keep_alive.pingresp_timeout = Duration::from_secs(60);
        assert_eq!(Client::new(no_keep_alive).connect(at(0)), Ok(()));
    }

    #[test]
    fn a_keepalive_of_0_sends_no_pingreq() {
        let mut config = config();
        config.keep_alive_s = 0;
        let mut client = connected(config);
        assert_eq!(client.next_deadline(), None);
        client.tick(at(1_000_000));
        assert!(sent(&mut client).is_empty());
        assert!(client.is_connected());
    }

    #[test]
    fn packets_split_anywhere_are_read_whole() {
        let mut client = Client::new(config());
        client.connect(at(0)).unwrap();
        let mut bytes = accepted().to_bytes().unwrap();
        let incoming = message("cmd", QoS::AtLeastOnce, Some(5));
        Packet::Publish(incoming.clone())
            .encode(&mut bytes)
            .unwrap();
        for byte in bytes {
            client.received(&[byte], at(1));
        }
        assert_eq!(
            events(&mut client),
            [Event::Connected, Event::Message(incoming)]
        );
    }

    #[test]
    fn malformed_bytes_close_the_session_and_the_rest_is_ignored() {
        let mut client = connected(config());
        client.received(&[0x30, 0x02, 0x00, 0x00, 0xd0, 0x00], at(1));
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Malformed(DecodeError::Topic(
                crate::packet::TopicError::Empty
            )))]
        );
        client.received(&[0xd0, 0x00], at(2));
        assert!(events(&mut client).is_empty());
    }

    #[test]
    fn a_packet_over_the_limit_closes_the_session_before_it_arrives() {
        let mut config = config();
        config.max_incoming = 100;
        let mut client = connected(config);
        client.received(&[0x30, 0x65], at(1));
        assert_eq!(
            events(&mut client),
            [Event::Closed(Closed::Malformed(DecodeError::TooLarge {
                length: 101,
                limit: 100
            }))]
        );
    }
}
