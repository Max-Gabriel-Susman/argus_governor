//! The task that runs a [`Client`] over a stream, for the gateway and the
//! stand-in host alike (the `tokio` feature).
//!
//! [`spawn`] takes a stream the caller has already opened (TCP, or TLS from
//! [`crate::tls`]), queues the CONNECT and starts a task that owns the
//! stream and the session. The task loops:
//!
//! 1. it writes out whatever the session has queued, at once, which is what
//!    the session's keepalive counts on. A write the stream hasn't taken
//!    within the PINGRESP timeout ends the session as a lost connection:
//!    while it waits the task reads nothing and runs no timers, and a
//!    broker that has stopped reading couldn't answer a ping in that time
//!    either;
//! 2. it hands on the session's events, in order, through the channel
//!    [`spawn`] returns, and ends once the session is down;
//! 3. it waits for whichever comes first: bytes from the broker (or the end
//!    of the stream, which is a lost connection), a request from a
//!    [`Handle`], or the session's next deadline, when it runs the timers.
//!
//! One task is one connection. When it ends it shuts the stream down
//! (giving up on that too after the PINGRESP timeout), and the channel's
//! last event is `Closed`, with the reason. Reconnecting is
//! the caller's business: open a new stream and call [`spawn`] again.
//!
//! The events channel is unbounded, so the task never waits for the caller
//! and the caller can wait on a [`Handle`] request without reading events
//! first. What it holds is bounded by what the broker sends. Requests go the
//! other way through a bounded channel, so a caller publishing faster than
//! the task writes waits for it.
//!
//! If every [`Handle`] is dropped, the task closes the connection without a
//! DISCONNECT, so the broker publishes the will, as it would if the process
//! had died. [`Handle::disconnect`] is the clean way out.

use std::time::Duration;

use governor_core::time::Instant;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::client::{Client, Config, Error, Event};
use crate::packet::QoS;

/// The most bytes read from the stream at once.
const READ_SIZE: usize = 8 * 1024;

/// How many requests from the handles may wait for the task.
const REQUESTS: usize = 32;

/// Where the task gets the time: the caller's monotonic clock, the same one
/// it gives the core. Any `Fn() -> Instant` will do.
pub trait Clock: Send + 'static {
    fn now(&self) -> Instant;
}

impl<F: Fn() -> Instant + Send + 'static> Clock for F {
    fn now(&self) -> Instant {
        self()
    }
}

enum Request {
    Publish {
        topic: String,
        payload: Vec<u8>,
        qos: QoS,
        retain: bool,
        reply: oneshot::Sender<Result<Option<u16>, Error>>,
    },
    Subscribe {
        filters: Vec<(String, QoS)>,
        reply: oneshot::Sender<Result<u16, Error>>,
    },
    Unsubscribe {
        filters: Vec<String>,
        reply: oneshot::Sender<Result<u16, Error>>,
    },
    Disconnect {
        done: oneshot::Sender<()>,
    },
}

/// Asks the task to publish, subscribe, unsubscribe or disconnect. Clones
/// share the one connection. Once the task has ended, every request but
/// `disconnect` fails with [`Error::NotConnected`].
#[derive(Clone, Debug)]
pub struct Handle {
    requests: mpsc::Sender<Request>,
}

impl Handle {
    /// Publishes, as [`Client::publish`] does: at QoS 1 the identifier comes
    /// back, and the PUBACK arrives later as [`Event::Published`].
    pub async fn publish(
        &self,
        topic: &str,
        payload: &[u8],
        qos: QoS,
        retain: bool,
    ) -> Result<Option<u16>, Error> {
        let (reply, answer) = oneshot::channel();
        self.ask(
            Request::Publish {
                topic: topic.to_owned(),
                payload: payload.to_vec(),
                qos,
                retain,
                reply,
            },
            answer,
        )
        .await
    }

    /// Subscribes, as [`Client::subscribe`] does. The SUBACK arrives later
    /// as [`Event::Subscribed`].
    pub async fn subscribe(&self, filters: &[(&str, QoS)]) -> Result<u16, Error> {
        let (reply, answer) = oneshot::channel();
        let filters = filters
            .iter()
            .map(|(filter, qos)| ((*filter).to_owned(), *qos))
            .collect();
        self.ask(Request::Subscribe { filters, reply }, answer)
            .await
    }

    /// Unsubscribes, as [`Client::unsubscribe`] does.
    pub async fn unsubscribe(&self, filters: &[&str]) -> Result<u16, Error> {
        let (reply, answer) = oneshot::channel();
        let filters = filters.iter().map(|f| (*f).to_owned()).collect();
        self.ask(Request::Unsubscribe { filters, reply }, answer)
            .await
    }

    /// Ends the session cleanly, so the broker discards the will, and
    /// returns once the DISCONNECT is written and the stream shut down, or
    /// at once if the task has ended already. Each of the two is given up
    /// on after the PINGRESP timeout, so this returns within about twice
    /// that.
    pub async fn disconnect(&self) {
        let (done, finished) = oneshot::channel();
        if self
            .requests
            .send(Request::Disconnect { done })
            .await
            .is_ok()
        {
            let _ = finished.await;
        }
    }

    async fn ask<T>(
        &self,
        request: Request,
        answer: oneshot::Receiver<Result<T, Error>>,
    ) -> Result<T, Error> {
        self.requests
            .send(request)
            .await
            .map_err(|_| Error::NotConnected)?;
        answer.await.unwrap_or(Err(Error::NotConnected))
    }
}

/// Starts a session on `stream`, which the caller has just opened, in a
/// task of its own on the current tokio runtime. Fails only if
/// [`Client::connect`] refuses (a will topic with a wildcard, say, or a
/// PINGRESP timeout not under the keepalive), before anything is sent.
pub fn spawn<S, C>(
    config: Config,
    stream: S,
    clock: C,
) -> Result<(Handle, mpsc::UnboundedReceiver<Event>), Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    C: Clock,
{
    let mut client = Client::new(config);
    client.connect(clock.now())?;
    let (requests, incoming) = mpsc::channel(REQUESTS);
    let (events, received) = mpsc::unbounded_channel();
    tokio::spawn(run(client, stream, clock, incoming, events));
    Ok((Handle { requests }, received))
}

async fn run<S, C>(
    mut client: Client,
    mut stream: S,
    clock: C,
    mut requests: mpsc::Receiver<Request>,
    events: mpsc::UnboundedSender<Event>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    C: Clock,
{
    let mut buffer = vec![0; READ_SIZE];
    let mut disconnected = None;
    let write_limit = client.config().pingresp_timeout;
    loop {
        let out = client.take_outgoing();
        if !out.is_empty() && write(&mut stream, &out, write_limit).await.is_err() {
            client.connection_lost();
        }
        while let Some(event) = client.next_event() {
            // A caller that has stopped listening still gets its requests
            // served, so a send that fails is no reason to stop.
            let _ = events.send(event);
        }
        if client.is_down() {
            break;
        }
        let wait = client
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(clock.now()));
        let timer = tokio::time::sleep(wait.unwrap_or(Duration::ZERO));
        tokio::select! {
            read = stream.read(&mut buffer) => match read {
                Ok(0) | Err(_) => client.connection_lost(),
                Ok(n) => client.received(&buffer[..n], clock.now()),
            },
            request = requests.recv() => match request {
                Some(request) => serve(&mut client, request, &clock, &mut disconnected),
                // Every handle is gone: drop the connection, will and all.
                None => client.connection_lost(),
            },
            () = timer, if wait.is_some() => client.tick(clock.now()),
        }
    }
    let _ = tokio::time::timeout(write_limit, stream.shutdown()).await;
    if let Some(done) = disconnected {
        let _ = done.send(());
    }
}

fn serve<C: Clock>(
    client: &mut Client,
    request: Request,
    clock: &C,
    disconnected: &mut Option<oneshot::Sender<()>>,
) {
    let now = clock.now();
    match request {
        Request::Publish {
            topic,
            payload,
            qos,
            retain,
            reply,
        } => {
            let _ = reply.send(client.publish(&topic, &payload, qos, retain, now));
        }
        Request::Subscribe { filters, reply } => {
            let filters: Vec<(&str, QoS)> = filters
                .iter()
                .map(|(filter, qos)| (filter.as_str(), *qos))
                .collect();
            let _ = reply.send(client.subscribe(&filters, now));
        }
        Request::Unsubscribe { filters, reply } => {
            let filters: Vec<&str> = filters.iter().map(String::as_str).collect();
            let _ = reply.send(client.unsubscribe(&filters, now));
        }
        Request::Disconnect { done } => {
            client.disconnect(now);
            *disconnected = Some(done);
        }
    }
}

/// Writes `bytes` out, or fails once `limit` has passed without the stream
/// taking them all.
async fn write<S: AsyncWrite + Unpin>(
    stream: &mut S,
    bytes: &[u8],
    limit: Duration,
) -> std::io::Result<()> {
    let written = async {
        stream.write_all(bytes).await?;
        stream.flush().await
    };
    tokio::time::timeout(limit, written)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Closed;
    use crate::packet::{ConnectReturnCode, Packet, Publish, Will};
    use tokio::io::DuplexStream;

    /// The test's side of the stream: a broker played by hand.
    struct Broker {
        stream: DuplexStream,
        buffer: Vec<u8>,
    }

    impl Broker {
        /// The next packet from the client, or None once it has shut the
        /// stream down.
        async fn next(&mut self) -> Option<Packet> {
            loop {
                if let Some((packet, used)) = Packet::decode(&self.buffer, 1 << 20).unwrap() {
                    self.buffer.drain(..used);
                    return Some(packet);
                }
                let mut chunk = [0; 512];
                let n = self.stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    assert!(self.buffer.is_empty(), "a packet cut short");
                    return None;
                }
                self.buffer.extend_from_slice(&chunk[..n]);
            }
        }

        async fn send(&mut self, packet: Packet) {
            self.stream
                .write_all(&packet.to_bytes().unwrap())
                .await
                .unwrap();
        }

        /// Reads the CONNECT and accepts it.
        async fn accept(&mut self) {
            assert!(matches!(self.next().await, Some(Packet::Connect(_))));
            self.send(Packet::ConnAck {
                session_present: false,
                code: ConnectReturnCode::Accepted,
            })
            .await;
        }
    }

    /// Milliseconds on tokio's clock, which the tests pause.
    fn clock() -> impl Clock {
        let start = tokio::time::Instant::now();
        move || Instant::from_millis(u64::try_from(start.elapsed().as_millis()).unwrap())
    }

    fn start(config: Config) -> (Handle, mpsc::UnboundedReceiver<Event>, Broker) {
        start_on(config, |theirs| theirs, 64 * 1024)
    }

    /// Starts a session through a duplex stream holding at most `buffer`
    /// bytes each way, with the client's end wrapped by `wrap`.
    fn start_on<S>(
        config: Config,
        wrap: impl FnOnce(DuplexStream) -> S,
        buffer: usize,
    ) -> (Handle, mpsc::UnboundedReceiver<Event>, Broker)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (ours, theirs) = tokio::io::duplex(buffer);
        let (handle, events) = spawn(config, wrap(theirs), clock()).unwrap();
        let broker = Broker {
            stream: ours,
            buffer: Vec::new(),
        };
        (handle, events, broker)
    }

    async fn connected(config: Config) -> (Handle, mpsc::UnboundedReceiver<Event>, Broker) {
        let (handle, mut events, mut broker) = start(config);
        broker.accept().await;
        assert_eq!(events.recv().await, Some(Event::Connected));
        (handle, events, broker)
    }

    #[tokio::test(start_paused = true)]
    async fn a_publish_goes_out_and_its_puback_comes_back_as_an_event() {
        let (handle, mut events, mut broker) = connected(Config::new("site-1")).await;
        let id = handle
            .publish("a/b", b"hello", QoS::AtLeastOnce, false)
            .await
            .unwrap()
            .unwrap();
        let Some(Packet::Publish(publish)) = broker.next().await else {
            panic!("no PUBLISH");
        };
        assert_eq!(publish.packet_id, Some(id));
        assert_eq!(publish.payload, b"hello");
        broker.send(Packet::PubAck { packet_id: id }).await;
        assert_eq!(
            events.recv().await,
            Some(Event::Published { packet_id: id })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_from_the_broker_is_handed_on_and_acknowledged() {
        let (handle, mut events, mut broker) = connected(Config::new("site-1")).await;
        let id = handle
            .subscribe(&[("a/#", QoS::AtLeastOnce)])
            .await
            .unwrap();
        assert!(matches!(
            broker.next().await,
            Some(Packet::Subscribe { .. })
        ));
        broker
            .send(Packet::SubAck {
                packet_id: id,
                results: vec![Some(QoS::AtLeastOnce)],
            })
            .await;
        assert_eq!(
            events.recv().await,
            Some(Event::Subscribed {
                packet_id: id,
                results: vec![Some(QoS::AtLeastOnce)],
            })
        );
        let message = Publish {
            topic: "a/c".to_owned(),
            qos: QoS::AtLeastOnce,
            packet_id: Some(7),
            retain: false,
            dup: false,
            payload: b"x".to_vec(),
        };
        broker.send(Packet::Publish(message.clone())).await;
        assert_eq!(events.recv().await, Some(Event::Message(message)));
        assert_eq!(broker.next().await, Some(Packet::PubAck { packet_id: 7 }));
        let id = handle.unsubscribe(&["a/#"]).await.unwrap();
        assert!(matches!(
            broker.next().await,
            Some(Packet::Unsubscribe { .. })
        ));
        broker.send(Packet::UnsubAck { packet_id: id }).await;
        assert_eq!(
            events.recv().await,
            Some(Event::Unsubscribed { packet_id: id })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_connection_pings_at_the_keepalive_and_ends_without_a_pingresp() {
        let mut config = Config::new("site-1");
        config.keep_alive_s = 30;
        config.pingresp_timeout = Duration::from_secs(10);
        let (_handle, mut events, mut broker) = connected(config).await;
        let started = tokio::time::Instant::now();
        assert_eq!(broker.next().await, Some(Packet::PingReq));
        assert_eq!(started.elapsed(), Duration::from_secs(30));
        broker.send(Packet::PingResp).await;
        assert_eq!(broker.next().await, Some(Packet::PingReq));
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        assert_eq!(broker.next().await, None, "the stream should be shut down");
        assert_eq!(started.elapsed(), Duration::from_secs(70));
        assert_eq!(
            events.recv().await,
            Some(Event::Closed(Closed::PingTimeout))
        );
        assert_eq!(events.recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn no_connack_in_time_ends_the_connection() {
        let mut config = Config::new("site-1");
        config.connack_timeout = Duration::from_secs(5);
        let (_handle, mut events, mut broker) = start(config);
        assert!(matches!(broker.next().await, Some(Packet::Connect(_))));
        assert_eq!(broker.next().await, None);
        assert_eq!(
            events.recv().await,
            Some(Event::Closed(Closed::ConnAckTimeout))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_broker_closing_the_stream_is_a_lost_connection() {
        let (handle, mut events, broker) = connected(Config::new("site-1")).await;
        let id = handle
            .publish("a/b", b"1", QoS::AtLeastOnce, false)
            .await
            .unwrap();
        drop(broker);
        let Some(Event::Undelivered(publish)) = events.recv().await else {
            panic!("the publish wasn't reported");
        };
        assert_eq!(publish.packet_id, id);
        assert_eq!(events.recv().await, Some(Event::Closed(Closed::Lost)));
        assert_eq!(events.recv().await, None);
        assert_eq!(
            handle.publish("a/b", b"2", QoS::AtMostOnce, false).await,
            Err(Error::NotConnected)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_writes_a_disconnect_and_returns_once_the_stream_is_shut() {
        let (handle, mut events, mut broker) = connected(Config::new("site-1")).await;
        handle.disconnect().await;
        assert_eq!(broker.next().await, Some(Packet::Disconnect));
        assert_eq!(broker.next().await, None);
        assert_eq!(
            events.recv().await,
            Some(Event::Closed(Closed::Disconnected))
        );
        assert_eq!(
            handle.subscribe(&[("a", QoS::AtMostOnce)]).await,
            Err(Error::NotConnected)
        );
        // A second disconnect returns at once.
        handle.disconnect().await;
    }

    /// Long enough on the paused clock that only a task stuck for good
    /// takes it.
    const STUCK: Duration = Duration::from_secs(600);

    fn quick_config() -> Config {
        let mut config = Config::new("site-1");
        config.keep_alive_s = 5;
        config.pingresp_timeout = Duration::from_secs(2);
        config
    }

    #[tokio::test(start_paused = true)]
    async fn a_broker_that_stops_reading_ends_the_session() {
        // 256 bytes each way: a 4 KiB publish fills the stream, and the
        // broker never reads it.
        let (handle, mut events, mut broker) = start_on(quick_config(), |theirs| theirs, 256);
        broker.accept().await;
        assert_eq!(events.recv().await, Some(Event::Connected));
        let started = tokio::time::Instant::now();
        handle
            .publish("a/b", &[0; 4096], QoS::AtMostOnce, false)
            .await
            .unwrap();
        let closed = tokio::time::timeout(STUCK, events.recv()).await;
        assert_eq!(closed, Ok(Some(Event::Closed(Closed::Lost))));
        assert_eq!(started.elapsed(), Duration::from_secs(2));
        assert_eq!(events.recv().await, None);
        assert_eq!(
            handle.publish("a/b", b"x", QoS::AtMostOnce, false).await,
            Err(Error::NotConnected)
        );
        drop(broker);
    }

    /// A stream whose shutdown never finishes, as a TLS stream's doesn't
    /// when the broker has stopped reading and its close_notify can't go
    /// out.
    struct NeverShutsDown(DuplexStream);

    impl AsyncRead for NeverShutsDown {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for NeverShutsDown {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_returns_when_the_stream_wont_shut_down() {
        let (handle, mut events, mut broker) = start_on(quick_config(), NeverShutsDown, 64 * 1024);
        broker.accept().await;
        assert_eq!(events.recv().await, Some(Event::Connected));
        let started = tokio::time::Instant::now();
        assert_eq!(
            tokio::time::timeout(STUCK, handle.disconnect()).await,
            Ok(())
        );
        assert_eq!(started.elapsed(), Duration::from_secs(2));
        assert_eq!(broker.next().await, Some(Packet::Disconnect));
        assert_eq!(
            events.recv().await,
            Some(Event::Closed(Closed::Disconnected))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_waits_until_the_disconnect_is_written() {
        // A 256-byte stream, filled by one publish of exactly 256 bytes
        // that the broker doesn't read yet, so the DISCONNECT can't go out.
        let (handle, mut events, mut broker) =
            start_on(Config::new("site-1"), |theirs| theirs, 256);
        broker.accept().await;
        assert_eq!(events.recv().await, Some(Event::Connected));
        // 1 byte of header, 2 of remaining length (253), 3 of topic.
        let payload = [0; 250];
        handle
            .publish("a", &payload, QoS::AtMostOnce, false)
            .await
            .unwrap();
        let disconnecting = tokio::spawn(async move { handle.disconnect().await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !disconnecting.is_finished(),
            "disconnect returned before its DISCONNECT was written"
        );
        let Some(Packet::Publish(publish)) = broker.next().await else {
            panic!("no PUBLISH");
        };
        assert_eq!(publish.payload, payload);
        assert_eq!(broker.next().await, Some(Packet::Disconnect));
        assert_eq!(broker.next().await, None);
        disconnecting.await.unwrap();
        assert_eq!(
            events.recv().await,
            Some(Event::Closed(Closed::Disconnected))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_every_handle_closes_without_a_disconnect() {
        let (handle, mut events, mut broker) = connected(Config::new("site-1")).await;
        let other = handle.clone();
        drop(handle);
        other
            .publish("a/b", b"still here", QoS::AtMostOnce, false)
            .await
            .unwrap();
        assert!(matches!(broker.next().await, Some(Packet::Publish(_))));
        drop(other);
        assert_eq!(
            broker.next().await,
            None,
            "no DISCONNECT, so the will goes out"
        );
        assert_eq!(events.recv().await, Some(Event::Closed(Closed::Lost)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_connect_that_cant_be_written_fails_before_anything_is_sent() {
        let mut config = Config::new("site-1");
        config.will = Some(Will {
            topic: "a/+".to_owned(),
            message: Vec::new(),
            qos: QoS::AtMostOnce,
            retain: false,
        });
        let (_ours, theirs) = tokio::io::duplex(1024);
        assert!(matches!(
            spawn(config, theirs, clock()),
            Err(Error::Encode(_))
        ));
    }
}
