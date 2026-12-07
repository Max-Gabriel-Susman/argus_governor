//! The site's metrics: their names, aliases and datatypes, the payloads that
//! carry them, and what an NCMD asks for.
//!
//! The NBIRTH declares every metric with its name, alias and datatype. NDATA
//! then sends telemetry by alias alone, without the datatype, as Sparkplug
//! 3.0 recommends. An NCMD may name a metric or give its alias, and may leave
//! its datatype out; if it gives one, it must be the metric's. Every reader
//! here but one finds a metric by [`Metric::refers_to`]'s rule, so a name
//! and an alias that disagree are neither metric. The exception is
//! [`read_bd_seq`], which goes by the name `bdSeq` alone and takes it
//! whatever alias it carries: a host reads an NDEATH without the NBIRTH's
//! aliases in mind, so it has no alias to hold one against, and reads an
//! NBIRTH's `bdSeq` the same way so that a birth and its death match.
//!
//! | Metric | Alias | Datatype | Written by the host |
//! | --- | --- | --- | --- |
//! | `bdSeq` | none | Int64 | no |
//! | `Node Control/Rebirth` | 1 | Boolean | yes: true asks for a new NBIRTH |
//! | `Telemetry/Ack` | 2 | UInt64 | yes: the highest sequence the host has stored, with `Telemetry/ack_stream` |
//! | `Telemetry/ack_stream` | 5 | UInt64 | yes: the stream an ack is for, with `Telemetry/Ack` |
//! | `Site/boot_nonce` | 3 | UInt64 | no: the nonce this run's leases must quote |
//! | `Site/last_lease_sequence` | 4 | UInt32, null before the first lease | no |
//! | `Lease/issuer` | 10 | UInt16 | yes, as part of a whole lease |
//! | `Lease/boot_nonce` | 11 | UInt64 | yes, as part of a whole lease |
//! | `Lease/sequence` | 12 | UInt32 | yes, as part of a whole lease |
//! | `Lease/setpoint_w` | 13 | Int32 | yes, as part of a whole lease |
//! | `Lease/setpoint_var` | 14 | Int32 | yes, as part of a whole lease |
//! | `Lease/duration_ms` | 15 | UInt32 | yes, as part of a whole lease |
//! | `Telemetry/output_w` | 20 | Int32 | no |
//! | `Telemetry/output_var` | 21 | Int32 | no |
//! | `Telemetry/soc_permille` | 22 | UInt16 | no |
//! | `Telemetry/lease_w` | 23 | Int32, null without a lease | no |
//! | `Telemetry/lease_var` | 24 | Int32, null without a lease | no |
//! | `Telemetry/lost` | 25 | UInt64 | no |
//! | `Telemetry/stream` | 26 | UInt64 | no |
//! | `Telemetry/sequence` | 27 | UInt64 | no |
//! | `Site Health/lease_state` | 30 | UInt16: 0 never held, 1 valid, 2 lapsed | no |
//! | `Site Health/since_renewal_ms` | 31 | UInt64, null before the first lease | no |
//! | `Site Health/backlog` | 32 | UInt64 | no |
//! | `Site Health/oldest_unacked_ms` | 33 | UInt64, null with nothing unacknowledged | no |
//! | `Site Health/replay_per_s` | 34 | UInt32 | no |
//! | `Site Health/thinning` | 35 | UInt32 | no |
//! | `Site Health/plc_state` | 36 | UInt16: 0 TRIPPED, 1 STARTING, 2 RUNNING, 3 STOPPING; null with no PLC or none read lately | no |
//!
//! The `Site Health/` metrics go in an NDATA of their own, right after each
//! birth and then every 10 s while the site is born. They describe the site
//! as it is now, so they're never stored or replayed, and never marked
//! historical.
//!
//! `bdSeq` goes by name alone, in the NBIRTH and the NDEATH, since a host
//! reads the NDEATH without the NBIRTH's aliases in mind.
//!
//! The two `Site/` metrics are what the JSON-lines birth tells the host: the
//! boot nonce, drawn fresh at each start, which a lease must quote to count
//! (the gateway keeps it below 2^53, so a host holding it as a signed 64-bit
//! integer or a double quotes it back unchanged),
//! and the last lease sequence the site accepted, so a host that restarted
//! numbers its leases above it. Only the NBIRTH carries them.
//!
//! An acknowledgment is `Telemetry/Ack` and `Telemetry/ack_stream` together,
//! in one NCMD, each once: the highest sequence the host has stored and the
//! stream it's of, since a sequence means nothing without its stream. The
//! NBIRTH declares `Telemetry/ack_stream` with the stream the site's store
//! holds, and `Telemetry/Ack` with the last acknowledgment it took for it.

use governor_uplink::{Health, LeaseState, PlcState, Sample};

use crate::codec::{Metric, Payload, Value};

/// The Sparkplug datatypes this crate uses, by their numbers in the
/// specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum DataType {
    Int32 = 3,
    Int64 = 4,
    UInt16 = 6,
    UInt32 = 7,
    UInt64 = 8,
    Boolean = 11,
    String = 12,
}

/// One of the site's metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Name {
    BdSeq,
    Rebirth,
    Ack,
    AckStream,
    BootNonce,
    LastLeaseSequence,
    LeaseIssuer,
    LeaseBootNonce,
    LeaseSequence,
    LeaseSetpointW,
    LeaseSetpointVar,
    LeaseDurationMs,
    OutputW,
    OutputVar,
    SocPermille,
    LeaseW,
    LeaseVar,
    Lost,
    Stream,
    Sequence,
    HealthLeaseState,
    HealthSinceRenewal,
    HealthBacklog,
    HealthOldestUnacked,
    HealthReplayRate,
    HealthThinning,
    HealthPlcState,
}

impl Name {
    /// Every metric, in the order the NBIRTH declares them.
    pub const ALL: [Self; 27] = [
        Self::BdSeq,
        Self::Rebirth,
        Self::Ack,
        Self::AckStream,
        Self::BootNonce,
        Self::LastLeaseSequence,
        Self::LeaseIssuer,
        Self::LeaseBootNonce,
        Self::LeaseSequence,
        Self::LeaseSetpointW,
        Self::LeaseSetpointVar,
        Self::LeaseDurationMs,
        Self::OutputW,
        Self::OutputVar,
        Self::SocPermille,
        Self::LeaseW,
        Self::LeaseVar,
        Self::Lost,
        Self::Stream,
        Self::Sequence,
        Self::HealthLeaseState,
        Self::HealthSinceRenewal,
        Self::HealthBacklog,
        Self::HealthOldestUnacked,
        Self::HealthReplayRate,
        Self::HealthThinning,
        Self::HealthPlcState,
    ];

    /// The seven in each health NDATA.
    pub const HEALTH: [Self; 7] = [
        Self::HealthLeaseState,
        Self::HealthSinceRenewal,
        Self::HealthBacklog,
        Self::HealthOldestUnacked,
        Self::HealthReplayRate,
        Self::HealthThinning,
        Self::HealthPlcState,
    ];

    /// The six that make up a lease, in the JSON-lines lease's order.
    pub const LEASE: [Self; 6] = [
        Self::LeaseIssuer,
        Self::LeaseBootNonce,
        Self::LeaseSequence,
        Self::LeaseSetpointW,
        Self::LeaseSetpointVar,
        Self::LeaseDurationMs,
    ];

    /// The two that make up an acknowledgment.
    pub const ACK: [Self; 2] = [Self::Ack, Self::AckStream];

    /// The eight in each telemetry record's NDATA.
    pub const TELEMETRY: [Self; 8] = [
        Self::OutputW,
        Self::OutputVar,
        Self::SocPermille,
        Self::LeaseW,
        Self::LeaseVar,
        Self::Lost,
        Self::Stream,
        Self::Sequence,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BdSeq => "bdSeq",
            Self::Rebirth => "Node Control/Rebirth",
            Self::Ack => "Telemetry/Ack",
            Self::AckStream => "Telemetry/ack_stream",
            Self::BootNonce => "Site/boot_nonce",
            Self::LastLeaseSequence => "Site/last_lease_sequence",
            Self::LeaseIssuer => "Lease/issuer",
            Self::LeaseBootNonce => "Lease/boot_nonce",
            Self::LeaseSequence => "Lease/sequence",
            Self::LeaseSetpointW => "Lease/setpoint_w",
            Self::LeaseSetpointVar => "Lease/setpoint_var",
            Self::LeaseDurationMs => "Lease/duration_ms",
            Self::OutputW => "Telemetry/output_w",
            Self::OutputVar => "Telemetry/output_var",
            Self::SocPermille => "Telemetry/soc_permille",
            Self::LeaseW => "Telemetry/lease_w",
            Self::LeaseVar => "Telemetry/lease_var",
            Self::Lost => "Telemetry/lost",
            Self::Stream => "Telemetry/stream",
            Self::Sequence => "Telemetry/sequence",
            Self::HealthLeaseState => "Site Health/lease_state",
            Self::HealthSinceRenewal => "Site Health/since_renewal_ms",
            Self::HealthBacklog => "Site Health/backlog",
            Self::HealthOldestUnacked => "Site Health/oldest_unacked_ms",
            Self::HealthReplayRate => "Site Health/replay_per_s",
            Self::HealthThinning => "Site Health/thinning",
            Self::HealthPlcState => "Site Health/plc_state",
        }
    }

    /// The alias the NBIRTH gives it. `bdSeq` has none.
    pub fn alias(self) -> Option<u64> {
        Some(match self {
            Self::BdSeq => return None,
            Self::Rebirth => 1,
            Self::Ack => 2,
            Self::AckStream => 5,
            Self::BootNonce => 3,
            Self::LastLeaseSequence => 4,
            Self::LeaseIssuer => 10,
            Self::LeaseBootNonce => 11,
            Self::LeaseSequence => 12,
            Self::LeaseSetpointW => 13,
            Self::LeaseSetpointVar => 14,
            Self::LeaseDurationMs => 15,
            Self::OutputW => 20,
            Self::OutputVar => 21,
            Self::SocPermille => 22,
            Self::LeaseW => 23,
            Self::LeaseVar => 24,
            Self::Lost => 25,
            Self::Stream => 26,
            Self::Sequence => 27,
            Self::HealthLeaseState => 30,
            Self::HealthSinceRenewal => 31,
            Self::HealthBacklog => 32,
            Self::HealthOldestUnacked => 33,
            Self::HealthReplayRate => 34,
            Self::HealthThinning => 35,
            Self::HealthPlcState => 36,
        })
    }

    pub fn datatype(self) -> DataType {
        match self {
            Self::BdSeq => DataType::Int64,
            Self::Rebirth => DataType::Boolean,
            Self::LeaseIssuer
            | Self::SocPermille
            | Self::HealthLeaseState
            | Self::HealthPlcState => DataType::UInt16,
            Self::LastLeaseSequence
            | Self::LeaseSequence
            | Self::LeaseDurationMs
            | Self::HealthReplayRate
            | Self::HealthThinning => DataType::UInt32,
            Self::LeaseSetpointW
            | Self::LeaseSetpointVar
            | Self::OutputW
            | Self::OutputVar
            | Self::LeaseW
            | Self::LeaseVar => DataType::Int32,
            Self::Ack
            | Self::AckStream
            | Self::BootNonce
            | Self::LeaseBootNonce
            | Self::Lost
            | Self::Stream
            | Self::Sequence
            | Self::HealthSinceRenewal
            | Self::HealthBacklog
            | Self::HealthOldestUnacked => DataType::UInt64,
        }
    }

    /// Whether the host may write it in an NCMD.
    pub fn writable(self) -> bool {
        self == Self::Rebirth || Self::ACK.contains(&self) || Self::LEASE.contains(&self)
    }

    /// Which metric this is, by [`Metric::refers_to`].
    fn of(metric: &Metric) -> Option<Self> {
        Self::ALL.into_iter().find(|n| n.is(metric))
    }

    /// Whether `metric` is this one, by [`Metric::refers_to`].
    fn is(self, metric: &Metric) -> bool {
        metric.refers_to(self.as_str(), self.alias())
    }
}

/// A lease from the primary host: the same fields as the JSON-lines lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub issuer: u16,
    pub boot_nonce: u64,
    pub sequence: u32,
    pub setpoint_w: i32,
    pub setpoint_var: i32,
    pub duration_ms: u32,
}

/// One telemetry record on its way up: the JSON-lines link's `Telemetry`
/// message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Telemetry {
    pub stream: u64,
    pub sequence: u64,
    /// Recorded before the site's current birth: an outage's backlog, or
    /// a replay of a record that went out before. Sent with
    /// `is_historical`.
    pub historical: bool,
    pub lost: u64,
    pub sample: Sample,
}

fn int32(value: i32) -> Value {
    Value::Int(value as u32)
}

fn uint16(value: u16) -> Value {
    Value::Int(u32::from(value))
}

/// A metric declared in full: name, alias and datatype.
fn declared(name: Name, value: Option<Value>) -> Metric {
    Metric {
        name: Some(name.as_str().to_owned()),
        alias: name.alias(),
        datatype: Some(name.datatype() as u32),
        is_null: value.is_none(),
        value,
        ..Metric::default()
    }
}

pub(crate) fn bd_seq_metric(bd_seq: u8) -> Metric {
    declared(Name::BdSeq, Some(Value::Long(u64::from(bd_seq))))
}

/// Reads the `bdSeq` of an NBIRTH or an NDEATH, by name alone, whatever
/// alias it gives: the one reader that doesn't use [`Metric::refers_to`]
/// (see the module doc). For the hosts and the tests. None if it's missing,
/// null, in the wrong field or above 255.
pub fn read_bd_seq(payload: &Payload) -> Option<u8> {
    let metric = payload
        .metrics
        .iter()
        .find(|m| m.name.as_deref() == Some(Name::BdSeq.as_str()))?;
    match (metric.is_null, &metric.value) {
        (false, Some(Value::Long(v))) => u8::try_from(*v).ok(),
        _ => None,
    }
}

/// What an NBIRTH says about the site, beyond declaring its metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Birth {
    /// The nonce this run of the site drew at its start.
    pub boot_nonce: u64,
    /// The last lease sequence the site accepted, if it has accepted one.
    pub last_lease_sequence: Option<u32>,
    /// The highest sequence the host has acknowledged of `stream`, if it
    /// has.
    pub acked: Option<u64>,
    /// The stream the site's store holds: an acknowledgment must name it.
    pub stream: u64,
}

/// The NBIRTH: `bdSeq`, then every other metric with its alias and
/// datatype. The rebirth flag is false, `Telemetry/Ack` holds the last
/// sequence the host acknowledged and `Telemetry/ack_stream` the stream
/// the store holds, the `Site/` metrics hold the boot nonce
/// and the last lease sequence accepted (each null if there isn't one), and
/// the lease and telemetry metrics are null: the NDATA that follows carries
/// telemetry, and a lease is the host's to send.
pub fn birth(timestamp_ms: u64, bd_seq: u8, seq: u8, site: &Birth) -> Payload {
    let metrics = Name::ALL
        .into_iter()
        .map(|name| match name {
            Name::BdSeq => bd_seq_metric(bd_seq),
            Name::Rebirth => declared(name, Some(Value::Boolean(false))),
            Name::Ack => declared(name, site.acked.map(Value::Long)),
            Name::AckStream => declared(name, Some(Value::Long(site.stream))),
            Name::BootNonce => declared(name, Some(Value::Long(site.boot_nonce))),
            Name::LastLeaseSequence => declared(name, site.last_lease_sequence.map(Value::Int)),
            _ => declared(name, None),
        })
        .map(|mut metric| {
            metric.timestamp = Some(timestamp_ms);
            metric
        })
        .collect();
    Payload {
        timestamp: Some(timestamp_ms),
        metrics,
        seq: Some(u64::from(seq)),
    }
}

/// The NDEATH: the `bdSeq` of the NBIRTH it ends, and no sequence number. It
/// has no timestamp, since the same payload is registered as the will when
/// the connection opens and published by the broker whenever it ends.
pub fn death(bd_seq: u8) -> Payload {
    Payload {
        timestamp: None,
        metrics: vec![bd_seq_metric(bd_seq)],
        seq: None,
    }
}

/// One telemetry record's NDATA: its eight metrics by alias, each stamped
/// with the time the sample was taken and marked historical if it was
/// recorded before the current birth. The payload's own timestamp is when
/// it was sent.
pub fn data(timestamp_ms: u64, seq: u8, record: &Telemetry) -> Payload {
    let sample = &record.sample;
    let values = [
        Some(int32(sample.output_w)),
        Some(int32(sample.output_var)),
        Some(uint16(sample.soc_permille)),
        sample.lease_w.map(int32),
        sample.lease_var.map(int32),
        Some(Value::Long(record.lost)),
        Some(Value::Long(record.stream)),
        Some(Value::Long(record.sequence)),
    ];
    let metrics = Name::TELEMETRY
        .into_iter()
        .zip(values)
        .map(|(name, value)| Metric {
            alias: name.alias(),
            timestamp: Some(sample.time_ms),
            is_historical: record.historical,
            is_null: value.is_none(),
            value,
            ..Metric::default()
        })
        .collect();
    Payload {
        timestamp: Some(timestamp_ms),
        metrics,
        seq: Some(u64::from(seq)),
    }
}

/// A health NDATA: the seven `Site Health/` metrics by alias, stamped with
/// the time the figures were read. Never historical: health is about now.
pub fn health(timestamp_ms: u64, seq: u8, health: &Health) -> Payload {
    let values = [
        Some(uint16(health.lease.code())),
        health.since_renewal_ms.map(Value::Long),
        Some(Value::Long(health.backlog)),
        health.oldest_unacked_ms.map(Value::Long),
        Some(Value::Int(health.replay_per_s)),
        Some(Value::Int(health.thinning)),
        health.plc.map(|state| uint16(state.code())),
    ];
    let metrics = Name::HEALTH
        .into_iter()
        .zip(values)
        .map(|(name, value)| Metric {
            alias: name.alias(),
            timestamp: Some(health.time_ms),
            is_null: value.is_none(),
            value,
            ..Metric::default()
        })
        .collect();
    Payload {
        timestamp: Some(timestamp_ms),
        metrics,
        seq: Some(u64::from(seq)),
    }
}

/// What an NCMD asks for, in the order its metrics came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// A new NBIRTH.
    Rebirth,
    /// The host has stored every record of `stream` through `through`.
    Ack { stream: u64, through: u64 },
    /// A whole lease.
    Lease(Lease),
    /// Something the node won't act on.
    Refused(Refusal),
}

/// Why part of an NCMD was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A metric this node doesn't have, by name or alias.
    Unknown {
        name: Option<String>,
        alias: Option<u64>,
    },
    /// One of the node's metrics that the host can't write.
    NotWritable(Name),
    /// A writable metric with a datatype other than its own, a value in the
    /// wrong field, a null, or a value out of its datatype's range.
    BadValue(Name),
    /// Some of a lease's metrics without the rest.
    IncompleteLease { missing: Vec<Name> },
    /// A lease metric given twice in one NCMD.
    RepeatedLeaseMetric(Name),
    /// One of an acknowledgment's two metrics without the other.
    IncompleteAck { missing: Name },
    /// An acknowledgment's metric given twice in one NCMD.
    RepeatedAckMetric(Name),
    /// `Node Control/Rebirth` written false: nothing to do.
    RebirthFalse,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown { name, alias } => {
                write!(f, "no metric named {name:?} with alias {alias:?}")
            }
            Self::NotWritable(name) => write!(f, "{} can't be written", name.as_str()),
            Self::BadValue(name) => write!(f, "{} written with a bad value", name.as_str()),
            Self::IncompleteLease { missing } => {
                let missing: Vec<_> = missing.iter().map(|n| n.as_str()).collect();
                write!(f, "a lease without {}", missing.join(", "))
            }
            Self::RepeatedLeaseMetric(name) | Self::RepeatedAckMetric(name) => {
                write!(f, "{} given twice in one command", name.as_str())
            }
            Self::IncompleteAck { missing } => {
                write!(f, "an acknowledgment without {}", missing.as_str())
            }
            Self::RebirthFalse => f.write_str("Node Control/Rebirth written false"),
        }
    }
}

/// The value of a writable metric, checked against its datatype.
fn checked(name: Name, metric: &Metric) -> Option<u64> {
    if metric.is_null {
        return None;
    }
    if metric.datatype.is_some_and(|d| d != name.datatype() as u32) {
        return None;
    }
    match (name.datatype(), metric.value.as_ref()?) {
        (DataType::Boolean, Value::Boolean(b)) => Some(u64::from(*b)),
        (DataType::UInt16, Value::Int(v)) if *v <= u32::from(u16::MAX) => Some(u64::from(*v)),
        (DataType::UInt32 | DataType::Int32, Value::Int(v)) => Some(u64::from(*v)),
        (DataType::UInt64 | DataType::Int64, Value::Long(v)) => Some(*v),
        _ => None,
    }
}

/// Reads an NCMD's metrics. A lease counts only when all six of its metrics
/// come in this one NCMD, each once and each with a good value; otherwise
/// the whole lease is refused, never applied in part. An acknowledgment
/// counts the same way, only with both of its metrics. The rest is acted on
/// metric by metric. The lease and the acknowledgment, if any, each go
/// where their first metric was.
pub fn commands(payload: &Payload) -> Vec<Command> {
    let mut out = Vec::new();
    let mut lease: [Option<u64>; 6] = [None; 6];
    let mut lease_at = None;
    let mut lease_bad = None;
    let mut ack: [Option<u64>; 2] = [None; 2];
    let mut ack_at = None;
    let mut ack_bad = None;
    for (i, metric) in payload.metrics.iter().enumerate() {
        let Some(name) = Name::of(metric) else {
            out.push(Command::Refused(Refusal::Unknown {
                name: metric.name.clone(),
                alias: metric.alias,
            }));
            continue;
        };
        if !name.writable() {
            out.push(Command::Refused(Refusal::NotWritable(name)));
            continue;
        }
        let value = checked(name, metric);
        if let Some(slot) = Name::LEASE.iter().position(|&n| n == name) {
            lease_at.get_or_insert((out.len(), i));
            if lease[slot].is_some() {
                lease_bad.get_or_insert(Refusal::RepeatedLeaseMetric(name));
            }
            match value {
                Some(value) => lease[slot] = Some(value),
                None => {
                    lease_bad.get_or_insert(Refusal::BadValue(name));
                }
            }
            continue;
        }
        if let Some(slot) = Name::ACK.iter().position(|&n| n == name) {
            ack_at.get_or_insert((out.len(), i));
            if ack[slot].is_some() {
                ack_bad.get_or_insert(Refusal::RepeatedAckMetric(name));
            }
            match value {
                Some(value) => ack[slot] = Some(value),
                None => {
                    ack_bad.get_or_insert(Refusal::BadValue(name));
                }
            }
            continue;
        }
        out.push(match (name, value) {
            (Name::Rebirth, Some(1)) => Command::Rebirth,
            (Name::Rebirth, Some(_)) => Command::Refused(Refusal::RebirthFalse),
            _ => Command::Refused(Refusal::BadValue(name)),
        });
    }
    let mut placed = Vec::new();
    if let Some(at) = ack_at {
        let command = match (ack_bad, ack) {
            (Some(refusal), _) => Command::Refused(refusal),
            (None, [Some(through), Some(stream)]) => Command::Ack { stream, through },
            (None, [None, _]) => Command::Refused(Refusal::IncompleteAck { missing: Name::Ack }),
            (None, [_, None]) => Command::Refused(Refusal::IncompleteAck {
                missing: Name::AckStream,
            }),
        };
        placed.push((at, command));
    }
    if let Some(at) = lease_at {
        let command = match (lease_bad, lease) {
            (Some(refusal), _) => Command::Refused(refusal),
            (
                None,
                [
                    Some(issuer),
                    Some(boot_nonce),
                    Some(sequence),
                    Some(setpoint_w),
                    Some(setpoint_var),
                    Some(duration_ms),
                ],
            ) => Command::Lease(Lease {
                issuer: issuer as u16,
                boot_nonce,
                sequence: sequence as u32,
                setpoint_w: setpoint_w as u32 as i32,
                setpoint_var: setpoint_var as u32 as i32,
                duration_ms: duration_ms as u32,
            }),
            (None, _) => Command::Refused(Refusal::IncompleteLease {
                missing: Name::LEASE
                    .into_iter()
                    .zip(lease)
                    .filter(|(_, v)| v.is_none())
                    .map(|(n, _)| n)
                    .collect(),
            }),
        };
        placed.push((at, command));
    }
    // Each goes in where its first metric came, the later one first, so
    // putting it in doesn't move where the earlier one goes.
    placed.sort_by_key(|&(at, _)| std::cmp::Reverse(at));
    for ((at, _), command) in placed {
        out.insert(at, command);
    }
    out
}

/// The NCMD a host sends for a lease: its six metrics by name, without
/// datatypes, which an NCMD needn't carry since the NBIRTH declared them
/// (tck-id-payloads-metric-datatype-not-req), and the payload stamped with
/// when it was sent (tck-id-payloads-ncmd-timestamp). For the stand-in host
/// and the tests.
pub fn lease_command(timestamp_ms: u64, lease: &Lease) -> Payload {
    let values = [
        uint16(lease.issuer),
        Value::Long(lease.boot_nonce),
        Value::Int(lease.sequence),
        int32(lease.setpoint_w),
        int32(lease.setpoint_var),
        Value::Int(lease.duration_ms),
    ];
    Payload {
        timestamp: Some(timestamp_ms),
        metrics: Name::LEASE
            .into_iter()
            .zip(values)
            .map(|(name, value)| Metric {
                name: Some(name.as_str().to_owned()),
                value: Some(value),
                ..Metric::default()
            })
            .collect(),
        seq: None,
    }
}

/// The NCMD a host sends to acknowledge every record of `stream` through
/// `through`: `Telemetry/Ack` and `Telemetry/ack_stream` by name, stamped
/// as [`lease_command`] is. For the stand-in host and the tests.
pub fn ack_command(timestamp_ms: u64, stream: u64, through: u64) -> Payload {
    let by_name = |name: Name, value: u64| Metric {
        name: Some(name.as_str().to_owned()),
        value: Some(Value::Long(value)),
        ..Metric::default()
    };
    Payload {
        timestamp: Some(timestamp_ms),
        metrics: vec![
            by_name(Name::Ack, through),
            by_name(Name::AckStream, stream),
        ],
        seq: None,
    }
}

/// The NCMD a host sends to ask for a new NBIRTH: `Node Control/Rebirth`
/// written true, by name, stamped as [`lease_command`] is. For the stand-in
/// host and the tests.
pub fn rebirth_command(timestamp_ms: u64) -> Payload {
    Payload {
        timestamp: Some(timestamp_ms),
        metrics: vec![Metric {
            name: Some(Name::Rebirth.as_str().to_owned()),
            value: Some(Value::Boolean(true)),
            ..Metric::default()
        }],
        seq: None,
    }
}

/// Reads what an NBIRTH says about the site. For the stand-in host and the
/// tests. None if the boot nonce or the stream is missing or null, or any
/// of the four is malformed.
pub fn read_birth(payload: &Payload) -> Option<Birth> {
    let find = |name: Name| payload.metrics.iter().find(|m| name.is(m));
    // A metric that may be null: Some(None) when it is.
    let nullable = |name: Name| -> Option<Option<&Value>> {
        let metric = find(name)?;
        match (metric.is_null, &metric.value) {
            (true, None) => Some(None),
            (false, Some(value)) => Some(Some(value)),
            _ => None,
        }
    };
    let boot_nonce = match nullable(Name::BootNonce)? {
        Some(Value::Long(v)) => *v,
        _ => return None,
    };
    let last_lease_sequence = match nullable(Name::LastLeaseSequence)? {
        None => None,
        Some(Value::Int(v)) => Some(*v),
        Some(_) => return None,
    };
    let acked = match nullable(Name::Ack)? {
        None => None,
        Some(Value::Long(v)) => Some(*v),
        Some(_) => return None,
    };
    let stream = match nullable(Name::AckStream)? {
        Some(Value::Long(v)) => *v,
        _ => return None,
    };
    Some(Birth {
        boot_nonce,
        last_lease_sequence,
        acked,
        stream,
    })
}

/// Reads a telemetry record back from its NDATA. For the stand-in host and
/// the tests. None if any of the eight is missing or malformed, or if they
/// disagree on the sample's time or on `is_historical`: each metric speaks
/// for the same sample, and one that says otherwise leaves it unclear which
/// is meant.
pub fn read_data(payload: &Payload) -> Option<Telemetry> {
    let find = |name: Name| payload.metrics.iter().find(|m| name.is(m));
    let int = |name: Name| match find(name)?.value {
        Some(Value::Int(v)) => Some(v),
        _ => None,
    };
    let long = |name: Name| match find(name)?.value {
        Some(Value::Long(v)) => Some(v),
        _ => None,
    };
    let nullable = |name: Name| -> Option<Option<i32>> {
        let metric = find(name)?;
        match (metric.is_null, &metric.value) {
            (true, None) => Some(None),
            (false, Some(Value::Int(v))) => Some(Some(*v as i32)),
            _ => None,
        }
    };
    let output = find(Name::OutputW)?;
    for name in Name::TELEMETRY {
        let metric = find(name)?;
        if metric.is_historical != output.is_historical || metric.timestamp != output.timestamp {
            return None;
        }
    }
    Some(Telemetry {
        stream: long(Name::Stream)?,
        sequence: long(Name::Sequence)?,
        historical: output.is_historical,
        lost: long(Name::Lost)?,
        sample: Sample {
            time_ms: output.timestamp?,
            output_w: int(Name::OutputW)? as i32,
            output_var: int(Name::OutputVar)? as i32,
            soc_permille: u16::try_from(int(Name::SocPermille)?).ok()?,
            lease_w: nullable(Name::LeaseW)?,
            lease_var: nullable(Name::LeaseVar)?,
        },
    })
}

/// Reads a health report back from its NDATA. For the stand-in host and
/// the tests. None if any of the seven is missing or malformed, if they
/// disagree on the time, if any is marked historical, or if the lease
/// state's or the PLC state's code is unknown.
pub fn read_health(payload: &Payload) -> Option<Health> {
    let find = |name: Name| payload.metrics.iter().find(|m| name.is(m));
    let int = |name: Name| match find(name)? {
        m if m.is_null => None,
        m => match m.value {
            Some(Value::Int(v)) => Some(v),
            _ => None,
        },
    };
    let long = |name: Name| match find(name)? {
        m if m.is_null => None,
        m => match m.value {
            Some(Value::Long(v)) => Some(v),
            _ => None,
        },
    };
    let nullable = |name: Name| -> Option<Option<u64>> {
        let metric = find(name)?;
        match (metric.is_null, &metric.value) {
            (true, None) => Some(None),
            (false, Some(Value::Long(v))) => Some(Some(*v)),
            _ => None,
        }
    };
    let plc = match find(Name::HealthPlcState)? {
        m if m.is_null => match m.value {
            None => None,
            Some(_) => return None,
        },
        m => match m.value {
            Some(Value::Int(code)) => Some(PlcState::from_code(u16::try_from(code).ok()?)?),
            _ => return None,
        },
    };
    let first = find(Name::HealthLeaseState)?;
    for name in Name::HEALTH {
        let metric = find(name)?;
        if metric.is_historical || metric.timestamp != first.timestamp {
            return None;
        }
    }
    Some(Health {
        time_ms: first.timestamp?,
        lease: LeaseState::from_code(u16::try_from(int(Name::HealthLeaseState)?).ok()?)?,
        since_renewal_ms: nullable(Name::HealthSinceRenewal)?,
        backlog: long(Name::HealthBacklog)?,
        oldest_unacked_ms: nullable(Name::HealthOldestUnacked)?,
        replay_per_s: int(Name::HealthReplayRate)?,
        thinning: int(Name::HealthThinning)?,
        plc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When the host sent a command.
    const SENT_MS: u64 = 1_764_500_001_000;

    const LEASE: Lease = Lease {
        issuer: 7,
        boot_nonce: 0xDEAD_BEEF_0000_0001,
        sequence: 42,
        setpoint_w: -3000,
        setpoint_var: 1500,
        duration_ms: 6000,
    };

    fn record(historical: bool, lease: bool) -> Telemetry {
        Telemetry {
            stream: 9,
            sequence: 1234,
            historical,
            lost: 3,
            sample: Sample {
                time_ms: 1_764_500_000_000,
                output_w: -2500,
                output_var: 700,
                soc_permille: 512,
                lease_w: lease.then_some(-3000),
                lease_var: lease.then_some(1500),
            },
        }
    }

    fn by_name(name: &str, value: Value) -> Metric {
        Metric {
            name: Some(name.into()),
            value: Some(value),
            ..Metric::default()
        }
    }

    #[test]
    fn every_metric_has_its_own_name_and_alias() {
        for a in Name::ALL {
            let named = Metric {
                name: Some(a.as_str().into()),
                ..Metric::default()
            };
            assert_eq!(Name::of(&named), Some(a));
            if let Some(alias) = a.alias() {
                let aliased = Metric {
                    alias: Some(alias),
                    ..Metric::default()
                };
                assert_eq!(Name::of(&aliased), Some(a));
            }
            for b in Name::ALL {
                if a != b {
                    assert_ne!(a.as_str(), b.as_str());
                    assert!(a.alias().is_none() || a.alias() != b.alias());
                }
            }
        }
        assert_eq!(Name::BdSeq.alias(), None);
    }

    #[test]
    fn the_datatypes_are_sparkplugs_numbers() {
        let numbers = [
            (DataType::Int32, 3),
            (DataType::Int64, 4),
            (DataType::UInt16, 6),
            (DataType::UInt32, 7),
            (DataType::UInt64, 8),
            (DataType::Boolean, 11),
            (DataType::String, 12),
        ];
        for (datatype, number) in numbers {
            assert_eq!(datatype as u32, number);
        }
    }

    #[test]
    fn only_the_rebirth_the_ack_and_the_lease_are_writable() {
        let writable: Vec<_> = Name::ALL.into_iter().filter(|n| n.writable()).collect();
        let mut expected = vec![Name::Rebirth, Name::Ack, Name::AckStream];
        expected.extend(Name::LEASE);
        assert_eq!(writable, expected);
    }

    const SITE: Birth = Birth {
        boot_nonce: u64::MAX - 5,
        last_lease_sequence: Some(4_000_000_000),
        acked: Some(77),
        stream: u64::MAX - 9,
    };

    #[test]
    fn the_birth_declares_every_metric_with_its_alias_and_datatype() {
        let birth = birth(1000, 4, 0, &SITE);
        assert_eq!((birth.timestamp, birth.seq), (Some(1000), Some(0)));
        assert_eq!(birth.metrics.len(), Name::ALL.len());
        for (metric, name) in birth.metrics.iter().zip(Name::ALL) {
            assert_eq!(metric.name.as_deref(), Some(name.as_str()));
            assert_eq!(metric.alias, name.alias());
            assert_eq!(metric.datatype, Some(name.datatype() as u32));
            assert_eq!(metric.timestamp, Some(1000));
            assert!(!metric.is_historical);
        }
        let value = |n: usize| (&birth.metrics[n].value, birth.metrics[n].is_null);
        assert_eq!(value(0), (&Some(Value::Long(4)), false));
        assert_eq!(value(1), (&Some(Value::Boolean(false)), false));
        assert_eq!(value(2), (&Some(Value::Long(77)), false));
        assert_eq!(value(3), (&Some(Value::Long(u64::MAX - 9)), false));
        assert_eq!(value(4), (&Some(Value::Long(u64::MAX - 5)), false));
        assert_eq!(value(5), (&Some(Value::Int(4_000_000_000)), false));
        for n in 6..Name::ALL.len() {
            assert_eq!(value(n), (&None, true), "{:?}", Name::ALL[n]);
        }
    }

    #[test]
    fn a_birth_before_any_ack_or_lease_has_those_two_null() {
        let first = Birth {
            boot_nonce: 1,
            last_lease_sequence: None,
            acked: None,
            stream: 2,
        };
        let birth = birth(1000, 0, 0, &first);
        let value = |n: usize| (&birth.metrics[n].value, birth.metrics[n].is_null);
        assert_eq!(value(2), (&None, true), "Telemetry/Ack");
        assert_eq!(
            value(3),
            (&Some(Value::Long(2)), false),
            "Telemetry/ack_stream"
        );
        assert_eq!(value(4), (&Some(Value::Long(1)), false), "Site/boot_nonce");
        assert_eq!(value(5), (&None, true), "Site/last_lease_sequence");
    }

    #[test]
    fn a_host_reads_the_birth_back() {
        assert_eq!(read_birth(&birth(1000, 4, 0, &SITE)), Some(SITE));
        let first = Birth {
            boot_nonce: 0,
            last_lease_sequence: None,
            acked: None,
            stream: 0,
        };
        assert_eq!(read_birth(&birth(1000, 4, 0, &first)), Some(first));
        // Through the wire format too.
        let bytes = birth(1000, 4, 0, &SITE).encode();
        assert_eq!(read_birth(&Payload::decode(&bytes).unwrap()), Some(SITE));
    }

    #[test]
    fn a_birth_without_a_usable_boot_nonce_or_stream_cant_be_read() {
        let spoil = |n: usize, f: &dyn Fn(&mut Metric)| {
            let mut payload = birth(1000, 4, 0, &SITE);
            f(&mut payload.metrics[n]);
            read_birth(&payload)
        };
        // The boot nonce or the stream null, missing, in the wrong field, or
        // null with a value.
        for n in [3, 4] {
            assert_eq!(
                spoil(n, &|m| {
                    m.value = None;
                    m.is_null = true;
                }),
                None
            );
            assert_eq!(spoil(n, &|m| m.name = Some("Site/nonce".into())), None);
            assert_eq!(spoil(n, &|m| m.value = Some(Value::Int(5))), None);
            assert_eq!(spoil(n, &|m| m.is_null = true), None);
        }
        // The other two in the wrong field, or with neither a value nor null.
        assert_eq!(spoil(5, &|m| m.value = Some(Value::Long(5))), None);
        assert_eq!(spoil(2, &|m| m.value = Some(Value::Int(5))), None);
        assert_eq!(spoil(5, &|m| m.value = None), None);
    }

    #[test]
    fn an_ack_command_reads_as_an_ack_of_its_stream() {
        let bytes = ack_command(SENT_MS, u64::MAX, 12_345_678_901).encode();
        let payload = Payload::decode(&bytes).unwrap();
        assert_eq!(
            commands(&payload),
            [Command::Ack {
                stream: u64::MAX,
                through: 12_345_678_901
            }]
        );
        assert_eq!(payload.metrics[0].name.as_deref(), Some("Telemetry/Ack"));
        assert_eq!(
            payload.metrics[1].name.as_deref(),
            Some("Telemetry/ack_stream")
        );
    }

    #[test]
    fn an_ack_counts_only_with_both_its_metrics_each_once_and_good() {
        let ack = |metrics: Vec<Metric>| {
            commands(&Payload {
                metrics,
                ..Payload::default()
            })
        };
        let by_name = |name: Name, value: Value| Metric {
            name: Some(name.as_str().into()),
            value: Some(value),
            ..Metric::default()
        };
        let through = || by_name(Name::Ack, Value::Long(9));
        let stream = || by_name(Name::AckStream, Value::Long(3));
        // Either way round, by name or by alias.
        let both = [Command::Ack {
            stream: 3,
            through: 9,
        }];
        assert_eq!(ack(vec![through(), stream()]), both);
        assert_eq!(ack(vec![stream(), through()]), both);
        let by_alias = |name: Name, value: u64| Metric {
            alias: name.alias(),
            value: Some(Value::Long(value)),
            ..Metric::default()
        };
        assert_eq!(
            ack(vec![by_alias(Name::AckStream, 3), by_alias(Name::Ack, 9)]),
            both
        );
        // One without the other.
        assert_eq!(
            ack(vec![through()]),
            [Command::Refused(Refusal::IncompleteAck {
                missing: Name::AckStream
            })]
        );
        assert_eq!(
            ack(vec![stream()]),
            [Command::Refused(Refusal::IncompleteAck {
                missing: Name::Ack
            })]
        );
        // Either given twice, even with the same value.
        assert_eq!(
            ack(vec![through(), stream(), stream()]),
            [Command::Refused(Refusal::RepeatedAckMetric(
                Name::AckStream
            ))]
        );
        assert_eq!(
            ack(vec![through(), through(), stream()]),
            [Command::Refused(Refusal::RepeatedAckMetric(Name::Ack))]
        );
        // A bad value in either.
        assert_eq!(
            ack(vec![through(), by_name(Name::AckStream, Value::Int(3))]),
            [Command::Refused(Refusal::BadValue(Name::AckStream))]
        );
        assert_eq!(
            ack(vec![by_name(Name::Ack, Value::Boolean(true)), stream()]),
            [Command::Refused(Refusal::BadValue(Name::Ack))]
        );
    }

    #[test]
    fn a_rebirth_command_reads_as_a_rebirth() {
        let bytes = rebirth_command(SENT_MS).encode();
        let payload = Payload::decode(&bytes).unwrap();
        assert_eq!(commands(&payload), [Command::Rebirth]);
        assert_eq!(
            payload.metrics[0].name.as_deref(),
            Some("Node Control/Rebirth")
        );
    }

    #[test]
    fn a_hosts_commands_carry_when_they_were_sent_and_no_datatypes() {
        for payload in [
            lease_command(SENT_MS, &LEASE),
            ack_command(SENT_MS, 2, 1),
            rebirth_command(SENT_MS),
        ] {
            let payload = Payload::decode(&payload.encode()).unwrap();
            assert_eq!(payload.timestamp, Some(SENT_MS));
            assert!(payload.metrics.iter().all(|m| m.datatype.is_none()));
            assert!(payload.metrics.iter().all(|m| m.name.is_some()));
        }
    }

    #[test]
    fn the_site_metrics_cant_be_written() {
        for name in [Name::BootNonce, Name::LastLeaseSequence] {
            let payload = Payload {
                metrics: vec![Metric {
                    name: Some(name.as_str().into()),
                    value: Some(Value::Long(1)),
                    ..Metric::default()
                }],
                ..Payload::default()
            };
            assert_eq!(
                commands(&payload),
                [Command::Refused(Refusal::NotWritable(name))]
            );
        }
    }

    #[test]
    fn the_death_is_the_bdseq_alone_without_seq_or_timestamp() {
        let death = death(200);
        assert_eq!((death.timestamp, death.seq), (None, None));
        assert_eq!(death.metrics, [bd_seq_metric(200)]);
        assert_eq!(death.metrics[0].name.as_deref(), Some("bdSeq"));
        assert_eq!(death.metrics[0].alias, None);
        assert_eq!(death.metrics[0].datatype, Some(4));
    }

    #[test]
    fn a_host_reads_the_bdseq_of_a_birth_or_a_death() {
        let site = Birth {
            boot_nonce: 1,
            last_lease_sequence: None,
            acked: None,
            stream: 1,
        };
        for bd_seq in [0, 1, 254, 255] {
            assert_eq!(read_bd_seq(&death(bd_seq)), Some(bd_seq));
            assert_eq!(read_bd_seq(&birth(5, bd_seq, 0, &site)), Some(bd_seq));
        }
        let spoiled = [
            Payload::default(),
            Payload {
                metrics: vec![by_name("bdSeq", Value::Long(256))],
                ..Payload::default()
            },
            Payload {
                metrics: vec![by_name("bdSeq", Value::Int(3))],
                ..Payload::default()
            },
            Payload {
                metrics: vec![Metric {
                    name: Some("bdSeq".into()),
                    is_null: true,
                    ..Metric::default()
                }],
                ..Payload::default()
            },
            Payload {
                metrics: vec![Metric {
                    alias: Some(0),
                    value: Some(Value::Long(3)),
                    ..Metric::default()
                }],
                ..Payload::default()
            },
        ];
        for payload in spoiled {
            assert_eq!(read_bd_seq(&payload), None, "{payload:?}");
        }
    }

    #[test]
    fn a_bdseq_is_read_by_its_name_whatever_alias_it_gives() {
        for alias in [0, 1, 7] {
            let payload = Payload {
                metrics: vec![Metric {
                    alias: Some(alias),
                    ..by_name("bdSeq", Value::Long(3))
                }],
                ..Payload::default()
            };
            assert_eq!(read_bd_seq(&payload), Some(3), "alias {alias}");
        }
    }

    #[test]
    fn a_records_data_goes_by_alias_with_the_samples_time() {
        let data = data(2000, 17, &record(false, true));
        assert_eq!((data.timestamp, data.seq), (Some(2000), Some(17)));
        let expected = [
            (20, Some(Value::Int(-2500i32 as u32))),
            (21, Some(Value::Int(700))),
            (22, Some(Value::Int(512))),
            (23, Some(Value::Int(-3000i32 as u32))),
            (24, Some(Value::Int(1500))),
            (25, Some(Value::Long(3))),
            (26, Some(Value::Long(9))),
            (27, Some(Value::Long(1234))),
        ];
        assert_eq!(data.metrics.len(), expected.len());
        for (metric, (alias, value)) in data.metrics.iter().zip(expected) {
            assert_eq!(metric.alias, Some(alias));
            assert_eq!(metric.name, None);
            assert_eq!(metric.datatype, None);
            assert_eq!(metric.timestamp, Some(1_764_500_000_000));
            assert!(!metric.is_historical && !metric.is_null);
            assert_eq!(metric.value, value);
        }
    }

    #[test]
    fn a_replayed_record_is_historical_and_a_missing_lease_is_null() {
        let data = data(2000, 0, &record(true, false));
        assert!(data.metrics.iter().all(|m| m.is_historical));
        for metric in &data.metrics[3..5] {
            assert!(metric.is_null);
            assert_eq!(metric.value, None);
        }
        assert_eq!(data.metrics.iter().filter(|m| m.is_null).count(), 2);
    }

    #[test]
    fn a_record_reads_back_from_its_data() {
        for historical in [false, true] {
            for lease in [false, true] {
                let record = record(historical, lease);
                let bytes = data(5, 1, &record).encode();
                let payload = Payload::decode(&bytes).unwrap();
                assert_eq!(read_data(&payload), Some(record));
            }
        }
    }

    #[test]
    fn a_record_whose_metrics_disagree_on_the_time_or_history_is_not_read() {
        for historical in [false, true] {
            let good = data(5, 1, &record(historical, true));
            for i in 0..good.metrics.len() {
                let mut flag = good.clone();
                flag.metrics[i].is_historical = !historical;
                assert_eq!(read_data(&flag), None, "metric {i}'s is_historical");
                let mut later = good.clone();
                later.metrics[i].timestamp = later.metrics[i].timestamp.map(|t| t + 1);
                assert_eq!(read_data(&later), None, "metric {i}'s time");
                let mut none = good.clone();
                none.metrics[i].timestamp = None;
                assert_eq!(read_data(&none), None, "metric {i} without a time");
            }
        }
    }

    #[test]
    fn a_record_reads_back_by_name_and_by_name_with_its_alias_too() {
        let record = record(false, true);
        let by_alias = data(5, 1, &record);
        for keep_alias in [false, true] {
            let mut payload = by_alias.clone();
            for (metric, name) in payload.metrics.iter_mut().zip(Name::TELEMETRY) {
                metric.name = Some(name.as_str().into());
                if !keep_alias {
                    metric.alias = None;
                }
            }
            assert_eq!(read_data(&payload), Some(record), "{payload:?}");
        }
    }

    #[test]
    fn a_metric_whose_name_and_alias_disagree_is_neither_in_a_record() {
        let record = record(false, true);
        // Named output_var, with output_w's alias, ahead of the rest: by
        // alias it would pass for output_w, and by name for output_var.
        let mut payload = data(5, 1, &record);
        payload.metrics[1].name = Some(Name::OutputVar.as_str().into());
        payload.metrics[1].alias = Name::OutputW.alias();
        payload.metrics[1].value = Some(Value::Int(99));
        payload.metrics.swap(0, 1);
        assert_eq!(read_data(&payload), None, "{payload:?}");
        // The same metric with its own alias is read.
        payload.metrics[0].alias = Name::OutputVar.alias();
        let mut expected = record;
        expected.sample.output_var = 99;
        assert_eq!(read_data(&payload), Some(expected));
    }

    #[test]
    fn a_metric_whose_name_and_alias_disagree_is_neither_in_a_birth() {
        let site = Birth {
            boot_nonce: 77,
            last_lease_sequence: Some(5),
            acked: Some(9),
            stream: 3,
        };
        let mut payload = birth(5, 0, 0, &site);
        assert_eq!(read_birth(&payload), Some(site));
        let nonce = payload
            .metrics
            .iter_mut()
            .find(|m| m.name.as_deref() == Some(Name::BootNonce.as_str()))
            .unwrap();
        nonce.alias = Name::Ack.alias();
        assert_eq!(read_birth(&payload), None);
    }

    #[test]
    fn a_command_whose_name_and_alias_disagree_is_neither() {
        let payload = Payload {
            metrics: vec![
                Metric {
                    name: Some(Name::Ack.as_str().into()),
                    alias: Name::Rebirth.alias(),
                    value: Some(Value::Long(8)),
                    ..Metric::default()
                },
                Metric {
                    name: Some(Name::Rebirth.as_str().into()),
                    alias: Name::Rebirth.alias(),
                    value: Some(Value::Boolean(true)),
                    ..Metric::default()
                },
            ],
            ..Payload::default()
        };
        assert_eq!(
            commands(&payload),
            [
                Command::Refused(Refusal::Unknown {
                    name: Some(Name::Ack.as_str().into()),
                    alias: Name::Rebirth.alias(),
                }),
                Command::Rebirth,
            ]
        );
    }

    #[test]
    fn a_whole_lease_in_one_command_is_a_lease() {
        assert_eq!(
            commands(&lease_command(SENT_MS, &LEASE)),
            [Command::Lease(LEASE)]
        );
        let extremes = Lease {
            issuer: u16::MAX,
            boot_nonce: u64::MAX,
            sequence: u32::MAX,
            setpoint_w: i32::MIN,
            setpoint_var: i32::MAX,
            duration_ms: u32::MAX,
        };
        assert_eq!(
            commands(&lease_command(SENT_MS, &extremes)),
            [Command::Lease(extremes)]
        );
    }

    #[test]
    fn a_lease_may_come_by_alias_in_any_order_without_datatypes() {
        let mut payload = lease_command(SENT_MS, &LEASE);
        payload.metrics.reverse();
        for metric in &mut payload.metrics {
            let name = Name::of(metric).unwrap();
            metric.name = None;
            metric.alias = name.alias();
            metric.datatype = None;
        }
        assert_eq!(commands(&payload), [Command::Lease(LEASE)]);
    }

    #[test]
    fn part_of_a_lease_is_never_applied() {
        for drop in 0..6 {
            let mut payload = lease_command(SENT_MS, &LEASE);
            payload.metrics.remove(drop);
            assert_eq!(
                commands(&payload),
                [Command::Refused(Refusal::IncompleteLease {
                    missing: vec![Name::LEASE[drop]]
                })]
            );
        }
        let only = Payload {
            metrics: vec![lease_command(SENT_MS, &LEASE).metrics[3].clone()],
            ..Payload::default()
        };
        let [Command::Refused(Refusal::IncompleteLease { missing })] = &commands(&only)[..] else {
            panic!("expected an incomplete lease");
        };
        assert_eq!(missing.len(), 5);
    }

    #[test]
    fn a_lease_with_one_bad_metric_is_refused_whole() {
        type Spoil = fn(&mut Metric);
        let spoil: [(usize, Spoil); 7] = [
            (0, |m| m.value = Some(Value::Int(70_000))), // past u16
            (1, |m| m.value = Some(Value::Int(1))),      // the wrong field
            (2, |m| m.datatype = Some(DataType::Int32 as u32)),
            (3, |m| {
                m.value = None;
                m.is_null = true;
            }),
            (4, |m| m.value = Some(Value::String("1500".into()))),
            (5, |m| m.value = None),
            (5, |m| m.alias = Some(99)), // name and alias disagree
        ];
        for (n, spoil) in spoil {
            let mut payload = lease_command(SENT_MS, &LEASE);
            spoil(&mut payload.metrics[n]);
            let result = commands(&payload);
            assert!(!result.is_empty());
            assert!(
                result.iter().all(|c| matches!(c, Command::Refused(_))),
                "metric {n}: {result:?}"
            );
        }
    }

    #[test]
    fn a_lease_metric_given_twice_is_refused() {
        let mut payload = lease_command(SENT_MS, &LEASE);
        let again = payload.metrics[2].clone();
        payload.metrics.push(again);
        assert_eq!(
            commands(&payload),
            [Command::Refused(Refusal::RepeatedLeaseMetric(
                Name::LeaseSequence
            ))]
        );
    }

    #[test]
    fn rebirth_and_ack_are_read_beside_a_lease_in_order() {
        // The ack's two metrics either side of the lease's six: the ack
        // goes where its first metric was, before the lease.
        let mut payload = Payload {
            metrics: vec![by_name("Telemetry/Ack", Value::Long(55))],
            ..Payload::default()
        };
        payload
            .metrics
            .extend(lease_command(SENT_MS, &LEASE).metrics);
        payload
            .metrics
            .push(by_name("Telemetry/ack_stream", Value::Long(4)));
        payload
            .metrics
            .push(by_name("Node Control/Rebirth", Value::Boolean(true)));
        let ack = Command::Ack {
            stream: 4,
            through: 55,
        };
        assert_eq!(
            commands(&payload),
            [ack.clone(), Command::Lease(LEASE), Command::Rebirth]
        );
        // And the other way round: the lease's first metric before the
        // ack's, with a rebirth between.
        let mut payload = lease_command(SENT_MS, &LEASE);
        payload
            .metrics
            .insert(1, by_name("Telemetry/ack_stream", Value::Long(4)));
        payload
            .metrics
            .insert(2, by_name("Node Control/Rebirth", Value::Boolean(true)));
        payload
            .metrics
            .push(by_name("Telemetry/Ack", Value::Long(55)));
        assert_eq!(
            commands(&payload),
            [Command::Lease(LEASE), ack, Command::Rebirth]
        );
    }

    #[test]
    fn writes_the_node_wont_act_on_are_refused_one_by_one() {
        let payload = Payload {
            metrics: vec![
                by_name("Node Control/Rebirth", Value::Boolean(false)),
                by_name("Node Control/Rebirth", Value::Long(1)),
                by_name("Telemetry/Ack", Value::Int(5)),
                by_name("Telemetry/output_w", Value::Int(5)),
                by_name("bdSeq", Value::Long(5)),
                by_name("Node Control/Reboot", Value::Boolean(true)),
                Metric {
                    alias: Some(9),
                    ..Metric::default()
                },
                Metric::default(),
            ],
            ..Payload::default()
        };
        use Refusal::*;
        assert_eq!(
            commands(&payload),
            [
                Command::Refused(RebirthFalse),
                Command::Refused(BadValue(Name::Rebirth)),
                Command::Refused(BadValue(Name::Ack)),
                Command::Refused(NotWritable(Name::OutputW)),
                Command::Refused(NotWritable(Name::BdSeq)),
                Command::Refused(Unknown {
                    name: Some("Node Control/Reboot".into()),
                    alias: None
                }),
                Command::Refused(Unknown {
                    name: None,
                    alias: Some(9)
                }),
                Command::Refused(Unknown {
                    name: None,
                    alias: None
                }),
            ]
        );
    }

    #[test]
    fn refusals_say_why() {
        let missing = Refusal::IncompleteLease {
            missing: vec![Name::LeaseSequence, Name::LeaseDurationMs],
        };
        assert_eq!(
            missing.to_string(),
            "a lease without Lease/sequence, Lease/duration_ms"
        );
        assert_eq!(
            Refusal::NotWritable(Name::OutputW).to_string(),
            "Telemetry/output_w can't be written"
        );
        assert_eq!(
            Refusal::IncompleteAck {
                missing: Name::AckStream
            }
            .to_string(),
            "an acknowledgment without Telemetry/ack_stream"
        );
    }

    const HEALTH: Health = Health {
        time_ms: 1_764_500_002_000,
        lease: LeaseState::Lapsed,
        since_renewal_ms: Some(12_500),
        backlog: 4321,
        oldest_unacked_ms: Some(98_765),
        replay_per_s: 50,
        thinning: 4,
        plc: Some(PlcState::Running),
    };

    #[test]
    fn health_goes_by_alias_and_reads_back() {
        let payload = health(SENT_MS, 9, &HEALTH);
        assert_eq!((payload.timestamp, payload.seq), (Some(SENT_MS), Some(9)));
        assert_eq!(payload.metrics.len(), Name::HEALTH.len());
        for (metric, name) in payload.metrics.iter().zip(Name::HEALTH) {
            assert_eq!(metric.name, None);
            assert_eq!(metric.alias, name.alias());
            assert_eq!(metric.timestamp, Some(HEALTH.time_ms));
            assert!(!metric.is_historical);
        }
        assert_eq!(read_health(&payload), Some(HEALTH));
        let bytes = payload.encode();
        assert_eq!(read_health(&Payload::decode(&bytes).unwrap()), Some(HEALTH));
        // Not a telemetry record, and a record isn't health.
        assert_eq!(read_data(&payload), None);
        assert_eq!(read_health(&data(SENT_MS, 9, &record(false, true))), None);
    }

    #[test]
    fn health_before_any_lease_or_backlog_has_those_null() {
        let quiet = Health {
            lease: LeaseState::NeverHeld,
            since_renewal_ms: None,
            oldest_unacked_ms: None,
            backlog: 0,
            plc: None,
            ..HEALTH
        };
        let payload = health(SENT_MS, 0, &quiet);
        assert!(payload.metrics[1].is_null && payload.metrics[1].value.is_none());
        assert!(payload.metrics[3].is_null && payload.metrics[3].value.is_none());
        assert!(payload.metrics[6].is_null && payload.metrics[6].value.is_none());
        assert_eq!(read_health(&payload), Some(quiet));
    }

    #[test]
    fn health_that_disagrees_with_itself_cant_be_read() {
        let spoil = |n: usize, f: &dyn Fn(&mut Metric)| {
            let mut payload = health(SENT_MS, 0, &HEALTH);
            f(&mut payload.metrics[n]);
            read_health(&payload)
        };
        for n in 0..Name::HEALTH.len() {
            assert_eq!(spoil(n, &|m| m.is_historical = true), None, "{n}");
            assert_eq!(spoil(n, &|m| m.timestamp = Some(1)), None, "{n}");
            assert_eq!(spoil(n, &|m| m.alias = Some(99)), None, "{n}");
            assert_eq!(spoil(n, &|m| m.value = None), None, "{n}");
        }
        // An unknown lease state, or a count in the wrong field.
        assert_eq!(spoil(0, &|m| m.value = Some(Value::Int(3))), None);
        assert_eq!(spoil(2, &|m| m.value = Some(Value::Int(3))), None);
        assert_eq!(spoil(4, &|m| m.value = Some(Value::Long(3))), None);
        // An unknown PLC state, or one both null and holding a value.
        assert_eq!(spoil(6, &|m| m.value = Some(Value::Int(4))), None);
        assert_eq!(spoil(6, &|m| m.value = Some(Value::Long(2))), None);
        assert_eq!(spoil(6, &|m| m.is_null = true), None);
        // A required figure null.
        assert_eq!(spoil(2, &|m| m.is_null = true), None);
    }

    #[test]
    fn health_metrics_are_declared_null_in_the_birth_and_not_writable() {
        let birth = birth(1000, 4, 0, &SITE);
        for name in Name::HEALTH {
            let metric = birth
                .metrics
                .iter()
                .find(|m| m.name.as_deref() == Some(name.as_str()))
                .unwrap();
            assert!(metric.is_null && metric.value.is_none());
            assert!(!name.writable());
        }
    }
}
