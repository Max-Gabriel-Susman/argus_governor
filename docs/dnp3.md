# DNP3

**Planned. Nothing in this document is built, and there is no DNP3 code in this repository.** The dependency policy bans the `dnp3` and `rodbus` crates by name (`deny.toml`), for their licenses. This page says how the site's store-and-forward would map onto DNP3 (IEEE 1815) if the site ever spoke it to a master as an outstation, so the promise the site makes over Sparkplug B can be checked against the one DNP3 makes. It's written from public descriptions of DNP3, listed under "For the planned work" in [docs/references.md](references.md), not from the standard's text, and each claim about DNP3 below comes from one of them.

## The two promises side by side

The site's promise, built in `governor_core::outbox` and kept by the gateway in SQLite: every telemetry record gets the next sequence number when it's recorded, and stays stored until the primary host acknowledges that sequence or a later one. Records go out oldest first, and after a reconnect everything unacknowledged goes out again, marked as a replay and as historical, with its original time. The README's [store-and-forward](../README.md#store-and-forward) section has the details.

DNP3's, as the public descriptions give it: an outstation places events in buffers associated with classes 1, 2 and 3, and class 0 is the current value of every point. An event stays in its buffer until it has been sent to the master and the master's confirmation has been received; then it's deleted. That's the same promise in another protocol: kept until the far end says it has it.

| The site today | DNP3's counterpart | Where they differ |
| --- | --- | --- |
| A record is stored under the next sequence number | An event goes into its class's buffer | A record is one whole sample (real and reactive power, state of charge, the lease); a DNP3 event is one point's change. A record would become an event on each of its points, all with the record's time |
| The host acknowledges through a sequence number, deleting everything up to it | The master confirms a response that carried events, and the outstation deletes the events that response carried | The site's ack is cumulative and names a sequence; a confirmation answers one response |
| Records go out oldest first | Each buffer is first in, first out | none |
| The site sends on a connection it opens, without being asked | Unsolicited responses, enabled per class, sent after a number of events or a hold time | Whether the outstation's connection can be opened outward from the site, as every other link here is, is the first open question below |
| An unacknowledged record goes out again after a reconnect, marked as a replay | An unconfirmed response is sent again after a confirmation timeout, in bursts of retries with a quiet time between them, until the master answers | The site resends from its store on reconnect; the outstation retries on a timer |
| A replay keeps its original time and is marked historical | DNP3 has time-stamped variants of its point data objects | The master tells a late event by its time stamp; there's no replay flag |
| The birth (NBIRTH) carries every metric's current value, and the host starts from it | An integrity poll, which a master typically makes when it connects: class 0 with any buffered class 1, 2 and 3 events | The birth comes from the site; the integrity poll is the master's request |
| A restart brings a new boot nonce and a new birth, and no lease until the host sends one quoting it | An outstation can send an initial unsolicited null response with the restart indication on startup | The restart indication says the outstation restarted; the boot nonce also makes every older lease worthless, which DNP3 doesn't do for the site |
| A full store refuses new records and counts them as dropped, and the count goes out in the birth and with each record | A full buffer sets the overflow indication (IIN2.3), and depending on the outstation either refuses new events or deletes the oldest to make room | The site never deletes a record it holds before its ack, so it would configure the refusing behavior; the overflow flag says that something was lost, and the site's count says how much |
| Unacknowledged records survive a restart and a power cut, in SQLite under write-ahead logging | Some outstations delete their buffered events when power is cycled unless set to restore them | The site would keep them, as it does now |

## How the site would use the classes

To start, and for review: class 1 for the lease's state and the protective limits' events (a lease accepted, lapsed or rejected, a clamp in force, the PLC's trip once milestone 3b is built), which are rare and urgent; class 2 for the telemetry records, the bulk of the traffic; class 3 for the site's health (buffer depth, the oldest unacknowledged age, the loss count). Unsolicited responses would be enabled for classes 1 and 2, so the site reports without waiting to be polled, and a periodic integrity poll would reconcile the master's picture with class 0.

Two things the mapping has to keep:

- **Every record, not the latest value.** Some outstations keep only one change of state per point in a buffer. The site's promise is every sample, so its buffers would keep every event, and a buffer that can't would break the promise.
- **Loss that can be counted.** DNP3's events carry no sequence number the master can check for gaps, and a lost sample before the store leaves no gap anyway. The site's loss count would go out as a counter point in class 3, so the master sees both that something was lost and how much.

## What this doesn't cover

- **Leases.** A lease reaches the node as one write, applied only whole, with a duration the node measures on its own clock and caps locally. DNP3 has control and output objects, but nothing in the descriptions this page uses gives a command an expiry, so the lease's duration, the boot nonce and the ramp to 0 W stay in the site's own rules whatever carries the write. This page doesn't map them.
- **Security.** DNP3's Secure Authentication lets a master and an outstation check each other before privileged operations; the base protocol has no encryption of its own. On this site a DNP3 link would run only inside a connection the site opens and encrypts, like the MQTT link's TLS.
- **Serial.** DNP3 can run over RS-485 too; the box's COM2 is the field bus from milestone 5, and nothing here plans DNP3 on it.

## Open questions

- Whether the site can open the outstation's connection outward, since the site opens every connection it has and accepts none from outside. If DNP3 needs the master to connect in, it would come through the same outbound tunnel as remote access ([docs/remote-access.md](remote-access.md)), and that needs deciding before anything else here.
- Whether one record should be one DNP3 response, so a confirmation releases whole records, or events should be packed freely, with the store tracking which events of a record are still unconfirmed.
- The class assignment above, and the counts and hold times that trigger an unsolicited response, set by a drill like the outage drill, over DNP3.
