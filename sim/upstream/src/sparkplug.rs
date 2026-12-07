//! The stand-in host's Sparkplug mode (`--uplink sparkplug`): the host as a
//! Sparkplug B primary host, over MQTT and TLS to the broker, with the sites
//! as edge nodes on the far side of it. Simulated, like the rest of the
//! stand-in. `governor_sparkplug::host` says what each site's messages mean;
//! this module does the I/O:
//!
//! - it connects to the broker with its STATE, offline and retained, as the
//!   will; subscribes to its group's NBIRTH, NDATA and NDEATH and to its own
//!   STATE; then publishes its STATE online and retained, with the same
//!   timestamp as the will, so a site that has seen one never takes the
//!   other for stale. An offline STATE in its own name, while it's
//!   connected, has it publish online again. It connects again a second or
//!   two after each connection ends;
//! - its NCMDs go at QoS 0, each with the time it was sent as the payload's
//!   timestamp and no datatypes, as Sparkplug says;
//! - for each site born, it sends leases as NCMD, numbered from just above
//!   the NBIRTH's `Site/last_lease_sequence`, on the same schedule as the
//!   JSON-lines mode: three times per duration, and at once when a command
//!   changes the setpoints. A site's NDEATH stops them;
//! - it keeps each record from NDATA once, by (site, stream, sequence), as
//!   the JSON-lines mode does, taking only the stream the NBIRTH names, and
//!   writes `Telemetry/Ack` once a second with the highest sequence kept,
//!   and `Telemetry/ack_stream` with that stream, after syncing the record
//!   file;
//! - it asks a site for a new NBIRTH when the site's messages come out of
//!   order, or come from a site it hasn't seen born, and asks again every
//!   [`REBIRTH_RETRY_MS`](governor_sparkplug::host::REBIRTH_RETRY_MS) while
//!   they keep coming unborn, since a request at QoS 0 can be lost;
//! - with `--input-node`, it takes the decoder adapter's steps from that
//!   node (`governor_input --sparkplug`): each step `host::Nodes` passes on
//!   is one command to the desk, N1's stepping, the same as a line on the
//!   command port, and every site gets a fresh lease at once. It asks that
//!   node for a new NBIRTH by the same rules as a site;
//! - when it stops, it unsubscribes from its own STATE, publishes its STATE
//!   offline and disconnects once the broker has acknowledged both, so the
//!   sites hear of it at once rather than when the broker notices.
//!
//! Each second it logs the same summary as the JSON-lines mode for each
//! site. Over Sparkplug, its byte counts are each message's topic and
//! payload, not the MQTT and TLS framing around them.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use governor_core::time::Instant;
use governor_mqtt::client::{Config as MqttConfig, Event as MqttEvent};
use governor_mqtt::connection::{self, Handle};
use governor_mqtt::packet::{QoS, Will};
use governor_mqtt::tls;
use governor_sparkplug::host::{Heard, Ignored, Nodes};
use governor_sparkplug::metrics::{self, Birth, Lease, Telemetry};
use governor_sparkplug::state::State;
use governor_sparkplug::topic::{Id, Kind, Topic};
use governor_uplink::Sample;
use rustls::ClientConfig;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, timeout};
use tracing::{info, warn};

use crate::commands::Desk;
use crate::pace::{self, Leasing, Pace};
use crate::{ACK_PERIOD, Counts, ISSUER, Offer, Record, Stored, Streams, unix_ms};

/// How long to wait for the broker's TCP and TLS handshakes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait before connecting again.
const RETRY: Duration = Duration::from_secs(1);

/// The MQTT keepalive, and how long a PINGRESP may take: the broker
/// publishes the will of a host that died without a word within about 8 s,
/// as for the gateway.
const KEEP_ALIVE_S: u16 = 5;
const PINGRESP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a clean stop may take to publish the STATE and disconnect.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a clean stop waits for the broker to acknowledge the host's
/// unsubscribe and its offline STATE.
const LEAVE_WAIT: Duration = Duration::from_millis(500);

/// Where the host meets the sites.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub broker: SocketAddr,
    pub group: Id,
    /// The host's own ID: its STATE topic, and its certificate's name.
    pub host_id: Id,
    /// The decoder adapter's node, if the host takes its steps.
    pub input_node: Option<Id>,
}

/// What the host is to do, and the ends it shares with the rest of it.
pub struct Host {
    pub options: Options,
    pub tls: Arc<ClientConfig>,
    pub leasing: Leasing,
    pub offers: watch::Receiver<Offer>,
    /// What the adapter's steps step. There is one whenever
    /// `options.input_node` is set.
    pub desk: Option<Arc<Desk>>,
    pub streams: Arc<Mutex<Streams>>,
    /// Set when the host is stopping.
    pub stop: watch::Receiver<bool>,
}

/// How one connection ended.
enum Ended {
    Down,
    Stopped,
}

/// A site that is born, as far as this connection knows.
struct Site {
    /// The stream its store holds, as its NBIRTH said: records of any other
    /// are skipped, and every ack names it.
    stream: u64,
    /// What this birth has acknowledged.
    acked: Option<u64>,
    lost_seen: u64,
    counts: Counts,
    born: tokio::time::Instant,
    /// The leases sent since the last summary, which its lease task adds
    /// to.
    leases_sent: Arc<Mutex<Sent>>,
    leases: JoinHandle<()>,
    /// Its latest live sample new to the host, for its lease task to plan
    /// from under model predictive dispatch.
    observed: watch::Sender<Option<Sample>>,
}

/// Messages sent and their bytes, counted together so that a summary never
/// has one without the other.
#[derive(Default)]
struct Sent {
    count: u32,
    bytes: u64,
}

impl Site {
    /// The leases sent since the last summary, moved into its counts.
    fn take_leases(&mut self) {
        let sent = std::mem::take(
            &mut *self
                .leases_sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.counts.leases += sent.count;
        self.counts.lease_bytes += sent.bytes;
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.leases.abort();
    }
}

/// The host's monotonic clock, for the MQTT task's timers.
pub(crate) fn mqtt_clock() -> impl connection::Clock {
    let start = std::time::Instant::now();
    move || Instant::from_millis(start.elapsed().as_millis() as u64)
}

impl Host {
    /// Keeps the host on the broker until it stops. Each outage is logged
    /// once, not once per attempt.
    pub async fn run(mut self) {
        let mut outage_logged = false;
        loop {
            if *self.stop.borrow() {
                return;
            }
            let address = self.options.broker;
            let name = address.ip().to_string();
            let connected = timeout(
                CONNECT_TIMEOUT,
                tls::connect(address, &name, self.tls.clone()),
            )
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connecting timed out",
                ))
            });
            match connected {
                Ok(stream) => {
                    outage_logged = false;
                    // The will and the online STATE carry the same
                    // timestamp, so neither is older than the other.
                    let timestamp = unix_ms();
                    let mut config = MqttConfig::new(self.options.host_id.as_str());
                    config.keep_alive_s = KEEP_ALIVE_S;
                    config.pingresp_timeout = PINGRESP_TIMEOUT;
                    config.will = Some(Will {
                        topic: self.state_topic(),
                        message: State {
                            online: false,
                            timestamp,
                        }
                        .encode(),
                        qos: QoS::AtLeastOnce,
                        retain: true,
                    });
                    match connection::spawn(config, stream, mqtt_clock()) {
                        Ok((handle, events)) => {
                            if let Ended::Stopped = self.connection(handle, events, timestamp).await
                            {
                                return;
                            }
                        }
                        Err(e) => warn!("can't connect to the broker: {e:?}"),
                    }
                }
                Err(e) if !outage_logged => {
                    warn!(broker = %address, "can't reach the broker, trying every second: {e}");
                    outage_logged = true;
                }
                Err(_) => {}
            }
            tokio::select! {
                _ = self.stop.changed() => return,
                _ = tokio::time::sleep(RETRY) => {}
            }
        }
    }

    fn state_topic(&self) -> String {
        Topic::State {
            host: self.options.host_id.clone(),
        }
        .to_string()
    }

    fn ncmd_topic(&self, site: &Id) -> String {
        Topic::Node {
            group: self.options.group.clone(),
            kind: Kind::NCmd,
            edge_node: site.clone(),
        }
        .to_string()
    }

    async fn state(&self, handle: &Handle, online: bool, timestamp: u64) {
        let state = State { online, timestamp };
        let _ = handle
            .publish(&self.state_topic(), &state.encode(), QoS::AtLeastOnce, true)
            .await;
    }

    /// Answers a STATE in the host's own name that says it's offline, while
    /// it's connected: a will left over from an earlier connection, say, or
    /// one some other client published. The host publishes itself online
    /// again, with this connection's timestamp, the same as its will's, so
    /// a site sees it online
    /// (tck-id-message-flow-hid-sparkplug-state-message-delivered). Its
    /// own online STATE comes back too, and is left alone.
    async fn own_state(&self, handle: &Handle, payload: &[u8], timestamp: u64) {
        match State::decode(payload) {
            Some(State { online: false, .. }) => {
                warn!("the broker has the host offline in its name: online again");
                self.state(handle, true, timestamp).await;
            }
            Some(_) => {}
            None => warn!("skipped a STATE in the host's name that isn't one"),
        }
    }

    /// Leaves the broker cleanly, with nothing left for the broker to send
    /// the host when it goes. First off its own STATE topic, or the broker
    /// would send the offline STATE back to it; then the STATE offline; and
    /// the DISCONNECT once the broker has acknowledged both, or after
    /// `LEAVE_WAIT` without, which leaves the rest of `STOP_TIMEOUT` for the
    /// DISCONNECT. A host that disconnected while the broker still owed it
    /// those was logged by mosquitto 2.0.18, on a loaded machine, as
    /// "disconnected due to out of memory" rather than as a clean
    /// disconnect.
    async fn leave(
        &self,
        handle: &Handle,
        events: &mut mpsc::UnboundedReceiver<MqttEvent>,
        timestamp: u64,
    ) {
        let own = self.state_topic();
        let mut unsubscribed = handle.unsubscribe(&[own.as_str()]).await.ok();
        let state = State {
            online: false,
            timestamp,
        };
        let mut published = handle
            .publish(&own, &state.encode(), QoS::AtLeastOnce, true)
            .await
            .ok()
            .flatten();
        let _ = timeout(LEAVE_WAIT, async {
            while unsubscribed.is_some() || published.is_some() {
                match events.recv().await {
                    Some(MqttEvent::Unsubscribed { packet_id })
                        if Some(packet_id) == unsubscribed =>
                    {
                        unsubscribed = None;
                    }
                    Some(MqttEvent::Published { packet_id }) if Some(packet_id) == published => {
                        published = None;
                    }
                    Some(MqttEvent::Closed(_)) | None => return,
                    Some(_) => {}
                }
            }
        })
        .await;
        handle.disconnect().await;
    }

    /// One connection, from the CONNECT until it ends.
    async fn connection(
        &mut self,
        handle: Handle,
        mut events: mpsc::UnboundedReceiver<MqttEvent>,
        timestamp: u64,
    ) -> Ended {
        let group = self.options.group.clone();
        let mut nodes = match &self.options.input_node {
            Some(input) => Nodes::with_input(group, input.clone()),
            None => Nodes::new(group),
        };
        let mut sites: HashMap<Id, Site> = HashMap::new();
        // The clock `Nodes` times its rebirth retries by.
        let started = std::time::Instant::now();
        let mut ack = tokio::time::interval(ACK_PERIOD);
        ack.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = self.stop.changed() => {
                    sites.clear();
                    self.leave(&handle, &mut events, timestamp).await;
                    info!("offline, and left the broker");
                    return Ended::Stopped;
                }
                event = events.recv() => match event {
                    Some(MqttEvent::Connected) => {
                        // Subscribed before the STATE goes online, so no
                        // site's birth comes before the host is listening,
                        // and to its own STATE too, so it hears when the
                        // broker says it's offline in its name
                        // (tck-id-payloads-state-subscribe).
                        let own = self.state_topic();
                        let nodes_filters = nodes.subscriptions();
                        let filters: Vec<_> = nodes_filters
                            .iter()
                            .chain([&own])
                            .map(|f| (f.as_str(), QoS::AtLeastOnce))
                            .collect();
                        let _ = handle.subscribe(&filters).await;
                        self.state(&handle, true, timestamp).await;
                        info!(broker = %self.options.broker, host = %self.options.host_id, "connected to the broker, online");
                    }
                    Some(MqttEvent::Message(publish)) if publish.topic == self.state_topic() => {
                        self.own_state(&handle, &publish.payload, timestamp).await;
                    }
                    Some(MqttEvent::Message(publish)) => {
                        let bytes = (publish.topic.len() + publish.payload.len()) as u64;
                        let now_ms = started.elapsed().as_millis() as u64;
                        let heard = nodes.heard_at(now_ms, &publish.topic, &publish.payload);
                        self.heard(heard, bytes, &handle, &mut sites).await;
                    }
                    Some(MqttEvent::Subscribed { results, .. }) => {
                        if results.contains(&None) {
                            warn!("the broker refused a subscription: some sites won't be heard");
                        }
                    }
                    Some(MqttEvent::Closed(why)) => {
                        warn!(reason = ?why, "the connection to the broker ended");
                        return Ended::Down;
                    }
                    Some(_) => {}
                    None => return Ended::Down,
                },
                _ = ack.tick() => {
                    for (id, site) in &mut sites {
                        if let Err(e) = self.ack(id, site, &handle).await {
                            warn!(site = id.as_str(), "can't sync the record file: {e}");
                        }
                    }
                }
            }
        }
    }

    /// Acts on one message from a site.
    async fn heard(
        &self,
        heard: Heard,
        bytes: u64,
        handle: &Handle,
        sites: &mut HashMap<Id, Site>,
    ) {
        match heard {
            Heard::Birth {
                node,
                bd_seq,
                birth,
            } => {
                info!(
                    site = node.as_str(),
                    bd_seq,
                    boot_nonce = birth.boot_nonce,
                    last_lease_sequence = ?birth.last_lease_sequence,
                    acked = ?birth.acked,
                    "birth"
                );
                // A rebirth or a new connection: the old birth's leases stop.
                sites.remove(&node);
                let site = self.born(&node, &birth, bytes, handle);
                sites.insert(node, site);
            }
            Heard::Data { node, record } => {
                if let Some(site) = sites.get_mut(&node) {
                    self.record(&node, site, record, bytes);
                }
            }
            Heard::Health { node, health } => {
                // Not a record: nothing to store or acknowledge.
                if let Some(site) = sites.get_mut(&node) {
                    site.counts.health(health, bytes);
                }
            }
            Heard::InputBirth {
                node,
                bd_seq,
                birth,
            } => {
                info!(
                    input = node.as_str(),
                    bd_seq,
                    run_nonce = birth.run_nonce,
                    last_sequence = ?birth.last_sequence,
                    "the decoder adapter's birth"
                );
            }
            Heard::Step { node, step } => match &self.desk {
                Some(desk) => {
                    let reply = desk.apply(&step.command);
                    info!(
                        input = node.as_str(),
                        sequence = step.sequence,
                        command = step.command,
                        "a step from the decoder adapter: {reply}"
                    );
                }
                // `Nodes` passes on steps only when it has the adapter's
                // name, and the desk comes with it.
                None => warn!(input = node.as_str(), "a step, and no desk to take it"),
            },
            Heard::Ignored(Ignored::StepRefused { node, step, why }) => {
                info!(
                    input = node.as_str(),
                    sequence = step.sequence,
                    command = step.command,
                    "skipped a step: {why}"
                );
            }
            Heard::Death { node, bd_seq } if self.options.input_node.as_ref() == Some(&node) => {
                info!(input = node.as_str(), bd_seq, "the decoder adapter's death");
            }
            Heard::Death { node, bd_seq } => {
                info!(site = node.as_str(), bd_seq, "death");
                if let Some(mut site) = sites.remove(&node) {
                    site.leases.abort();
                    let through = self.through(&node, &site);
                    site.take_leases();
                    site.counts.log(node.as_str(), through, site.born.elapsed());
                }
            }
            Heard::Rebirth { node, why } => {
                // The drill's check 4 counts these lines by their wording.
                // The adapter's node is asked the same way, and logged as a
                // site here.
                warn!(
                    site = node.as_str(),
                    ?why,
                    "lost track of the site: asking for a new birth"
                );
                sites.remove(&node);
                let _ = handle
                    .publish(
                        &self.ncmd_topic(&node),
                        &metrics::rebirth_command(unix_ms()).encode(),
                        QoS::AtMostOnce,
                        false,
                    )
                    .await;
            }
            Heard::Ignored(Ignored::StillNotBorn(_)) => {}
            Heard::Ignored(why) => warn!(?why, "skipped a message"),
        }
    }

    /// A site just born: its leases start.
    fn born(&self, node: &Id, birth: &Birth, bytes: u64, handle: &Handle) -> Site {
        let leases_sent = Arc::new(Mutex::new(Sent::default()));
        let (observed, observing) = watch::channel(None);
        let leases = tokio::spawn(lease(
            handle.clone(),
            self.ncmd_topic(node),
            node.to_string(),
            *birth,
            Leases {
                leasing: self.leasing.clone(),
                offers: self.offers.clone(),
                observed: observing,
            },
            Arc::clone(&leases_sent),
        ));
        Site {
            stream: birth.stream,
            acked: None,
            lost_seen: 0,
            counts: Counts {
                other_bytes: bytes,
                ..Counts::default()
            },
            born: tokio::time::Instant::now(),
            leases_sent,
            leases,
            observed,
        }
    }

    /// Keeps one record, if it's the next of the site's stream.
    fn record(&self, node: &Id, site: &mut Site, record: Telemetry, bytes: u64) {
        let counts = &mut site.counts;
        let stream = site.stream;
        if record.stream != stream {
            counts.other_bytes += bytes;
            warn!(
                site = node.as_str(),
                stream = record.stream,
                "skipped a record from another stream"
            );
            return;
        }
        // Counted as replays: over Sparkplug that's every record flagged
        // is_historical, an outage's backlog as well as records sent again.
        if record.historical {
            counts.replay_bytes += bytes;
        } else {
            counts.live += 1;
            counts.live_bytes += bytes;
        }
        if record.lost > site.lost_seen {
            warn!(
                site = node.as_str(),
                lost = record.lost,
                "the site has lost samples"
            );
            site.lost_seen = record.lost;
        }
        let kept = Record {
            site: node.to_string(),
            stream,
            sequence: record.sequence,
            replay: record.historical,
            lost: record.lost,
            sample: record.sample,
        };
        let stored = self
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .store(&kept);
        counts.replays += u32::from(record.historical);
        counts.lost = site.lost_seen;
        match stored {
            Ok(Stored::New) => {
                counts.new += 1;
                counts.last = Some(record.sample);
                if !record.historical {
                    site.observed.send_replace(Some(record.sample));
                }
            }
            Ok(Stored::Duplicate) => {
                counts.duplicates += 1;
                counts.unflagged += u32::from(!record.historical);
            }
            Ok(Stored::Gap) => {
                warn!(
                    site = node.as_str(),
                    sequence = record.sequence,
                    "dropped a record past a gap"
                )
            }
            Err(e) => warn!(site = node.as_str(), "can't keep a record: {e}"),
        }
    }

    fn through(&self, node: &Id, site: &Site) -> Option<u64> {
        let stream = site.stream;
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .through(node.as_str(), stream)
    }

    /// Acknowledges what's kept of the site's stream, once it's on disk, and
    /// logs the summary. The summary goes first, counting the ack's bytes,
    /// so its line is in the log before the site can hear the ack. If the
    /// publish then fails, the connection has gone, and that line counted
    /// an ack that never went.
    async fn ack(&self, node: &Id, site: &mut Site, handle: &Handle) -> io::Result<()> {
        let through = self.through(node, site);
        let mut ack = None;
        if through > site.acked
            && let Some(through) = through
        {
            // On disk before it's acknowledged, as in the JSON-lines mode.
            self.streams
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sync()?;
            let topic = self.ncmd_topic(node);
            let payload = metrics::ack_command(unix_ms(), site.stream, through).encode();
            site.counts.acks += 1;
            site.counts.ack_bytes += (topic.len() + payload.len()) as u64;
            ack = Some((through, topic, payload));
        }
        site.take_leases();
        site.counts.log(node.as_str(), through, site.born.elapsed());
        if let Some((through, topic, payload)) = ack
            && handle
                .publish(&topic, &payload, QoS::AtMostOnce, false)
                .await
                .is_ok()
        {
            site.acked = Some(through);
        }
        Ok(())
    }
}

/// What one site's lease task leases from.
struct Leases {
    leasing: Leasing,
    offers: watch::Receiver<Offer>,
    observed: watch::Receiver<Option<Sample>>,
}

/// Leases one born site until its task is stopped, as `Pace` paces them: at
/// once, then three times per duration (or step), and at once again
/// whenever the setpoints change.
async fn lease(
    handle: Handle,
    topic: String,
    site: String,
    birth: Birth,
    leases: Leases,
    sent: Arc<Mutex<Sent>>,
) {
    let Leases {
        leasing,
        mut offers,
        mut observed,
    } = leases;
    let mut sequence = match birth.last_lease_sequence {
        Some(last) => match last.checked_add(1) {
            Some(next) => next,
            None => {
                warn!(site, "lease sequence numbers ran out");
                return;
            }
        },
        None => 1,
    };
    let boot_nonce = birth.boot_nonce;
    let mut pace = Pace::new(&leasing);
    loop {
        tokio::select! {
            () = pace.due() => {
                let offer = *offers.borrow_and_update();
                let due = pace.lease(&site, offer);
                let lease = Lease {
                    issuer: ISSUER,
                    boot_nonce,
                    sequence,
                    setpoint_w: due.setpoint_w,
                    setpoint_var: due.setpoint_var,
                    duration_ms: due.duration_ms,
                };
                // Logged before it's sent, as in the JSON-lines mode, for
                // the outage drill.
                let sent_ms = unix_ms();
                pace::log_sending(&site, boot_nonce, sequence, sent_ms, &due);
                let payload = metrics::lease_command(sent_ms, &lease).encode();
                if handle.publish(&topic, &payload, QoS::AtMostOnce, false).await.is_err() {
                    // The connection has gone; its end is on its way.
                    return;
                }
                {
                    let mut sent = sent.lock().unwrap_or_else(PoisonError::into_inner);
                    sent.count += 1;
                    sent.bytes += (topic.len() + payload.len()) as u64;
                }
                let Some(next) = sequence.checked_add(1) else {
                    warn!(site, "lease sequence numbers ran out");
                    return;
                };
                sequence = next;
            }
            // New setpoints: a fresh lease now. If nothing can change them
            // any more, this branch is off and renewals carry on.
            Ok(()) = offers.changed() => pace.setpoints_changed(),
            Ok(()) = observed.changed() => {
                if let Some(sample) = *observed.borrow_and_update() {
                    pace.observe(&sample);
                }
            }
        }
    }
}

/// Against the bench's broker: certificates from `scripts/make-certs.sh` in a
/// temporary directory, and mosquitto run by `scripts/broker.sh` on a free
/// loopback port, with the test playing a site through `governor_sparkplug`'s
/// own session, as the gateway does. They need mosquitto and openssl, and
/// say so if either is missing. Real time passes, as it must with a real
/// broker, but nothing sleeps: each step waits for what the broker delivers,
/// up to `NEVER`.
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};

    use governor_mqtt::client::Config as MqttConfig;
    use governor_sparkplug::adapter;
    use governor_sparkplug::codec::Payload;
    use governor_sparkplug::input;
    use governor_sparkplug::session::{Action, Config, Event, Message, QoS as SessionQoS, Session};
    use governor_uplink::Sample;

    use super::*;
    use crate::commands::Desk;
    use crate::setpoints::Held;

    const NEVER: Duration = Duration::from_secs(10);
    const NONCE: u64 = 77;

    /// Waits for `wait` at most `NEVER`, and fails naming what it waited
    /// for. Each message is waited for at most that long already, but a
    /// wait that keeps hearing other messages, as a site hears leases while
    /// it waits for an ack, would otherwise never end.
    async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
        timeout(NEVER, wait)
            .await
            .unwrap_or_else(|_| panic!("no {what} in time"))
    }
    const STREAM: u64 = 9;
    /// The decoder adapter's node, and the nonce of its run.
    const INPUT: &str = "argus-input";
    const RUN: u64 = 0x0012_3456_789A_BCDE;

    fn script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts")
            .join(name)
    }

    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }

    /// How many times a broker is started on a fresh port before its test
    /// gives up, when another process keeps taking the port first.
    const TRIES: u32 = 5;

    /// How mosquitto's start went, read from its log.
    enum Start {
        /// It said it's running, which it says only once its listener is open,
        /// so a client that connects now reaches it.
        Running,
        /// It exited with "Address already in use": another test took the port
        /// between the pick and mosquitto's bind. A TCP connect alone can't
        /// tell this from a start, since it may reach that test's listener.
        PortTaken,
        /// It exited for any other reason, with this status.
        Stopped(ExitStatus),
    }

    /// Waits for mosquitto, run by `child` and logging to `log`, to start or
    /// stop, for `NEVER` at most, and stops it if it hasn't by then.
    fn start_of(child: &mut Child, log: &Path) -> Start {
        let started = std::time::Instant::now();
        loop {
            // The log is read after the exit is seen, so it holds the last lines.
            let exited = child.try_wait().unwrap();
            let text = std::fs::read_to_string(log).unwrap_or_default();
            if text.lines().any(|line| line.ends_with(" running")) {
                return Start::Running;
            }
            if let Some(status) = exited {
                return if text.contains("Address already in use") {
                    Start::PortTaken
                } else {
                    Start::Stopped(status)
                };
            }
            if started.elapsed() >= NEVER {
                let _ = child.kill();
                let _ = child.wait();
                panic!("mosquitto didn't start within {NEVER:?}:\n{text}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Certificates for the site and the host, and the broker, removed and
    /// stopped when dropped.
    struct Bench {
        dir: PathBuf,
        broker: Child,
        address: SocketAddr,
    }

    impl Bench {
        fn start() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "governor-upstream-sparkplug-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let made = Command::new(script("make-certs.sh"))
                .arg(&dir)
                .args(["bench-1", "host", INPUT])
                .output()
                .expect("scripts/make-certs.sh wouldn't run");
            assert!(
                made.status.success(),
                "make-certs.sh failed (it needs openssl: sudo apt install openssl): {}",
                String::from_utf8_lossy(&made.stderr)
            );
            let log = dir.join("broker.log");
            for _ in 0..TRIES {
                let port = std::net::TcpListener::bind("127.0.0.1:0")
                    .and_then(|l| l.local_addr())
                    .unwrap()
                    .port();
                let mut broker = Command::new(script("broker.sh"))
                    .arg(&dir)
                    .arg(port.to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(std::fs::File::create(&log).unwrap())
                    .spawn()
                    .expect("scripts/broker.sh wouldn't run");
                match start_of(&mut broker, &log) {
                    Start::Running => {
                        return Self {
                            dir,
                            broker,
                            address: SocketAddr::from(([127, 0, 0, 1], port)),
                        };
                    }
                    Start::PortTaken => continue,
                    Start::Stopped(status) => panic!(
                        "the broker stopped ({status}); it needs mosquitto: sudo apt install \
                         mosquitto, then sudo systemctl disable --now mosquitto\n{}",
                        std::fs::read_to_string(&log).unwrap_or_default()
                    ),
                }
            }
            panic!("another process took the broker's port {TRIES} times running");
        }

        fn tls(&self, client: &str) -> Arc<ClientConfig> {
            tls::client_config_from_files(
                &self.dir.join("ca.crt"),
                &self.dir.join(format!("{client}.crt")),
                &self.dir.join(format!("{client}.key")),
            )
            .unwrap()
        }

        /// The host, leasing for `duration_ms` with the setpoints `offers`
        /// gives, and the ends the test keeps: its record keeping and its
        /// stop switch.
        fn host(&self, duration_ms: u32, offers: watch::Receiver<Offer>) -> Running {
            self.host_with(Leasing::Fixed { duration_ms }, offers, None)
        }

        /// The host, taking the decoder adapter's steps onto `desk`, as
        /// `--input-node argus-input` makes it.
        fn host_with_input(&self, duration_ms: u32, desk: &Arc<Desk>) -> Running {
            self.host_with(
                Leasing::Fixed { duration_ms },
                desk.watch(),
                Some(Arc::clone(desk)),
            )
        }

        fn host_with(
            &self,
            leasing: Leasing,
            offers: watch::Receiver<Offer>,
            desk: Option<Arc<Desk>>,
        ) -> Running {
            let streams = Arc::new(Mutex::new(Streams::default()));
            let (stop, stopping) = watch::channel(false);
            let host = Host {
                options: Options {
                    broker: self.address,
                    group: id("bench"),
                    host_id: id("host"),
                    input_node: desk.as_ref().map(|_| id(INPUT)),
                },
                tls: self.tls("host"),
                leasing,
                offers,
                desk,
                streams: Arc::clone(&streams),
                stop: stopping,
            };
            Running {
                streams,
                stop,
                task: tokio::spawn(host.run()),
            }
        }

        /// A site, connected and born once the host's STATE says online.
        async fn site(&self, last_lease_sequence: Option<u32>) -> TestSite {
            let mut session = Session::new(
                Config {
                    group: id("bench"),
                    edge_node: id("bench-1"),
                    primary_host: Some(id("host")),
                    boot_nonce: NONCE,
                    stream: STREAM,
                },
                0,
            );
            session.set_last_lease_sequence(last_lease_sequence);
            let will = session
                .handle(unix_ms(), Event::Connect)
                .into_iter()
                .find_map(|action| match action {
                    Action::Connect { will } => Some(will),
                    _ => None,
                })
                .unwrap();
            let stream = tls::connect(self.address, "127.0.0.1", self.tls("bench-1"))
                .await
                .unwrap();
            let mut config = MqttConfig::new("bench-bench-1");
            config.will = Some(Will {
                topic: will.topic,
                message: will.payload,
                qos: QoS::AtLeastOnce,
                retain: false,
            });
            let (handle, events) = connection::spawn(config, stream, mqtt_clock()).unwrap();
            let mut site = TestSite {
                session,
                handle,
                events,
                published: Vec::new(),
                leases_heard: Vec::new(),
                acks_heard: Vec::new(),
            };
            within("birth of the site", async {
                while !site.session.is_born() {
                    site.pump().await;
                }
            })
            .await;
            site
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = self.broker.kill();
            let _ = self.broker.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct Running {
        streams: Arc<Mutex<Streams>>,
        stop: watch::Sender<bool>,
        task: JoinHandle<()>,
    }

    /// A site played through the session, as the gateway's uplink plays it.
    struct TestSite {
        session: Session,
        handle: Handle,
        events: mpsc::UnboundedReceiver<MqttEvent>,
        /// Each message the site published, as its topic's and payload's
        /// bytes together, the way the host counts them.
        published: Vec<u64>,
        /// The same for each lease and each acknowledgment the site heard.
        leases_heard: Vec<u64>,
        acks_heard: Vec<u64>,
    }

    impl TestSite {
        /// Hands the session the next thing from the broker, does the
        /// subscriptions, publishes and disconnects it asks for, and returns
        /// the rest of its actions.
        async fn pump(&mut self) -> Vec<Action> {
            let event = tokio::time::timeout(NEVER, self.events.recv())
                .await
                .expect("nothing from the broker in time")
                .expect("the site's connection ended");
            let actions = match event {
                MqttEvent::Connected => self.session.handle(unix_ms(), Event::Connected),
                MqttEvent::Message(publish) => {
                    let bytes = (publish.topic.len() + publish.payload.len()) as u64;
                    let actions = self.session.handle(
                        unix_ms(),
                        Event::Received {
                            topic: &publish.topic,
                            payload: &publish.payload,
                        },
                    );
                    for action in &actions {
                        match action {
                            Action::Lease(_) => self.leases_heard.push(bytes),
                            Action::Ack { .. } => self.acks_heard.push(bytes),
                            _ => {}
                        }
                    }
                    actions
                }
                MqttEvent::Closed(why) => panic!("the site's connection closed: {why:?}"),
                _ => Vec::new(),
            };
            self.act(actions).await
        }

        async fn act(&mut self, actions: Vec<Action>) -> Vec<Action> {
            let mut rest = Vec::new();
            for action in actions {
                match action {
                    Action::Subscribe { topic, qos } => {
                        let qos = match qos {
                            SessionQoS::AtMostOnce => QoS::AtMostOnce,
                            SessionQoS::AtLeastOnce => QoS::AtLeastOnce,
                        };
                        self.handle.subscribe(&[(&topic, qos)]).await.unwrap();
                    }
                    Action::Publish(Message {
                        topic,
                        payload,
                        retain,
                        ..
                    }) => {
                        self.handle
                            .publish(&topic, &payload, QoS::AtMostOnce, retain)
                            .await
                            .unwrap();
                        self.published.push((topic.len() + payload.len()) as u64);
                    }
                    Action::Disconnect => self.handle.disconnect().await,
                    other => rest.push(other),
                }
            }
            rest
        }

        /// The next lease the host sends.
        async fn lease(&mut self) -> metrics::Lease {
            within("lease", async {
                loop {
                    for action in self.pump().await {
                        if let Action::Lease(lease) = action {
                            return lease;
                        }
                    }
                }
            })
            .await
        }

        /// Waits for the next of the session's own actions that `want`
        /// picks out, doing the ones it asks of the connection on the way.
        async fn until<T>(&mut self, want: impl Fn(&Action) -> Option<T>) -> T {
            within("action the test waits for", async {
                loop {
                    for action in self.pump().await {
                        if let Some(found) = want(&action) {
                            return found;
                        }
                    }
                }
            })
            .await
        }

        async fn send(&mut self, sequence: u64, historical: bool) {
            self.send_from(STREAM, sequence, historical).await;
        }

        /// Sends one record of `stream`, and returns the bytes the host
        /// counts for it.
        async fn send_from(&mut self, stream: u64, sequence: u64, historical: bool) -> u64 {
            let record = Telemetry {
                stream,
                sequence,
                historical,
                lost: 0,
                sample: sample(sequence),
            };
            let actions = self.session.handle(unix_ms(), Event::Send(&record));
            let before = self.published.len();
            self.act(actions).await;
            assert_eq!(self.published.len(), before + 1, "one NDATA a record");
            self.published[before]
        }
    }

    /// The decoder adapter's node played through its session, as
    /// `governor_input --sparkplug` plays it.
    struct TestAdapter {
        session: adapter::Session,
        handle: Handle,
        events: mpsc::UnboundedReceiver<MqttEvent>,
    }

    impl Bench {
        /// The adapter, connected and born once the host's STATE says online.
        async fn adapter(&self) -> TestAdapter {
            let mut session = adapter::Session::new(adapter::Config {
                group: id("bench"),
                edge_node: id(INPUT),
                primary_host: Some(id("host")),
                run_nonce: RUN,
            });
            let will = session
                .handle(unix_ms(), adapter::Event::Connect)
                .into_iter()
                .find_map(|action| match action {
                    adapter::Action::Connect { will } => Some(will),
                    _ => None,
                })
                .unwrap();
            let stream = tls::connect(self.address, "127.0.0.1", self.tls(INPUT))
                .await
                .unwrap();
            let mut config = MqttConfig::new("bench-argus-input");
            config.will = Some(Will {
                topic: will.topic,
                message: will.payload,
                qos: QoS::AtLeastOnce,
                retain: false,
            });
            let (handle, events) = connection::spawn(config, stream, mqtt_clock()).unwrap();
            let mut node = TestAdapter {
                session,
                handle,
                events,
            };
            within("birth of the adapter", async {
                while !node.session.is_born() {
                    node.pump().await;
                }
            })
            .await;
            node
        }
    }

    impl TestAdapter {
        /// Hands the session the next thing from the broker, and does what it
        /// asks of the connection. Returns the rest of its actions.
        async fn pump(&mut self) -> Vec<adapter::Action> {
            let event = tokio::time::timeout(NEVER, self.events.recv())
                .await
                .expect("nothing from the broker in time")
                .expect("the adapter's connection ended");
            let actions = match event {
                MqttEvent::Connected => self.session.handle(unix_ms(), adapter::Event::Connected),
                MqttEvent::Message(publish) => self.session.handle(
                    unix_ms(),
                    adapter::Event::Received {
                        topic: &publish.topic,
                        payload: &publish.payload,
                    },
                ),
                MqttEvent::Closed(why) => panic!("the adapter's connection closed: {why:?}"),
                _ => Vec::new(),
            };
            self.act(actions).await
        }

        async fn act(&mut self, actions: Vec<adapter::Action>) -> Vec<adapter::Action> {
            let mut rest = Vec::new();
            for action in actions {
                match action {
                    adapter::Action::Subscribe { topic, .. } => {
                        self.handle
                            .subscribe(&[(&topic, QoS::AtLeastOnce)])
                            .await
                            .unwrap();
                    }
                    // Published, and passed on so a test can look at it.
                    adapter::Action::Publish(message) => {
                        let qos = match message.qos {
                            SessionQoS::AtMostOnce => QoS::AtMostOnce,
                            SessionQoS::AtLeastOnce => QoS::AtLeastOnce,
                        };
                        self.handle
                            .publish(&message.topic, &message.payload, qos, message.retain)
                            .await
                            .unwrap();
                        rest.push(adapter::Action::Publish(message));
                    }
                    adapter::Action::Disconnect => self.handle.disconnect().await,
                    other => rest.push(other),
                }
            }
            rest
        }

        /// Fires one command through the session, and returns the payload of
        /// the NDATA it published.
        async fn fire(&mut self, command: &str) -> Vec<u8> {
            let actions = self
                .session
                .handle(unix_ms(), adapter::Event::Fire(command));
            let published = self.act(actions).await;
            match &published[..] {
                [
                    adapter::Action::Publish(Message { payload, .. }),
                    adapter::Action::Stepped { .. },
                ] => payload.clone(),
                other => panic!("{command} wasn't sent: {other:?}"),
            }
        }
    }

    /// The host's setpoints now.
    fn held(desk: &Desk) -> (i32, i32) {
        let offer = *desk.watch().borrow();
        (offer.setpoint_w, offer.setpoint_var)
    }

    #[tokio::test]
    async fn a_step_from_the_decoder_adapter_changes_the_next_lease() {
        let bench = Bench::start();
        let desk = Arc::new(Desk::new(Held::new(3000, 0).unwrap()));
        // Leases last a minute, so the next renewal is 20 s away, and a
        // lease that comes within `NEVER` is the fresh one.
        let _host = bench.host_with_input(60_000, &desk);
        let mut site = bench.site(None).await;
        let first = site.lease().await;
        assert_eq!((first.sequence, first.setpoint_w), (1, 3000));

        let mut node = bench.adapter().await;
        node.fire("real-down").await;
        let fresh = site.lease().await;
        assert_eq!(
            (fresh.sequence, fresh.setpoint_w, fresh.setpoint_var),
            (2, 2500, 0)
        );
        node.fire("reactive-up").await;
        let fresh = site.lease().await;
        assert_eq!(
            (fresh.sequence, fresh.setpoint_w, fresh.setpoint_var),
            (3, 2500, 550)
        );
        assert_eq!(held(&desk), (2500, 550));
    }

    #[tokio::test]
    async fn a_repeated_step_sequence_changes_nothing() {
        let bench = Bench::start();
        let desk = Arc::new(Desk::new(Held::new(3000, 0).unwrap()));
        let _host = bench.host_with_input(60_000, &desk);
        let mut site = bench.site(None).await;
        assert_eq!(site.lease().await.setpoint_w, 3000);
        let mut node = bench.adapter().await;
        node.fire("real-down").await;
        assert_eq!(site.lease().await.setpoint_w, 2500);

        // Published past the session, each with the next Sparkplug seq (the
        // NBIRTH was 0 and step 1 was 1), so only the step's own sequence
        // can stop them: step 1 again, then step 2.
        let topic = format!("spBv1.0/bench/NDATA/{INPUT}");
        for (seq, sequence) in [(2, 1), (3, 2)] {
            let step = input::Step {
                run_nonce: RUN,
                sequence,
                command: "real-down".into(),
            };
            let payload = input::data(unix_ms(), seq, &step).encode();
            node.handle
                .publish(&topic, &payload, QoS::AtMostOnce, false)
                .await
                .unwrap();
        }
        // Step 2 is taken, and the lease it brings is the next one: had
        // the repeat been taken too, the host would hold 1500 W.
        let fresh = site.lease().await;
        assert_eq!((fresh.sequence, fresh.setpoint_w), (3, 2000));
        assert_eq!(held(&desk), (2000, 0));
    }

    #[tokio::test]
    async fn a_repeated_ndata_asks_the_adapter_for_a_new_birth_and_changes_nothing() {
        let bench = Bench::start();
        let desk = Arc::new(Desk::new(Held::new(3000, 0).unwrap()));
        let _host = bench.host_with_input(60_000, &desk);
        let mut site = bench.site(None).await;
        site.lease().await;
        let mut node = bench.adapter().await;
        let step_1 = node.fire("real-down").await;
        assert_eq!(site.lease().await.setpoint_w, 2500);

        // The same NDATA again, as a broker might deliver it twice: its seq
        // is out of order, so the host drops it and asks for a rebirth.
        node.handle
            .publish(
                &format!("spBv1.0/bench/NDATA/{INPUT}"),
                &step_1,
                QoS::AtMostOnce,
                false,
            )
            .await
            .unwrap();
        let birth = within("new NBIRTH from the adapter", async {
            loop {
                let published = node.pump().await;
                let birth = published.iter().find_map(|action| match action {
                    adapter::Action::Publish(Message { topic, payload, .. })
                        if topic.contains("/NBIRTH/") =>
                    {
                        Some(payload.clone())
                    }
                    _ => None,
                });
                if let Some(birth) = birth {
                    break birth;
                }
            }
        })
        .await;
        let birth = input::read_birth(&Payload::decode(&birth).unwrap()).unwrap();
        assert_eq!(birth.last_sequence, Some(1));
        // After the new birth, the next step is taken, once.
        node.fire("real-down").await;
        let fresh = site.lease().await;
        assert_eq!((fresh.sequence, fresh.setpoint_w), (3, 2000));
        assert_eq!(held(&desk), (2000, 0));
    }

    #[tokio::test]
    async fn data_from_an_adapter_that_isnt_born_brings_a_rebirth_request() {
        let bench = Bench::start();
        let desk = Arc::new(Desk::new(Held::new(3000, 0).unwrap()));
        let _host = bench.host_with_input(60_000, &desk);
        let mut site = bench.site(None).await;
        site.lease().await;
        // A step from a node the host never saw born, on a bare connection
        // that listens to the node's NCMD.
        let stream = tls::connect(bench.address, "127.0.0.1", bench.tls(INPUT))
            .await
            .unwrap();
        let (handle, mut events) =
            connection::spawn(MqttConfig::new("bare-argus-input"), stream, mqtt_clock()).unwrap();
        assert!(matches!(events.recv().await, Some(MqttEvent::Connected)));
        let ncmd = format!("spBv1.0/bench/NCMD/{INPUT}");
        handle
            .subscribe(&[(&ncmd, QoS::AtLeastOnce)])
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(MqttEvent::Subscribed { .. })
        ));
        let step = input::Step {
            run_nonce: RUN,
            sequence: 1,
            command: "real-down".into(),
        };
        handle
            .publish(
                &format!("spBv1.0/bench/NDATA/{INPUT}"),
                &input::data(unix_ms(), 1, &step).encode(),
                QoS::AtMostOnce,
                false,
            )
            .await
            .unwrap();
        let sent_after = unix_ms();
        let request = within("NCMD", async {
            loop {
                let event = tokio::time::timeout(NEVER, events.recv())
                    .await
                    .expect("no NCMD in time")
                    .expect("the connection ended");
                if let MqttEvent::Message(publish) = event {
                    assert_eq!(publish.topic, ncmd);
                    break publish;
                }
            }
        })
        .await;
        let payload = assert_an_ncmd(&request, sent_after);
        assert_eq!(metrics::commands(&payload), [metrics::Command::Rebirth]);
        assert_eq!(held(&desk), (3000, 0), "the step wasn't taken");
    }

    /// Checks one NCMD as Sparkplug has the host send it, delivered to a
    /// subscriber at QoS 1: at QoS 0 (tck-id-payloads-ncmd-qos), with a
    /// timestamp no earlier than `sent_after` and no later than now
    /// (tck-id-payloads-ncmd-timestamp), and no datatypes
    /// (tck-id-payloads-metric-datatype-not-req). Returns its payload.
    fn assert_an_ncmd(publish: &governor_mqtt::packet::Publish, sent_after: u64) -> Payload {
        assert_eq!(publish.qos, QoS::AtMostOnce, "on {}", publish.topic);
        let payload = Payload::decode(&publish.payload).unwrap();
        let timestamp = payload.timestamp.expect("an NCMD with no timestamp");
        assert!(
            (sent_after..=unix_ms()).contains(&timestamp),
            "{timestamp} isn't when it was sent"
        );
        assert!(
            payload.metrics.iter().all(|m| m.datatype.is_none()),
            "{payload:?}"
        );
        payload
    }

    #[tokio::test]
    async fn the_hosts_leases_and_acks_go_at_qos_0_with_when_they_were_sent() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        // A listener on the site's NCMD at QoS 1, so a command published
        // at QoS 1 would come at QoS 1.
        let (listener, mut ncmds) =
            watch_topic(&bench, "bench-1", "spBv1.0/bench/NCMD/bench-1").await;
        let sent_after = unix_ms();
        let _host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;
        site.send(1, false).await;
        site.until(|action| matches!(action, Action::Ack { .. }).then_some(()))
            .await;
        within("lease and ack on the listener", async {
            let (mut leases, mut acks) = (0, 0);
            while leases == 0 || acks == 0 {
                let event = tokio::time::timeout(NEVER, ncmds.recv())
                    .await
                    .expect("no NCMD in time")
                    .expect("the listener's connection ended");
                if let MqttEvent::Message(publish) = event {
                    let payload = assert_an_ncmd(&publish, sent_after);
                    match metrics::commands(&payload).as_slice() {
                        [metrics::Command::Lease(_)] => leases += 1,
                        [metrics::Command::Ack { stream, .. }] => {
                            assert_eq!(*stream, STREAM, "the stream the birth named");
                            acks += 1;
                        }
                        other => panic!("not a lease or an ack: {other:?}"),
                    }
                }
            }
        })
        .await;
        drop(listener);
    }

    #[tokio::test]
    async fn the_host_says_it_is_online_again_when_its_state_is_made_offline() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let _host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;
        let (_watcher, mut states) = watch_state(&bench).await;
        let online = next_state(&mut states).await;
        assert!(online.online);
        // Another client with the host's certificate says the host is
        // offline, retained, as a will left over from an earlier connection
        // of the host's would. The broker takes a host's STATE only from
        // its certificate.
        let offline = State {
            online: false,
            timestamp: online.timestamp,
        };
        let (earlier, _heard) = watch_topic(&bench, "host", "spBv1.0/STATE/host").await;
        earlier
            .publish(
                "spBv1.0/STATE/host",
                &offline.encode(),
                QoS::AtLeastOnce,
                true,
            )
            .await
            .unwrap();
        assert_eq!(next_state(&mut states).await, offline);
        // The host answers in its own name, with its will's timestamp.
        assert_eq!(next_state(&mut states).await, online);
        let (_late, mut late) = watch_state(&bench).await;
        assert_eq!(next_state(&mut late).await, online, "retained, online");
    }

    fn sample(sequence: u64) -> Sample {
        Sample {
            time_ms: 1_764_500_000_000 + sequence,
            output_w: 3000,
            output_var: 1500,
            soc_permille: 500,
            lease_w: Some(3000),
            lease_var: Some(1500),
        }
    }

    fn fixed(setpoint_w: i32, setpoint_var: i32) -> watch::Sender<Offer> {
        watch::Sender::new(Offer {
            setpoint_w,
            setpoint_var,
        })
    }

    #[tokio::test]
    async fn a_born_site_is_leased_from_above_its_last_lease_and_its_records_are_kept_and_acknowledged()
     {
        let bench = Bench::start();
        let offers = fixed(3000, -1500);
        let host = bench.host(3000, offers.subscribe());
        let mut site = bench.site(Some(4)).await;

        let lease = site.lease().await;
        assert_eq!(
            lease,
            metrics::Lease {
                issuer: ISSUER,
                boot_nonce: NONCE,
                sequence: 5,
                setpoint_w: 3000,
                setpoint_var: -1500,
                duration_ms: 3000,
            },
            "above the birth's 4"
        );
        // Renewed a third of the duration on, under the next number.
        assert_eq!(site.lease().await.sequence, 6);

        // Records go up, one twice; each is kept once, and the ack covers
        // them all.
        site.send(1, false).await;
        site.send(2, false).await;
        site.send(2, true).await;
        let through = site
            .until(|action| match action {
                Action::Ack { through } => Some(*through),
                _ => None,
            })
            .await;
        assert!(through <= 2, "acked {through}");
        let through = if through == 2 {
            through
        } else {
            site.until(|action| match action {
                Action::Ack { through } => Some(*through),
                _ => None,
            })
            .await
        };
        assert_eq!(through, 2);
        let streams = host.streams.lock().unwrap();
        assert_eq!(streams.through("bench-1", STREAM), Some(2));
    }

    /// Under model predictive dispatch the lease task plans from the site's
    /// live records: nothing to plan from at first, so 0 W; a historical
    /// record is old news and changes nothing; a live one is planned from
    /// at the next step. Steps of 900 ms, each lease running to its step's
    /// end plus 300 ms.
    #[tokio::test]
    async fn under_mpc_a_born_site_is_planned_from_its_live_records_only() {
        use governor_node::site::LIMITS;

        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let plant =
            crate::mpc::Plant::new(LIMITS, 10_000, Duration::from_millis(900), 5, 10).unwrap();
        let leasing = Leasing::Mpc {
            config: Arc::new(crate::mpc::Config {
                plant,
                step_ms: 900,
                margin_ms: 300,
                profile: None,
                stale_ms: crate::mpc::STALE_MS,
            }),
            origin: tokio::time::Instant::now(),
        };
        let _host = bench.host_with(leasing, offers.subscribe(), None);
        let mut site = bench.site(None).await;

        let first = site.lease().await;
        assert_eq!(
            (first.sequence, first.setpoint_w, first.setpoint_var),
            (1, 0, 0)
        );
        assert!((300..=1200).contains(&first.duration_ms), "{first:?}");

        // The next step's first lease is the one whose duration grows.
        async fn next_step(site: &mut TestSite, mut last: u32) -> metrics::Lease {
            loop {
                let lease = site.lease().await;
                assert!((300..=1200).contains(&lease.duration_ms), "{lease:?}");
                if lease.duration_ms > last {
                    return lease;
                }
                last = lease.duration_ms;
            }
        }
        site.send(1, true).await;
        let lease = next_step(&mut site, first.duration_ms).await;
        let lease = next_step(&mut site, lease.duration_ms).await;
        assert_eq!(
            lease.setpoint_w, 0,
            "a historical record isn't planned from"
        );

        // The sample says 3000 W at 500 permille, the held setpoint is
        // 3000 W: the plan holds it.
        site.send(2, false).await;
        let lease = next_step(&mut site, lease.duration_ms).await;
        let lease = next_step(&mut site, lease.duration_ms).await;
        assert_eq!(
            (lease.setpoint_w, lease.setpoint_var),
            (3000, 0),
            "{lease:?}"
        );
    }

    #[tokio::test]
    async fn a_record_from_another_stream_within_a_birth_is_neither_kept_nor_acknowledged() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;
        let ack = |action: &Action| match action {
            Action::Ack { through } => Some(*through),
            _ => None,
        };

        // The birth's stream is the one its NBIRTH names, even when a
        // record of another comes first. Record 2 of another stream is
        // skipped too, so record 3 of this one is past a gap.
        site.send_from(STREAM + 1, 1, false).await;
        site.send_from(STREAM, 1, false).await;
        site.send_from(STREAM + 1, 2, false).await;
        site.send_from(STREAM, 3, false).await;
        assert_eq!(site.until(ack).await, 1);
        site.send_from(STREAM, 2, false).await;
        assert_eq!(site.until(ack).await, 2);
        let streams = host.streams.lock().unwrap();
        assert_eq!(streams.through("bench-1", STREAM), Some(2));
        assert_eq!(streams.through("bench-1", STREAM + 1), None);
    }

    #[tokio::test]
    async fn a_record_is_on_disk_before_the_host_acknowledges_it() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;

        // The record file can't be synced: the record is kept, but not
        // acknowledged, however many times the host tries.
        let streams = Arc::clone(&host.streams);
        streams
            .lock()
            .unwrap()
            .sync_fails
            .store(true, Ordering::Relaxed);
        site.send(1, false).await;
        let tried_twice = timeout(NEVER, async {
            while streams.lock().unwrap().syncs_failed.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        tokio::pin!(tried_twice);
        loop {
            tokio::select! {
                biased;
                tried = &mut tried_twice => {
                    tried.expect("the host never tried to sync the record file");
                    break;
                }
                actions = site.pump() => assert!(
                    !actions.iter().any(|a| matches!(a, Action::Ack { .. })),
                    "acknowledged a record that isn't on disk: {actions:?}"
                ),
            }
        }
        assert_eq!(streams.lock().unwrap().through("bench-1", STREAM), Some(1));

        // On disk at last: now it's acknowledged.
        streams
            .lock()
            .unwrap()
            .sync_fails
            .store(false, Ordering::Relaxed);
        let through = site
            .until(|action| match action {
                Action::Ack { through } => Some(*through),
                _ => None,
            })
            .await;
        assert_eq!(through, 1);
    }

    /// A record the host already holds can only have been sent again, so it
    /// must come flagged is_historical; the summaries count those that
    /// don't, for the drill's check 5.
    #[tokio::test]
    async fn a_record_the_host_already_holds_counts_as_unflagged_unless_it_is_historical() {
        use crate::tests::{Captured, field};

        let (log, _capturing) = Captured::start();
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let _host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;
        site.send_from(STREAM, 1, false).await;
        // Sent again: once flagged, as a site must, and twice not.
        site.send_from(STREAM, 1, true).await;
        site.send_from(STREAM, 1, false).await;
        site.send_from(STREAM, 1, false).await;
        // A new record flagged is no duplicate.
        site.send_from(STREAM, 2, true).await;
        site.until(|action| match action {
            Action::Ack { through: 2 } => Some(()),
            _ => None,
        })
        .await;
        let summaries = log.summaries();
        let total = |name: &str| -> u64 { summaries.iter().map(|line| field(line, name)).sum() };
        assert_eq!(total("duplicates"), 3, "{summaries:#?}");
        assert_eq!(total("unflagged"), 2, "{summaries:#?}");
    }

    /// What the outage drill's bandwidth figures over Sparkplug come from:
    /// each message's topic and payload, by kind, each way. Real time
    /// passes, so where the host's once-a-second summaries fall among the
    /// records isn't fixed; the test adds every field up over all of them.
    #[tokio::test]
    async fn the_summaries_count_each_messages_topic_and_payload_bytes_by_kind() {
        use crate::tests::{Captured, field};

        let (log, _capturing) = Captured::start();

        let bench = Bench::start();
        let offers = fixed(3000, 1500);
        // One lease, at the birth: the next would be 20 s away.
        let _host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        assert_eq!(site.published.len(), 1, "the NBIRTH alone");
        let birth = site.published[0];
        site.lease().await;

        let live_1 = site.send_from(STREAM, 1, false).await;
        let replay_1 = site.send_from(STREAM, 1, true).await;
        let elsewhere = site.send_from(STREAM + 1, 1, false).await;
        let live_2 = site.send_from(STREAM, 2, false).await;
        // The summary that goes with an acknowledgment is logged before
        // the acknowledgment can reach the site.
        site.until(|action| match action {
            Action::Ack { through: 2 } => Some(()),
            _ => None,
        })
        .await;
        // One more record, acknowledged at a later summary, so the counts
        // must start afresh after each line, the lease's bytes included.
        let live_3 = site.send_from(STREAM, 3, false).await;
        site.until(|action| match action {
            Action::Ack { through: 3 } => Some(()),
            _ => None,
        })
        .await;

        let summaries = log.summaries();
        assert!(summaries.len() >= 2, "{summaries:#?}");
        let total = |name: &str| -> u64 { summaries.iter().map(|line| field(line, name)).sum() };
        assert_eq!(total("live"), 3, "the other stream's record isn't live");
        assert_eq!(total("live_bytes"), live_1 + live_2 + live_3);
        assert_eq!(total("replay_bytes"), replay_1);
        assert_eq!(total("other_bytes"), birth + elsewhere);
        assert_eq!(site.leases_heard.len(), 1);
        assert_eq!(total("leases"), 1);
        assert_eq!(total("lease_bytes"), site.leases_heard[0]);
        assert!(!site.acks_heard.is_empty());
        assert_eq!(total("acks"), site.acks_heard.len() as u64);
        assert_eq!(total("ack_bytes"), site.acks_heard.iter().sum::<u64>());
    }

    #[tokio::test]
    async fn a_command_changes_the_next_lease_at_once() {
        let bench = Bench::start();
        let desk = Desk::new(Held::new(3000, 0).unwrap());
        // Leases last a minute, so the next renewal is 20 s away, and a
        // lease that comes within `NEVER` is the fresh one.
        let _host = bench.host(60_000, desk.watch());
        let mut site = bench.site(None).await;
        let first = site.lease().await;
        assert_eq!((first.sequence, first.setpoint_w), (1, 3000));

        assert_eq!(desk.apply("real-down"), "held 2500 W, 0 var");
        let fresh = site.lease().await;
        assert_eq!(
            (fresh.sequence, fresh.setpoint_w, fresh.setpoint_var),
            (2, 2500, 0)
        );
    }

    #[tokio::test]
    async fn a_site_whose_messages_come_out_of_order_is_asked_to_be_born_again() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(Some(10)).await;
        assert_eq!(site.lease().await.sequence, 11);

        // An NDATA that skips a seq, published past the session.
        let mut skipped = metrics::data(
            unix_ms(),
            5,
            &Telemetry {
                stream: STREAM,
                sequence: 1,
                historical: false,
                lost: 0,
                sample: sample(1),
            },
        );
        skipped.seq = Some(5);
        site.handle
            .publish(
                "spBv1.0/bench/NDATA/bench-1",
                &skipped.encode(),
                QoS::AtMostOnce,
                false,
            )
            .await
            .unwrap();
        // The host asks for a rebirth, and the session gives one: the
        // replay it asks for comes with the new NBIRTH, and the host leases
        // the new birth afresh.
        site.until(|action| matches!(action, Action::ResendUnacknowledged).then_some(()))
            .await;
        let lease = site.lease().await;
        assert_eq!(lease.sequence, 11, "numbered again from the new birth");
        // Nothing from the skipped NDATA was kept.
        assert_eq!(
            host.streams.lock().unwrap().through("bench-1", STREAM),
            None
        );
    }

    /// A watcher of the host's STATE: its retained value, then each change.
    async fn watch_state(bench: &Bench) -> (Handle, mpsc::UnboundedReceiver<MqttEvent>) {
        watch_topic(bench, "bench-1", "spBv1.0/STATE/host").await
    }

    /// A bare client with `client`'s certificate subscribed to `topic` at
    /// QoS 1, under a client id of its own.
    async fn watch_topic(
        bench: &Bench,
        client: &str,
        topic: &str,
    ) -> (Handle, mpsc::UnboundedReceiver<MqttEvent>) {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let stream = tls::connect(bench.address, "127.0.0.1", bench.tls(client))
            .await
            .unwrap();
        let client = format!("watcher-{}", COUNT.fetch_add(1, Ordering::Relaxed));
        let (handle, mut events) =
            connection::spawn(MqttConfig::new(&client), stream, mqtt_clock()).unwrap();
        assert!(matches!(events.recv().await, Some(MqttEvent::Connected)));
        handle
            .subscribe(&[(topic, QoS::AtLeastOnce)])
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(MqttEvent::Subscribed { .. })
        ));
        (handle, events)
    }

    async fn next_state(events: &mut mpsc::UnboundedReceiver<MqttEvent>) -> State {
        next_state_and_qos(events).await.0
    }

    /// The same, with the QoS it was delivered at.
    async fn next_state_and_qos(events: &mut mpsc::UnboundedReceiver<MqttEvent>) -> (State, QoS) {
        within("STATE", async {
            loop {
                let event = tokio::time::timeout(NEVER, events.recv())
                    .await
                    .expect("no STATE in time")
                    .expect("the watcher's connection ended");
                if let MqttEvent::Message(publish) = event {
                    let state = State::decode(&publish.payload).expect("a STATE payload");
                    return (state, publish.qos);
                }
            }
        })
        .await
    }

    #[tokio::test]
    async fn a_stopped_host_says_it_is_offline_and_its_sites_die() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;
        let (_watcher, mut states) = watch_state(&bench).await;
        let online = next_state(&mut states).await;
        assert!(online.online, "retained, and online");

        host.stop.send_replace(true);
        let offline = next_state(&mut states).await;
        assert_eq!(
            offline,
            State {
                online: false,
                timestamp: online.timestamp
            }
        );
        tokio::time::timeout(NEVER, host.task)
            .await
            .expect("the host didn't stop")
            .unwrap();
        // The site takes it, publishes its NDEATH and disconnects.
        within("death of the site", async {
            while site.session.is_born() {
                site.pump().await;
            }
        })
        .await;
        // Retained: whoever looks next sees offline.
        let (_late, mut late) = watch_state(&bench).await;
        assert!(!next_state(&mut late).await.online);
    }

    #[tokio::test]
    async fn a_host_that_dies_is_declared_offline_by_its_will_which_its_sites_take() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        let host = bench.host(60_000, offers.subscribe());
        let mut site = bench.site(None).await;
        site.lease().await;
        // Gone without a word: no STATE, no DISCONNECT. The broker publishes
        // the will, with the online STATE's timestamp, so the site doesn't
        // take it for stale.
        host.task.abort();
        within("death of the site", async {
            while site.session.is_born() {
                let refused = site.pump().await;
                assert!(
                    !refused.iter().any(|a| matches!(a, Action::Refused(_))),
                    "{refused:?}"
                );
            }
        })
        .await;
        // Retained at the will's QoS, 1, as Sparkplug asks
        // (tck-id-payloads-state-will-message-qos): a watcher subscribed
        // at QoS 1 gets it at QoS 1.
        let (_watcher, mut states) = watch_state(&bench).await;
        let (state, qos) = next_state_and_qos(&mut states).await;
        assert!(!state.online);
        assert_eq!(qos, QoS::AtLeastOnce);
    }

    #[tokio::test]
    async fn the_host_subscribes_before_it_says_it_is_online() {
        use governor_mqtt::packet::{ConnectReturnCode, Packet};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A stand-in broker on an in-memory stream, so what's read here is
        // exactly the order the host wrote its packets in.
        let bench = Bench::start();
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let (handle, events) =
            connection::spawn(MqttConfig::new("host"), ours, mqtt_clock()).unwrap();
        let (_stop, stop) = watch::channel(false);
        let mut host = Host {
            options: Options {
                broker: bench.address,
                group: id("bench"),
                host_id: id("host"),
                input_node: None,
            },
            tls: bench.tls("host"),
            leasing: Leasing::Fixed {
                duration_ms: 60_000,
            },
            offers: fixed(3000, 0).subscribe(),
            desk: None,
            streams: Arc::new(Mutex::new(Streams::default())),
            stop,
        };
        let _task = tokio::spawn(async move { host.connection(handle, events, 1).await });

        let mut buffer = Vec::new();
        let mut next = async |theirs: &mut tokio::io::DuplexStream| loop {
            if let Some((packet, used)) = Packet::decode(&buffer, 1 << 16).unwrap() {
                buffer.drain(..used);
                return packet;
            }
            let mut chunk = [0; 4096];
            let n = timeout(NEVER, theirs.read(&mut chunk))
                .await
                .expect("nothing from the host in time")
                .unwrap();
            assert!(n > 0, "the host closed the connection");
            buffer.extend_from_slice(&chunk[..n]);
        };
        assert!(matches!(next(&mut theirs).await, Packet::Connect(_)));
        let mut connack = Vec::new();
        Packet::ConnAck {
            session_present: false,
            code: ConnectReturnCode::Accepted,
        }
        .encode(&mut connack)
        .unwrap();
        theirs.write_all(&connack).await.unwrap();

        // First the subscription to the group's births, data and deaths
        // (tck-id-message-flow-phid-sparkplug-subscription) and to its own
        // STATE (tck-id-payloads-state-subscribe), and only then the
        // online STATE.
        match next(&mut theirs).await {
            Packet::Subscribe { filters, .. } => {
                let filters: Vec<_> = filters.into_iter().map(|(f, _)| f).collect();
                let mut expected = Nodes::new(id("bench")).subscriptions().to_vec();
                expected.push("spBv1.0/STATE/host".to_string());
                assert_eq!(filters, expected);
            }
            other => panic!("before subscribing: {other:?}"),
        }
        match next(&mut theirs).await {
            Packet::Publish(publish) => {
                assert_eq!(publish.topic, "spBv1.0/STATE/host");
                assert!(State::decode(&publish.payload).unwrap().online);
            }
            other => panic!("not the online STATE: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_rebirth_request_stops_the_sites_leases() {
        let bench = Bench::start();
        let offers = fixed(3000, 0);
        // Renewed every 200 ms, so a lease task left running shows up at
        // once.
        let _host = bench.host(600, offers.subscribe());
        let mut site = bench.site(None).await;
        assert_eq!(site.lease().await.sequence, 1);

        // An NDATA that skips a seq, published past the session.
        let mut skipped = metrics::data(
            unix_ms(),
            5,
            &Telemetry {
                stream: STREAM,
                sequence: 1,
                historical: false,
                lost: 0,
                sample: sample(1),
            },
        );
        skipped.seq = Some(5);
        site.handle
            .publish(
                "spBv1.0/bench/NDATA/bench-1",
                &skipped.encode(),
                QoS::AtMostOnce,
                false,
            )
            .await
            .unwrap();

        // The site holds back its new NBIRTH, reading the broker past its
        // session: after the rebirth request, the host has lost track of
        // the site and leases it no more, for five renewals' time.
        let commands = |publish: &governor_mqtt::packet::Publish| {
            metrics::commands(&Payload::decode(&publish.payload).unwrap())
        };
        within("rebirth request", async {
            loop {
                let event = timeout(NEVER, site.events.recv())
                    .await
                    .expect("no rebirth request in time")
                    .unwrap();
                if let MqttEvent::Message(publish) = event
                    && commands(&publish) == [metrics::Command::Rebirth]
                {
                    break;
                }
            }
        })
        .await;
        let quiet = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(quiet);
        loop {
            tokio::select! {
                () = &mut quiet => break,
                event = site.events.recv() => match event.unwrap() {
                    MqttEvent::Message(publish) => {
                        panic!("after the rebirth request: {:?}", commands(&publish))
                    }
                    MqttEvent::Closed(why) => panic!("the site's connection closed: {why:?}"),
                    _ => {}
                },
            }
        }
    }
}
