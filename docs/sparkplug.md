# Sparkplug B

How the site talks to its primary host over Sparkplug B: the topics, birth and death, the session rules, and the lease and acknowledgment metrics. The gateway runs this by default; `--uplink json` asks for the project's own JSON-lines link instead (the README's [gateway section](../README.md#the-gateway)).

The rules come from the Eclipse Sparkplug 3.0.0 specification, cited in [references.md](references.md). Where a rule is tied to one of the specification's conformance points, its ID is given beside it (`tck-id-...`), so it can be checked against the specification's text. Rules without an ID are meant to be the specification's too, but haven't been matched to a conformance point's ID yet, and are worth checking against it. The metrics, and what a lease and an acknowledgment mean, are the project's own design, built on Sparkplug's metrics and commands: nothing in the specification says what a lease is.

The code is in `crates/sparkplug` (`governor_sparkplug`, no I/O), `crates/gateway/src/sparkplug.rs` (the site's I/O), `sim/upstream/src/sparkplug.rs` (the stand-in host's I/O) and `crates/input/src/sparkplug.rs` (the decoder adapter's node, [below](#the-decoder-adapters-node)), over MQTT 3.1.1 from `crates/mqtt`.

## Topics

Each site is one edge node, with no devices under it. Its messages go under `spBv1.0/<group>/<type>/<edge node>`:

| Type | From | What it carries | QoS | Retained |
| --- | --- | --- | --- | --- |
| NBIRTH | the site | every metric, declared with its name, alias and datatype | 0 (tck-id-payloads-nbirth-qos, tck-id-message-flow-edge-node-birth-publish-nbirth-qos) | no (tck-id-payloads-nbirth-retain) |
| NDATA | the site | one telemetry record, or one health report, by alias | 0 (tck-id-payloads-ndata-qos) | no (tck-id-payloads-ndata-retain) |
| NDEATH | the site, or the broker as its will | `bdSeq` alone | 1 (tck-id-message-flow-edge-node-birth-publish-will-message-qos) | no |
| NCMD | the host | a lease, an acknowledgment, or a rebirth request, with the time it was sent as the payload's timestamp (tck-id-payloads-ncmd-timestamp) | 0 (tck-id-payloads-ncmd-qos) | no |

The site subscribes to its NCMD topic at QoS 1 (tck-id-message-flow-edge-node-ncmd-subscribe), so it gets each command at the QoS the host published it at. At QoS 0 a command can be lost, so the host asks a node that stays unborn for a rebirth again, at most once every 5 s ([the session rules](#the-session-rules)); a lost lease is followed by the next renewal, and a lost acknowledgment by the next one, after the next record.

The group is `bench` and the edge node the site's name (`bench-1`) unless `--group` and `--site` say otherwise. An ID can't be empty or hold `/`, `+` or `#` (`crates/sparkplug/src/topic.rs`).

The primary host announces itself on `spBv1.0/STATE/<host id>` with a JSON payload, `{"online": true, "timestamp": 1764500000000}`, the timestamp in milliseconds since the Unix epoch (`crates/sparkplug/src/state.rs`). It publishes it retained, at QoS 1, online once it has subscribed, to its group's nodes and to its own STATE topic (tck-id-payloads-state-subscribe), and offline as its MQTT will, both with the same timestamp, so a site that subscribes learns the host's last word at once, and never takes the will for older than the online STATE it follows. If it's ever delivered an offline STATE in its own name while connected, a will left over from an earlier connection, say, it publishes online again at once, with the same timestamp as its will (tck-id-message-flow-hid-sparkplug-state-message-delivered). The site waits for the host named by `--primary-host` (`host` by default).

`session.rs` checks the QoS and retain flag of everything the site publishes (`every_nbirth_and_ndata_goes_at_qos_0_and_not_retained`, `every_ndeath_the_node_publishes_goes_at_qos_1_and_not_retained`).

## Birth and death

- **bdSeq** is an Int64 metric, 0 to 255, wrapping. On each new connection the site registers its NDEATH as the MQTT will, carrying the next bdSeq (the count is of MQTT CONNECTs, tck-id-topics-nbirth-bdseq-increment, so an attempt that fails before its TLS connection is up takes none), and the NBIRTH on that connection carries the same one, so a host can tell which birth a death ends. A rebirth on the same connection keeps it. The gateway starts again from 0 each time it starts.
- **seq** is 0 to 255, wrapping. The site's NBIRTH has seq 0, and each NDATA after it one more. The specification says both that an NBIRTH's seq is 0 (tck-id-topics-nbirth-seq-num) and that it is anything from 0 to 255 (tck-id-payloads-nbirth-seq, tck-id-message-flow-edge-node-birth-publish-nbirth-payload-seq). The site's 0 meets both, and the stand-in host takes any seq from 0 to 255, the wider reading. The NDEATH has no seq (tck-id-payloads-ndeath-seq).
- **The NBIRTH** declares every metric below with its name, alias and datatype, and holds the values a host needs before it can lease: the boot nonce and the last lease the site accepted (`Site/`), and the last acknowledgment it took with the stream it counts in (`Telemetry/Ack`, `Telemetry/ack_stream`). The lease and telemetry metrics are null in it. After every NBIRTH the site sends everything its store holds that the host hasn't acknowledged.
- **The NDEATH** is `bdSeq` alone, with no timestamp, since the same payload is registered as the will when the connection opens. The broker publishes it if the connection ends without a DISCONNECT, as when the gateway is killed; on Ctrl-C the gateway publishes it itself and then disconnects, since a DISCONNECT makes the broker drop the will.

## The session rules

The site's side is `Session`, in `crates/sparkplug/src/session.rs`, and its state table is in the README ([the Sparkplug session's states](../README.md#the-sparkplug-sessions-states)). In short:

1. The site connects with a clean session and its will, subscribes to its NCMD topic and to the primary host's STATE, and only then waits.
2. It publishes its NBIRTH once the host's STATE on that connection says online.
3. While born, it sends each record as NDATA, oldest first, at most 500 a second. While not born, records stay in the store.
4. When the host's STATE says offline, the site publishes its NDEATH and disconnects (tck-id-message-flow-edge-node-birth-publish-phid-offline), then connects again and waits for the host. An offline STATE with a timestamp older than the online one the site was born on is ignored (tck-id-operational-behavior-edge-node-termination-host-offline-timestamp); so is any STATE older than the newest one seen.
5. An NCMD counts only while the site is born. `Node Control/Rebirth` written true brings a new NBIRTH, seq 0, the same bdSeq, followed by everything unacknowledged again.
6. If the connection drops, the site connects again 1 to 2 s later. The MQTT keepalive is 5 s, so the broker publishes the will of a site that died without a word within about 8 s.

Replays are what makes "kept until acknowledged" hold here: a record that went out before and wasn't acknowledged goes out again after the next NBIRTH, stamped with the time its sample was taken. The payload's own timestamp is when it was sent. A record goes up flagged `is_historical`, on each of its metrics, if it was stored before the birth it goes out under: every replay, and also the backlog of an outage, the samples taken while the site wasn't born, which never went out but aren't current readings by the time they do. That's the flag's store-and-forward meaning, so a host with live tags, as Ignition's MQTT Engine has, files the backlog as history rather than running it through the live values. Only records stored after the birth go up live. The first birth after the gateway starts counts too: the samples it took while connecting go up as history. The JSON-lines link's `replay` stays narrower, meaning only that the record went out before.

The host's side is `Nodes`, in `crates/sparkplug/src/host.rs`, with its state table in the README ([the host's side of the session](../README.md#the-hosts-side-of-the-session)). It takes each NDATA only with the seq one above the message before it from that site, asks for a rebirth when one is out of order or comes from a site it hasn't heard born, and again for each NDATA that still comes unborn 5 s or more after it last asked (`REBIRTH_RETRY_MS`), since the request goes at QoS 0 and may be lost, and lets an NDEATH end only the birth with the same bdSeq, so a late will from an older connection leaves a newer birth alone. The rules match these conformance points: each NDATA one more (tck-id-payloads-sequence-num-incrementing, tck-id-payloads-ndata-seq-inc); the rebirth request, `Node Control/Rebirth` written true in an NCMD (tck-id-operational-behavior-data-commands-ncmd-rebirth-verb, -name and -value), asked at once, since waiting for a reordered message is only a SHOULD (tck-id-operational-behavior-host-reordering-param, and tck-id-operational-behavior-host-reordering-rebirth applies only when a timeout is set); and an NDEATH tied to its NBIRTH by bdSeq (tck-id-topics-ndeath-payload, tck-id-payloads-ndeath-bdseq).

## The metrics

The NBIRTH declares each metric with an alias, and NDATA and the host's NCMDs may use the alias alone. Datatypes aren't required in NDATA and NCMD metrics (tck-id-payloads-metric-datatype-not-req), so the site doesn't send them in NDATA, the stand-in host doesn't send them in its NCMDs, and the site doesn't need them there; if an NCMD gives one, it must be the metric's. A reader finds a metric by its name if it has one, in which case any alias it gives must be that name's, and by its alias only if it has no name, so a metric whose name and alias disagree is neither (`Metric::refers_to`).

| Metric | Alias | Datatype | Written by the host |
| --- | --- | --- | --- |
| `bdSeq` | none | Int64 | no |
| `Node Control/Rebirth` | 1 | Boolean | yes: true asks for a new NBIRTH |
| `Telemetry/Ack` | 2 | UInt64 | yes: the highest sequence the host has stored |
| `Telemetry/ack_stream` | 5 | UInt64 | yes, with `Telemetry/Ack`: the stream the acknowledgment counts in |
| `Site/boot_nonce` | 3 | UInt64 | no |
| `Site/last_lease_sequence` | 4 | UInt32, null before the first lease | no |
| `Lease/issuer` | 10 | UInt16 | yes, as part of a whole lease |
| `Lease/boot_nonce` | 11 | UInt64 | yes, as part of a whole lease |
| `Lease/sequence` | 12 | UInt32 | yes, as part of a whole lease |
| `Lease/setpoint_w` | 13 | Int32 | yes, as part of a whole lease |
| `Lease/setpoint_var` | 14 | Int32 | yes, as part of a whole lease |
| `Lease/duration_ms` | 15 | UInt32 | yes, as part of a whole lease |
| `Telemetry/output_w` | 20 | Int32 | no |
| `Telemetry/output_var` | 21 | Int32 | no |
| `Telemetry/soc_permille` | 22 | UInt16 | no |
| `Telemetry/lease_w` | 23 | Int32, null without a lease | no |
| `Telemetry/lease_var` | 24 | Int32, null without a lease | no |
| `Telemetry/lost` | 25 | UInt64 | no |
| `Telemetry/stream` | 26 | UInt64 | no |
| `Telemetry/sequence` | 27 | UInt64 | no |
| `Site Health/lease_state` | 30 | UInt16: 0 never held, 1 valid, 2 lapsed | no |
| `Site Health/since_renewal_ms` | 31 | UInt64, null before the first lease | no |
| `Site Health/backlog` | 32 | UInt64 | no |
| `Site Health/oldest_unacked_ms` | 33 | UInt64, null with nothing unacknowledged | no |
| `Site Health/replay_per_s` | 34 | UInt32 | no |
| `Site Health/thinning` | 35 | UInt32 | no |
| `Site Health/plc_state` | 36 | UInt16: 0 TRIPPED, 1 STARTING, 2 RUNNING, 3 STOPPING; null with no PLC or none read lately | no |

The same table heads `crates/sparkplug/src/metrics.rs`, where the aliases and datatypes are defined; its tests check that no two metrics share a name or an alias (`every_metric_has_its_own_name_and_alias`) and that the NBIRTH declares each with its own (`the_birth_declares_every_metric_with_its_alias_and_datatype`). `bdSeq` goes by name alone, in the NBIRTH and the NDEATH, since a host reads the NDEATH without the NBIRTH's aliases in mind.

### The lease

A lease is the JSON-lines lease's six fields as six metrics, and the site applies one only when all six arrive in one NCMD, each once, each with a value its datatype holds. Part of a lease, a lease metric given twice, or one with a bad value is refused whole and logged, never applied in part (`a_whole_lease_in_an_ncmd_reaches_the_controller`, `part_of_a_lease_reaches_nothing`). A whole lease then goes on to the node's link stamped with when it came off the wire, and the core's lease rules decide whether it counts, as over JSON lines: it must quote this run's boot nonce, its sequence must be above the last one accepted, and its duration is capped ([leases and limits](../README.md#leases-and-limits)). The stand-in host numbers its leases from just above the NBIRTH's `Site/last_lease_sequence`, so a host that restarted carries on without state of its own, and quotes the NBIRTH's `Site/boot_nonce`, which the gateway keeps below 2^53 so that a host holding it as a signed 64-bit integer or a double, as Ignition may, quotes it back unchanged.

Only the primary host issues leases, and the site never renews one itself. A host that stops sending them takes the site to 0 W and 0 var within the last lease's duration, whatever the session is doing: that's the lease's fail-safe behavior, and it holds over Sparkplug as over JSON lines (the outage drill's check 1, over both).

### Site health

The seven `Site Health/` metrics are a report on how the site stands, so a host can tell a site that's fine from one that's falling behind without working it out from the records. Each report is an NDATA of its own, sent right after each NBIRTH and then every 10 s while the site is born, in the same seq as the records (`health_goes_up_as_ndata_in_the_same_seq_as_records`). Its metric timestamps are when it was taken. It describes the site as it is now, so it's never stored, never replayed and never marked historical: a report that can't go out because the site isn't born is dropped (`health_is_dropped_while_the_node_isnt_born`), and the next birth brings a fresh one. The host reads a report only when all seven metrics are in it, with values their datatypes hold, one timestamp and none marked historical (`read_health`), and tells it from a record by its metrics.

- `lease_state` is the controller's word on its lease: never held since this start, valid, or lapsed. A lapse shows sooner in the records, whose `lease_w` goes null within a second; the report says it in one place.
- `since_renewal_ms` is how long ago the node last accepted a lease, counted from when the gateway received it, by the gateway's clock, so a host can see renewals arriving late before the lease lapses.
- `backlog` is how many records are stored and not yet acknowledged, and `oldest_unacked_ms` how old the oldest of them is, from the time its sample was taken.
- `replay_per_s` is how many records went out again as replays per second since the last report on this connection: high after a reconnect, then 0.
- `thinning` is the store's policy when full: 1 while it keeps every sample, and n while it keeps one sample in n ([the README](../README.md#store-and-forward)).
- `plc_state` is where the PLC's trip stands, as the node last read it from the PLC's state register on its field bus ([the register map](register-map.md#the-plcs-trip)) and reported it over its link, so a host can alarm on a trip: 0 TRIPPED, 1 STARTING, 2 RUNNING, 3 STOPPING. It's null when the node has no PLC on its field bus, hasn't read the PLC in the last second, or hasn't reported to the gateway in the last second. A trip shows in the next report, so within 10 s while the site is born. A trip caused by site control dying shows in the first report once the node is back and answering.

The JSON-lines link carries the same report as a `health` message (`governor_uplink::Health`). The gateway takes the lease's and the PLC's state from the node's telemetry each second (`crates/gateway/src/health.rs`), and the store's figures at the moment it reports.

### The acknowledgment

The host writes `Telemetry/Ack` with the highest record sequence it has stored, and `Telemetry/ack_stream` with the stream that sequence counts in, once a second on the stand-in host, after its record file is synced to disk. The site takes an acknowledgment only when both metrics arrive in one NCMD, each once and each with a value; otherwise it refuses the NCMD and logs why (`an_ack_counts_only_with_both_its_metrics_each_once_and_good`). Sequences start again in a new stream when the site's store is replaced, so an acknowledgment for another stream counts against nothing in this one: the site deletes nothing for it and logs it, as the JSON-lines link does (`an_ack_for_another_stream_deletes_nothing_and_the_birth_names_the_stores`). The NBIRTH names the store's stream, and the stand-in host acknowledges in the stream of the latest NBIRTH. For an acknowledgment in this stream, the site deletes every record through that sequence from its store, with the outbox's guards: an older acknowledgment changes nothing, and one past what was sent deletes only what was sent. The NBIRTH carries the last acknowledgment the site took. Records are kept by (site, stream, sequence) on the host, so a replay of a record it already has is dropped; one that comes without `is_historical` is counted as `unflagged` in the stand-in host's summary lines, since a record sent again must carry the flag. A host reads a record only when its eight metrics agree on the time and on `is_historical` (`a_record_whose_metrics_disagree_on_the_time_or_history_is_not_read`). Sparkplug sends NDATA at QoS 0, with no acknowledgment of its own, so without this metric a record lost between the site and the host would be gone; with it, a record stays in the site's store until the host has it.

## The decoder adapter's node

The decoder adapter (`governor_input --sparkplug`) is an edge node of its own in the same group, `argus-input` by default, so that its commands reach whichever host is primary, the way the site's messages do. Its rules for bdSeq, seq, the will, waiting for the primary host's STATE, rebirth and a clean shutdown are the site's above, with commands for records and nothing kept for later: a command fired while the node isn't born is dropped. Its metrics are its own, all aliased, and the host may write only the rebirth:

| Metric | Alias | Datatype | Written by the host |
| --- | --- | --- | --- |
| `bdSeq` | none | Int64 | no |
| `Node Control/Rebirth` | 1 | Boolean | yes: true asks for a new NBIRTH |
| `Input/run_nonce` | 2 | UInt64 | no: drawn fresh at each start of the adapter |
| `Input/command` | 3 | String | no: the command's name, null in the NBIRTH |
| `Input/sequence` | 4 | UInt64 | no: the command's number in this run; in the NBIRTH, the last one sent, null before the first |

Each command is one NDATA with the three `Input/` metrics. The table heads `crates/sparkplug/src/input.rs`, and the session is `crates/sparkplug/src/adapter.rs`, with its state table in the README ([the decoder adapter as an edge node](../README.md#the-decoder-adapter-as-an-edge-node)).

A host given the adapter's node by name (the stand-in host's `--input-node`) follows its births, seqs and deaths by `Nodes`' rules, and turns each NDATA in order into at most one step: only from the run the latest NBIRTH announced, and only with a sequence above the last one taken from that run, so a repeated or late NDATA changes nothing. An NDATA out of order brings a rebirth request and its step is dropped, never taken late. This is the project's own design, built on Sparkplug's metrics; the specification says nothing about steps.

## What's tested, and what isn't

The session, the host's rules and the metrics have unit tests and property tests in `crates/sparkplug`. The site's I/O and the stand-in host's are tested against the bench's broker (`scripts/broker.sh`), each with the test playing the other side (for the host, a site and the decoder adapter's node, each through its own session), and `scripts/sparkplug-e2e.sh` and `scripts/outage-drill.sh --sparkplug` run the real gateway and the real stand-in host together through it, in CI. [failure-modes.md](failure-modes.md) has the failures and what shows each.

Nothing here has run against Ignition yet: [ignition.md](ignition.md) has the bring-up and what's still to check, including whether MQTT Engine sends a lease's six metrics in one NCMD.
