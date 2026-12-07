# DNP3

**Built, checked in CI's container against an independent master, not run against a real SCADA master or on the box.** `governor_gateway --uplink dnp3` makes the site a DNP3 outstation (IEEE 1815) to a master, in place of the Sparkplug and JSON-lines uplinks, for telemetry only. The protocol is `governor_dnp3` (`crates/dnp3`), written here by hand from public descriptions of DNP3, listed in [docs/references.md](references.md), not from the standard's text: the dependency policy bans the `dnp3` and `rodbus` crates by name (`deny.toml`), for their licenses. Like the Modbus codec, it's `no_std`, needs no allocator and does no I/O; the gateway's `crates/gateway/src/dnp3.rs` hands it octets from a TCP connection or a serial port and writes back what it answers.

## The two promises side by side

The site's promise, built in `governor_core::outbox` and kept by the gateway in SQLite: every telemetry record gets the next sequence number when it's recorded, and stays stored until the far end has it. Over Sparkplug and JSON lines the primary host acknowledges a sequence number; over DNP3 the master confirms the responses that carried a record's events. DNP3's own promise, as the public descriptions give it, is the same one: an outstation keeps each event in its class's buffer until it has been sent and the master's confirmation has come back, then deletes it.

| The site | As built over DNP3 | Where they differ |
| --- | --- | --- |
| A record is stored under the next sequence number | Each record becomes five class 2 events, one on each of its analog inputs, all with the record's time, pushed into the outstation's buffer as one record | A DNP3 event is one point's change; the outstation keeps the record's number beside its events |
| The host acknowledges through a sequence number, deleting everything up to it | The master confirms a response, and the outstation deletes the events that response carried. Once every event of every record below some number has been confirmed, the gateway deletes those records from its store | The ack is cumulative; a confirmation answers one response. A record leaves the store only when all five of its events are confirmed |
| Records go out oldest first | Each class goes out oldest first: a record that doesn't fit in a response, or is out in another response waiting for its confirmation, holds back everything after it in its class | none |
| The site sends without being asked | Unsolicited responses, once the master enables them, for each class after a number of events or a hold time | A master that never enables them still gets every event by polling |
| An unacknowledged record goes out again after a reconnect, marked as a replay | An unconfirmed unsolicited response is sent again, the same octets under the same sequence number, every 5 s until the master confirms it. An unconfirmed solicited response's events wait for the next read. The outstation outlives connections, so events not confirmed on one go out on the next | No quiet time between retries, which some outstations have: the retries are one response every 5 s, so they don't pile up |
| A replay keeps its original time and is marked historical | Every event carries the record's time (group 32 variation 7, six octets of milliseconds since 1970). A replayed record sets no current values older than ones already set | The master tells a late event by its time; there's no replay flag |
| The birth carries every metric's current value | Class 0 returns every point's current value, and an integrity poll (classes 1, 2, 3 and 0 in one read) the waiting events with them | The integrity poll is the master's request |
| A restart brings a new boot nonce and a new birth | The outstation starts with the restart indication (IIN1.7) set, sends a null unsolicited response with it, and keeps it set until the master writes it to 0 | DNP3's restart says the outstation restarted; there are no leases over DNP3 to make worthless |
| A full store refuses new samples and counts them as lost | The store's loss count is a class 3 counter, and the overflow indication (IIN2.3) is set when it grows, until the master confirms a response that reported it. The outstation's buffer itself never deletes an event: a record that doesn't fit stays in the store and goes in once confirmations make room | IIN2.3 says something was lost, the counter how much |
| Unacknowledged records survive a restart and a power cut | They're in the store, which outlives the gateway; after a restart the outstation's buffer is refilled from it, oldest first | none |

## The points

| Point | Index | Current value | Event | Unit |
| --- | --- | --- | --- | --- |
| Analog input: real power out | 0 | group 30 variation 5 | class 2, group 32 variation 7, every record | W |
| Analog input: reactive power out | 1 | group 30 variation 5 | class 2, every record | var |
| Analog input: state of charge | 2 | group 30 variation 5 | class 2, every record | permille |
| Analog input: the lease's real power | 3 | group 30 variation 5, offline (no ONLINE flag) with no lease in force | class 2, every record | W |
| Analog input: the lease's reactive power | 4 | the same | class 2, every record | var |
| Analog input: records waiting in the store | 5 | group 30 variation 5 | none | records |
| Binary input: a lease is in force | 0 | group 1 variation 2 | class 1, group 2 variation 2, on each change | |
| Counter: samples the store has lost | 0 | group 20 variation 1 | class 3, group 22 variation 5, on each change | samples |

A record's events are all class 2 and go out in one response or not at all, so one class 2 read or one unsolicited response releases whole records. The lease's state is class 1 and in no record, so it never holds a record in the store, and goes out at once. The backlog changes with every record, so it's a current value only: as events it would double the traffic and tell the master nothing it can't read in class 0. The backlog and the loss count carry the newest record's time, so a long replay doesn't make the master read them as current while it's still old.

Values are the samples' own: watts, vars and permille as 32-bit floats, every point ONLINE except the lease's setpoints without a lease. The buffer has room for 1024 events, about 200 records; a longer backlog waits in the store, which keeps a week, and goes into the buffer as confirmations make room.

## Unsolicited responses and confirmations

| Class | Waiting events that trigger a response | Or once the oldest has waited |
| --- | --- | --- |
| 1, the lease's state | 1 | at once |
| 2, the records | 25 | 1 s |
| 3, the loss count | 1 | at once |

A sample a second makes one class 2 response about every second. Every response with events asks for a confirmation and waits 5 s for it. The outstation sends nothing unsolicited until the master enables a class (function 0x14), except the null response with the restart indication when it starts. One unsolicited response is out at a time, and none while a solicited response waits for its confirmation; an event is marked with the response carrying it, so a read doesn't send it twice. A request repeated with the same sequence number and octets gets the last response again without being acted on twice.

The outstation answers a READ of class 0, of classes 1, 2 and 3 with or without a count, and of a kind's current values whole or by range; a WRITE of IIN1.7 to 0 and nothing else; ENABLE and DISABLE UNSOLICITED; and CONFIRM. Anything else gets IIN2.0 (no function) and nothing in it. Every response is one fragment of at most 2048 octets: current values always fit, events fill what's left, and the class bits of IIN1 tell the master when more are waiting.

## The link

The link layer is the secondary station's only: the outstation answers the master's frames, and sends its own data without asking for link confirmations, so it never needs a primary station of its own. It takes RESET LINK STATES, TEST LINK STATES, user data confirmed and unconfirmed, and REQUEST LINK STATUS, keeps the frame count bit, and ignores frames from any address but the master's. Frames are checked block by block against CRC-16/DNP; a bad block throws the whole frame away, and the gateway logs how many it threw away when a connection ends.

Because this link layer doesn't send DNP3's own link status keep-alive, the gateway leans on TCP to notice a master that vanished: keepalive after 30 s idle, every 10 s, three times, and a 60 s user timeout on unacknowledged data. Over a serial line there's no connection to lose: the outstation keeps answering whatever comes.

## Where the master is

`--dnp3` says where:

| `--dnp3` | What the gateway does |
| --- | --- |
| `dial:ADDRESS` | connects out to a master listening at ADDRESS, as the site opens every other connection it has, and dials again 2 s after a drop |
| `listen:ADDRESS` | waits for the master on a loopback address only, for a tunnel that ends at the site (like remote access's, [docs/remote-access.md](remote-access.md)) and for tests. A new connection takes the old one's place, since a master that reconnects has given up on the old one |
| a device path | runs on that serial port of the gateway's host, 8N1 at 19200 baud unless `--dnp3-baud` and `--dnp3-parity` say otherwise |

`--dnp3-address` is the outstation's link address (1024 by default) and `--dnp3-master` the master's (1). Neither may be a reserved or broadcast address, and they must differ. The DNP3 options are refused without `--uplink dnp3`, and `--uplink dnp3` refuses the Sparkplug and JSON-lines options.

A serial port is opened raw, and whatever was waiting in it is thrown away first, so a master that sends before the gateway has opened the port gets no answer to that request and must ask again. The serial port is one of the gateway's host's, a USB adapter or a spare COM port, never COM2, the node's field bus from milestone 5.

## Fail-safe behavior

DNP3 carries telemetry here, and nothing else. No lease comes over it, so with this uplink the node holds the battery at 0 W, as it does whenever no lease is in force, and the gateway says so in its log when it starts. The lease's setpoints go out offline and the lease's binary input stays false. DNP3 has control and output objects, but nothing in the descriptions this page uses gives a command an expiry, so the lease's duration, the boot nonce and the ramp to 0 W would stay in the site's own rules whatever carried the write. Carrying leases over DNP3 is an open question below, not built.

## Security

DNP3's base protocol has no encryption, and this outstation has no Secure Authentication. `dial:` is plain TCP, for a master on the bench or a network the site already trusts; on a real site the master would reach the outstation through `listen:` on loopback at the end of a tunnel the site opens and encrypts. Nothing a master can send over DNP3 changes what the battery does, since no lease comes that way.

## What's checked

- `governor_dnp3`'s unit and property tests: the CRC against reveng's check value and the CRCs published with opendnp3's worked frames, and any one bit flipped in a block caught; frames round trip, a frame is found after stray octets, and a flipped bit never passes as one; fragments round trip through the transport function's segments, and a segment out of sequence drops its fragment; arbitrary octets never make the link, transport or application layer panic; a confirmation deletes only the events its response carried; a full response holds whole records, with records of five events leaving room for part of the next; and a property test with a master that confirms some responses and loses others, checking that every event reaches it once, in order and in whole records, and that the records the outstation releases are the ones the master has seen. That test found an ordering bug while the outstation was being written, with a solicited and an unsolicited response out at once, and the rule that holds a class back behind a response waiting for its confirmation came from it.
- The gateway's tests of the uplink (`crates/gateway/src/dnp3/tests.rs`), with a master written in the test: records out unsolicited and deleted from the store on confirmation, a record kept until the master has confirmed it, unconfirmed events kept for the next connection, a 600-record backlog out whole and in order, the classes, IIN2.3 with the loss count, an integrity poll, a new connection replacing the old one, dialing again after a drop, and the serial endpoint's settings.
- `scripts/dnp3-check.sh`, in `scripts/ci.sh`: the gateway against opendnp3's master, an independent implementation, through the Python package yadnp3 pinned by hash in `scripts/dnp3-requirements.txt`. It runs the gateway listening on loopback, dialing the master, and on a serial line made of two pseudo-terminals, and each time the master checks the integrity poll, every record's events in order and none twice, unsolicited responses, the restart indication cleared, no overflow, and the lease offline; then the gateway must exit cleanly with its store emptied of what the master confirmed.

Not checked: a commercial master, DNP3 over a real RS-232 or RS-485 line, timing on the box, and the counts and hold times above under an outage drill over DNP3.

## Open questions

- Whether leases should ever come over DNP3, as control or output objects, with the site's own rules (duration, boot nonce, the ramp to 0 W) kept around them. Today the answer is no, and the node holds at 0 W.
- The class assignment and the trigger counts and hold times, which want a drill like the outage drill, over DNP3, to set them from what a master sees.
- The samples can't say that the state of charge is unknown: before the node reads it, it goes out as 0, ONLINE. A sample type that carries "unknown" would let the outstation clear ONLINE instead.
