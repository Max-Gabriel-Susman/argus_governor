# The register map

The register map is the contract between the core, the PLC's program and the battery simulator: each follows it, so the PLC's program can move between compilers and boards without a change to the Rust. [The battery's](#the-battery) part is built, in the simulator: its registers follow SunSpec's IEEE 1547-2018 Modbus profile, with the heartbeat and the enable in a vendor-specific model of the project's own design, and a second, awkward vendor map beside it. The node drives either one on its field bus ([below](#what-the-node-writes-and-reads)). [The PLC's trip](#the-plcs-trip), the one state machine at Level 1, is built for the Arduino Opta under OpenPLC v4: the editor project in `plc/governor_plc`, compiled with STruC++ the way OpenPLC Editor 4.4.0 does and checked against its state table on a stepped clock (`scripts/plc-check.sh`). An earlier version has been built in the editor and uploaded to the Opta, with no errors, but not yet checked there; the acceptance test in [docs/opta.md](opta.md#the-acceptance-test) is the check for that.

## The battery

**Simulated.** `sim/battery/battery_sim.py` serves these maps over Modbus TCP or RTU, from the device profiles in `profiles/`; the README's [battery simulator](../README.md#the-battery-simulator) section says how to run it. All the registers are holding registers, read with function code 03 and written with 06 or 16; the simulator answers anything else with exception 01, an address outside the map with 02, and a refused write with 02 or 03 (below). A profile is a JSON file: `sim/battery/regmap.py` documents its fields.

### SunSpec: `profiles/sunspec.json`

Unit 1. `profiles/make_sunspec.py` makes it from SunSpec's model definitions, cited in [references.md](references.md), so every point of each model is at the offset the definition gives it, with its type and its scale-factor register. `profiles/check_sunspec.py` checks the file against the definitions again, point by point (address, type, size, scale-factor register, access, units, and what each gate value below means), that every point the definitions mark mandatory is served or has a value, writable where they say so, and that each fixed enumeration value is one they list, and checks the SMDX files' offsets for models 1 and 802; it last passed on all 201 points of the five models, 363 registers. 32-bit values go high word first. An optional point the simulator doesn't implement reads as SunSpec's "not implemented" value for its type; SunSpec allows that only for optional points.

| Address | What |
| --- | --- |
| 40000 to 40001 | "SunS" |
| 40002 to 40069 | model 1, common: manufacturer `argus_governor`, model `Simulated battery`, options `simulated` |
| 40070 to 40224 | model 701, DER AC measurement |
| 40225 to 40291 | model 704, DER AC controls |
| 40292 to 40300 | model 713, DER storage capacity |
| 40301 to 40364 | model 802, battery base |
| 40365 to 40370 | model 64100, the project's vendor model |
| 40371 to 40372 | the end marker: 0xFFFF, length 0 |

The points it implements:

| Address | Point | Type | Scale factor at | Access | What |
| --- | --- | --- | --- | --- | --- |
| 40080 | 701 `W` | int16 | 40186 (0) | read | the output in W, positive discharging |
| 40082 | 701 `Var` | int16 | 40189 (0) | read | the reactive output in var, positive injecting |
| 40247 | 704 `WSetEna` | enum16 | | read, write 0 or 1 | 1 applies `WSet`; 0 at the start |
| 40248 | 704 `WSetMod` | enum16 | | read, write 0 or 1 | 1, the start, means `WSet` is in watts; in 0, a percentage, the simulator holds 0 W |
| 40249 to 40250 | 704 `WSet` | int32 | 40280 (0) | read, write | the real power setpoint in W |
| 40260 | 704 `VarSetEna` | enum16 | | read, write 0 or 1 | 1 applies `VarSet`; 0 at the start |
| 40261 | 704 `VarSetMod` | enum16 | | read, write 0 to 4 | 4, the start, means `VarSet` is in vars; in the percentage modes the simulator holds 0 var |
| 40263 to 40264 | 704 `VarSet` | int32 | 40282 (0) | read, write | the reactive setpoint in var |
| 40294 | 713 `WHRtg` | uint16 | 40299 (0) | read | the energy rating in Wh |
| 40295 | 713 `WHAvail` | uint16 | 40299 (0) | read | the energy stored now, in Wh |
| 40296 | 713 `SoC` | uint16 | 40300 (-1) | read | the state of charge in tenths of a percent |
| 40303 | 802 `AHRtg` | uint16 | 40353 (0) | read | the charge rating in Ah: the energy rating over the bank's 400 V |
| 40304 | 802 `WHRtg` | uint16 | 40354 (0) | read | the energy rating in Wh |
| 40305, 40306 | 802 `WChaRteMax`, `WDisChaRteMax` | uint16 | 40355 (0) | read | the charge and discharge rating in W |
| 40312 | 802 `SoC` | uint16 | 40357 (-1) | read | the state of charge, as 713's |
| 40321 | 802 `AlmRst` | uint16 | | read, write 0 or 1 | 1 resets latched alarms; nothing latches, so the reset is done at once and it reads 0 |
| 40327 to 40328 | 802 `Evt1` | bitfield32 | | read | bit 0, `COMMUNICATION_ERROR`, while the heartbeat is lost (as `St` 2 below); no other bit is ever set |
| 40335 | 802 `V` | uint16 | 40360 (0) | read | the bank's DC voltage: 400 V, fixed, since there's no cell model |
| 40345 | 802 `A` | int16 | 40362 (-1) | read | the DC current in tenths of an amp, the output over 400 V, positive discharging |
| 40348 | 802 `W` | int16 | 40364 (0) | read | the output, as 701's |
| 40351 | 802 `SetOp` | enum16 | | read, write 1 or 2 | `CONNECT` or `DISCONNECT`: reads back what was written (1 at the start), and changes nothing in the simulation |
| 40352 | 802 `SetInvState` | enum16 | | read, write 1 to 3 | `INVERTER_STOPPED`, `STANDBY` or `STARTED`: as `SetOp`, held and read back (1 at the start), changing nothing |

The rest of 802's and 701's mandatory points hold fixed values: 701 `ACType` 0 (single phase, so no phase B or C point is served), 802 `LocRemCtl` 0 (remote), `Typ` 4 (lithium ion), `State` 3 (connected: the simulated bank never disconnects, even after a `SetOp` of `DISCONNECT`), `Evt2`, `EvtVnd1` and `EvtVnd2` 0, and the scale factors `AHRtg_SF`, `V_SF`, `CellV_SF` and `AMax_SF` 0 and `A_SF` -1 (no cell voltage or current rating is served).

The vendor model, 64100, is the project's own design, in the range SunSpec leaves to vendors:

| Address | Offset | Point | Type | Access | What |
| --- | --- | --- | --- | --- | --- |
| 40365 | 0 | `ID` | uint16 | read | 64100 |
| 40366 | 1 | `L` | uint16 | read | 4 |
| 40367 | 2 | `Hb` | uint16 | read, write | the master's heartbeat: any change counts as a beat |
| 40368 | 3 | `Ena` | uint16 | read, write 0 or 1 | the run enable, which stands in for the PLC's enable wire: 0 at the start, and 0 holds the output at 0 |
| 40369 | 4 | `HbTms` | uint16 | read | the heartbeat timeout in ms |
| 40370 | 5 | `St` | enum16 | read | 0 stopped (`Ena` is 0), 1 running, 2 heartbeat lost |

Model 802 has a controller heartbeat of its own, `CtrlHb`; the simulator leaves it unimplemented and keeps the heartbeat in the vendor model, beside the enable, so the awkward map below can carry the same two points.

### An awkward vendor: `profiles/vendor-awkward.json`

Unit 7. A made-up vendor map, the project's own design and no real device's, awkward on purpose so that the gateway's profile handling has something to get wrong: 32-bit values low word first, fixed scale factors (not registers) that differ from the SunSpec profile's, a gap between its two blocks, and setpoint writes refused until the write enable holds 0x55AA. It has no `WSetEna` or mode registers: the setpoints apply as soon as the battery is enabled and beating.

| Address | Type | Scale | Access | What |
| --- | --- | --- | --- | --- |
| 1000 | uint16 | 10 Wh | read | the energy rating |
| 1001 | uint16 | 0.01 % | read | the state of charge |
| 1002 to 1003 | int32, low word first | 10 W | read | the output, positive discharging |
| 1004 to 1005 | int32, low word first | 10 var | read | the reactive output, positive injecting |
| 1006 | uint16 | | read | the state, as `St` above |
| 1007 | uint16 | ms | read | the heartbeat timeout |
| 1008 to 1009 | | | | not in the map: exception 02 |
| 1010 | uint16 | | read, write | the heartbeat |
| 1011 | uint16 | | read, write 0 or 1 | the run enable |
| 1012 | uint16 | | read, write | the write enable: 0x55AA unlocks the setpoints, anything else locks them; 0 at the start |
| 1013 | | | read | reserved: reads 0, and a write is exception 02, so the unlock and a setpoint can't go in one request |
| 1014 to 1015 | int32, low word first | 10 W | read, write while unlocked | the real power setpoint |
| 1016 to 1017 | int32, low word first | 10 var | read, write while unlocked | the reactive setpoint |

### What a write does

The simulator checks a write whole before applying any of it, so a refused write changes nothing:

- a register that isn't writable, or isn't in the map: exception 02;
- a 32-bit point written in half, a value outside the point's list, or a setpoint while the awkward map is locked: exception 03.

### The heartbeat, and what the battery does without it

The master must change the heartbeat at least once every timeout (2000 ms by default, `--heartbeat-timeout-ms`, and readable at `HbTms`, so at most 65534 ms: the simulator refuses to start with a timeout, capacity or rating that a point of the profile can't show at its type and scale factor). From the moment it hasn't, the battery takes its setpoints as 0, ramps to 0 W and 0 var at its own ramp rate (2000 W a second by default), and clears both setpoints once, at that moment, so they read 0 and a master that comes back starts from 0 W. A setpoint written while the heartbeat is lost is kept but not acted on: the battery holds to 0 until a beat revives it, and then heads for that setpoint, so the gateway, which writes its setpoints before its heartbeat, revives the battery on its current setpoint rather than on 0. Until the first beat the heartbeat counts as lost. So once the beats stop at time t, the output's magnitude never rises after t plus the timeout, and it's 0 by t plus the timeout plus the output's magnitude then over the ramp rate. That's fail-safe behavior, simulated, and the simulator's tests check it on random runs.

The battery also holds its output to its ratings (5000 W, 2200 var, set by options) and stops discharging when empty and charging when full. It reports the output in whole steps of the point's scale, rounded to the nearest, halves away from zero.

### What the node writes and reads

The node reads the same profile as the simulator (`crates/node/src/profile.rs`, carried in its configuration by `node-config`; the polling is in `crates/node/src/field.rs`, [below](#the-nodes-field-bus)). It needs the points `w`, `var` and `soc` to read, and `wset`, `varset`, `heartbeat` and `enable` to write; a profile without one of them, or with one of a type it can't read (int16, uint16, enum16, int32 and uint32 are what it takes, and `w`, `var`, `wset` and `varset`, which go either way, must be int16 or int32, since an unsigned register would hold every charge or absorb at 0), is refused by `node-config`, and by the node at its start. Where a point sits at two addresses, as SunSpec's state of charge does in 713 and 802, it uses the first.

| When | Writes and reads, in order | SunSpec | Awkward |
| --- | --- | --- | --- |
| On connecting | read each scale-factor register the points name | 40186, 40189, 40280, 40282, 40300 | none: its scale factors are fixed |
| | write the enable, 1 | 40368 | 1011 |
| | write the gates the map has: `WSetEna` 1, `WSetMod` 1 (watts), `VarSetEna` 1, `VarSetMod` 4 (vars) | 40247, 40248, 40260, 40261 | none |
| | write the write enable, if the map has one | none | 1012, 0x55AA |
| Each cycle, at most every 100 ms | write the real power setpoint, then the reactive one | 40249, 40263 | 1014, 1016 |
| | write the heartbeat: the control loop's step count, one up each step | 40367 | 1010 |
| | read the output, the reactive output and the state of charge | 40080, 40082, 40296 | 1002, 1004, 1001 |

Each point goes in a request of its own, with function code 16 for writes and 03 for reads, so 32-bit points are always written whole. A reading that is the type's "not implemented" value, and a scale factor outside -3 to 6 or not implemented, can't be used: the reading takes the battery down, and the scale factor stops it from being connected, until it's tried again.

## The link between the gateway and the node

From milestone 5 the node runs the controller, and the gateway reaches it over a serial link: the node's COM3, Modbus RTU, with the node as the slave at unit 1 and the gateway as the only master. The gateway keeps the uplink, the store and the host's session. It relays the host's leases to the node and reads back what the node reports; it never issues a lease, and nothing it writes changes the node's limits, which come with the node's image. The rules for both ends are in `crates/node/src/link.rs`, with no I/O, and host tests check them; the node's I/O around them and the gateway's master come with the rest of milestone 5.

Five blocks of holding registers, apart so a write to one can't touch another. Every 32-bit value is two registers, high word first, and the boot nonce four.

| Address | Direction | What |
| --- | --- | --- |
| holding 0 | written by the gateway | the lease's issuer |
| holding 1 to 4 | | its boot nonce, a u64 |
| holding 5, 6 | | its sequence, a u32 |
| holding 7, 8 | | the real power setpoint in W, an i32 |
| holding 9, 10 | | the reactive power setpoint in var, an i32 |
| holding 11, 12 | | the duration in ms, a u32 |
| holding 100 | read by the gateway | the block's version, 1 |
| holding 101 to 104 | | the node's boot nonce, a u64 |
| holding 105 | | the lease: 0 never held, 1 in force, 2 lapsed |
| holding 106, 107 | | in force: the ms it has left; lapsed: the ms since it ran out |
| holding 108 to 111 | | in force: its real and reactive setpoints, i32s; otherwise 0 |
| holding 112 | | 1 if a lease has been accepted since the node started |
| holding 113, 114 | | the last sequence accepted, a u32 |
| holding 115 | | the last lease offered: 0 none yet, 1 accepted, 2 another issuer, 3 another start's nonce, 4 a sequence not above the last, 5 a duration of 0 |
| holding 116 to 119 | | the output in W and var, i32s, rounded halves away from zero |
| holding 120 | | the state of charge the controller steps with, in tenths of a percent, 0xFFFF when unknown |
| holding 121 | | the battery: 0 simulated in the node, 1 a fresh reading, 2 no fresh reading |
| holding 122 to 125 | | a fresh reading's output in W and var, i32s |
| holding 126 | | the PLC: 0 not on the field bus, 1 a fresh reading, 2 no fresh reading |
| holding 127 to 130 | | a fresh reading of the PLC's state block (holding 16 to 19 on the PLC) |
| holding 131 | | the widest gap between two control steps over the last second, in ms |
| holding 132 | | how long the last full poll of the field bus took, in ms |
| holding 133 | | requests on the field bus with no answer in time, since the node started |
| holding 134, 135 | | frames dropped on COM3 and on COM2 since the node started (a gap inside a frame, a line error, a bad CRC) |
| holding 200 | read by the gateway | the boot block's version, 1 |
| holding 201 to 204 | | the node's boot nonce, a u64, as in 101 to 104 |
| holding 205 | | the kernel the loader started: 0 the one built into the loader, 1 slot a, 2 slot b |
| holding 206 | | 1 if that was a fallback, because the slot to try didn't verify or was never confirmed |
| holding 207, 208 | | the kernel's security version, a u32 |
| holding 209, 210 | | the security floor the loader held when it started the kernel, a u32 |
| holding 211 to 226 | | the kernel's version, 32 bytes of text padded with zeros, high byte of each register first |
| holding 300 to 303 | written by the gateway | a restart request: the node's boot nonce, a u64 |
| holding 304 | | 0x5253, so a write that only happens to land here asks for nothing |
| holding 400 | read by the gateway | the attestation block's first part: its version, 1 |
| holding 401 to 404 | | the node's boot nonce, a u64 |
| holding 405 to 503 | | words 0 to 98 of the attestation, below |
| holding 504 | | the second part: its version, 1 |
| holding 505 to 508 | | the boot nonce again, the same as 401 to 404 |
| holding 509 to 607 | | words 99 to 197 of the attestation |

The counts in 133 to 135 wrap at 65536. The boot block says how the node started, from the loader's handoff ([signed-boot.md](signed-boot.md)); the simulated node inside the gateway reports the built-in kernel with the version `simulated`. It carries the boot nonce as the telemetry does, so a record read across a restart is never taken for the new start's: the gateway reads the block once for each nonce it sees, and keeps the record only if it names the nonce it asked about. A block of another version, or with a value its register can't hold (a lease state of 3, a state of charge of 1001, a PLC state block the PLC's own map doesn't allow), is refused whole by the gateway rather than read as a guess.

- **A lease is one function code 16 write of all 13 registers.** The node offers it to its controller only when the whole frame has arrived with a good CRC: the line drops a frame with a gap of more than 1.5 characters, a line error or a bad CRC before it gets that far, so a lease is applied whole or not at all, never in part. A lease the controller accepts is answered with the normal response; one it turns down with exception 03, and the reason goes in holding 115. A write of part of the block, of more than the block, or anywhere else gets exception 02 and changes nothing.
- **The telemetry is read with function code 03**, all 36 registers or any part of them; anything outside 100 to 135, the lease block included, gets exception 02. Function code 06 gets exception 01: nothing on the node is written one register at a time.
- **The boot block is read with function code 03**, all 27 registers or any part, and a write to it gets exception 02.
- **A restart is one function code 16 write of all 5 registers at 300.** If the nonce is the node's current one and 304 holds 0x5253, the node answers with the normal response and then resets: through the reset register the firmware's FADT gives, if it's in I/O space, then the reset control port (0xCF9, 2 then 6), then the keyboard controller's reset (0xFE to port 0x64). Another start's nonce, or another word in 304, gets exception 03 and changes nothing; a write of part of the block gets exception 02. Asking with the nonce means a request made before a restart can't cause a second one. The gateway takes a request from the file `--node-restart` names, which the updater writes ([ota.md](ota.md)), and sends it only if the nonce is the one the node reports now.
- **The attestation block is read in two parts with function code 03**, 104 registers each, since one read can't be longer than 125; any part of it can be read, and a write gets exception 02. Each part carries the boot nonce, so two parts read across a restart are never put together: the gateway drops them, and reads both again for the new start. Its 198 words, split between the parts:

  | Word | What |
  | --- | --- |
  | 0 | the outcome: 0 quoted, 1 no TPM, 2 no nonce on the medium, 3 a step failed ([attestation.md](attestation.md#when-it-fails)) |
  | 1 | the step that failed, 1 to 5, or 0 |
  | 2, 3 | the failure's code, a u32, or 0 |
  | 4 | the quote's length in bytes, at most 192, and 0 unless quoted |
  | 5 to 20 | PCR 7, 32 bytes |
  | 21 to 36 | PCR 12, 32 bytes |
  | 37 to 68 | the attestation key's point, x then y, 64 bytes |
  | 69 to 100 | the quote's signature, r then s, 64 bytes |
  | 101 to 196 | the quote, as the TPM signed it, padded with zeros |
  | 197 | 0 |

  Bytes go two to a register, the first in the high byte. The PCRs are reported whatever the outcome, once the kernel was measured; the key, the signature and the quote only when it was quoted. The gateway refuses the block whole if a part has another version, the parts name different starts, a code or step comes without a failure, the length is over 192, or anything past the quote, or word 197, isn't zero. The node inside the gateway reports no TPM; a node from before the block answers exception 02, which the gateway logs once and doesn't ask again.
- **Broadcasts and other units get no reply** and change nothing. A lease counts only when it's addressed to the node, so the gateway always hears whether it took.
- **Duration from receipt, at the node.** The node counts a lease's duration from its frame's last byte, as the line timed it, not from the end of the silence after it. The gateway relays a lease with the time it held it taken off the duration, rounded down to the millisecond, and doesn't relay one with nothing left, so the relay never stretches a lease ([leases.md](leases.md#how-long-it-holds)).

### Over the PSE's IPC mailbox

On the UP Squared 6000 Edge the node can run on the PSE, and the link can be the host IPC mailbox between the PSE and the x86 (`--node vfio:0000:00:1d.0`). The frames, the registers below and the rules are the same; only the wire differs. `governor_node::link::mailbox` is the format both ends share:

- The block's registers, at the same offsets from both sides: the firmware status at 0x34, the host-to-PSE doorbell at 0x48, the PSE-to-host doorbell at 0x54, the PSE-to-host message at 0x60 and the host-to-PSE message at 0xE0, 128 bytes each way.
- A doorbell holds busy in bit 31, the protocol in bits 13 to 10 (ours is 0xA) and the length in bytes in bits 9 to 0. The sender writes the message, then the doorbell; the receiver reads the message and writes the doorbell back to 0. That a write of 0 clears the busy bit on this block is one of the board's checks.
- One message is one RTU frame, address, PDU and CRC, unchanged, its bytes in the message registers little-endian four to a register. So the CRC still catches a torn read.
- A message with another protocol, or a length no frame has, is cleared unread and counted as dropped. A doorbell that reads as all ones means the device is gone or powered down: it's logged once, and nothing is written back.
- The gateway polls the PSE-to-host doorbell every 2 ms while it waits for a reply. If the PSE hasn't read the last request when the next is due, the next is dropped and the master's timeout handles it as an unanswered request.
- The attestation's parts (213 bytes) don't fit a message, so `--attest` is refused with this wire.

The gateway reaches the block through `vfio-pci` (`crates/gateway/src/node/vfio.rs`): the group and container interface, and `pread` and `pwrite` of four bytes on the device's file at BAR0's offset. Nothing is mapped. Opening the device resets it, so the gateway opens it once, at its start. Before the gateway can open it, the function has to be bound to `vfio-pci`, its IOMMU group given to the gateway's user, and its resets and power-down turned off.

## The node's field bus

On COM2 the node is the master of the RS-485 field bus, with the PLC and the battery's controller at unit IDs of their own (`crates/node/src/field.rs`, rules with no I/O, which the serial layer drives). One request is on the bus at a time. A cycle polls each slave in turn, the PLC first, so its heartbeat, which trips it within 1 s, never waits behind a slow battery:

| Slave | Each cycle, in order |
| --- | --- |
| The PLC | write the heartbeat (holding 0), then read the state block (holding 16 to 19) |
| The battery | write the real and reactive setpoints, then the heartbeat; read the output, the reactive output and the state of charge, as in the table above |

Both heartbeats carry the control loop's step count, not the cycle count, so they stop changing when the control loop stops, whatever the bus does. A cycle starts at most once every 100 ms; one that runs longer is followed at once by the next, with no catching up. At 19200 baud the PLC alone takes about 31 ms on the wire, before its own time to answer, and with the battery a cycle runs past 100 ms, so the field is polled at its own pace, apart from the control step, and telemetry reports the last cycle's length (holding 132).

A slave has 50 ms to answer, from the request's last byte to the end of the reply, and one retry a cycle, all told, not one per request. A slave that misses twice in a cycle counts as down: the rest of its requests that cycle are skipped, and it gets one try, with no retry, in the first cycle that starts 500 ms later. An exception, a reply that doesn't answer the request, a reading that isn't a value and a state block the map doesn't allow also take a slave down. The battery is connected again each time it comes back (its scale factors read, then its enable, gates and write enable written), six requests to a cycle at most, so connecting never makes a cycle longer than polling. A reading counts for 1 s; after that the controller has no state of charge and ramps to 0 W, and the PLC reads as silent.

**The timing budget.** The node works out what a cycle can take before it starts the bus, and refuses a configuration that doesn't fit:

- **On the wire**: each slave's requests with every one counted at its longest, each exchange with its two 3.5-character silences and a 10 ms allowance for the slave to start answering (an allowance, not a measurement).
- **Lost to slaves that stop answering**: the timeout times the tries (the retry plus one) times the slaves. A silent slave can't cost more, because its retries are counted per cycle.
- **The checks**: two worst cycles must fit in the shortest heartbeat timeout on the bus (the PLC's 1 s), since a heartbeat can be written early in one cycle and late in the next; and the timeout must be longer than the longest reply takes to arrive, silence included. The drills also hold the worst cycle to a quarter of the lease's duration.

With SunSpec at 19200 baud 8E1 and the defaults, a cycle is at most 207 ms on the wire plus 200 ms lost, 407 ms in all: under half the PLC's 1 s, and under a quarter of the stand-in host's 6 s lease. The figures are worked out in the tests (`the_budget_at_the_defaults_fits_the_heartbeat_and_the_default_lease`), and a property test drives a battery that answers slowly, loses replies, refuses writes and goes silent, and checks that no cycle runs past the budget and the PLC is never left longer than its heartbeat timeout. The slave that answers later than the allowance but inside the timeout is the case the wire figure doesn't cover, which is why the drills measure the cycle too.

### On the field network

With its field on the network, the node asks the same of each slave, in the same order and under the same timeout, retries and budget, over Modbus TCP on the second Ethernet port ([docs/nic.md](nic.md#the-field-network)). Each slave has its own address and port, and its own unit ID in the MBAP header as on the bus. Each request carries a transaction identifier, one more than the last, and a reply counts only if its identifier and the connection it came on match the request waited for. The budget counts no time on the wire, only the 10 ms allowance for each exchange, so with SunSpec and the defaults a cycle is at most 80 ms plus the same 200 ms lost to slaves that stop answering, 280 ms in all.

## The PLC's trip

The PLC watches the node's heartbeat. When the heartbeat goes stale, or jumps, the PLC trips: it drops the battery controller's enable first, so the controller ramps to 0 kW by itself, then opens the contactor once the measured current has fallen, or after 2 s, whichever comes first, and stays tripped until someone resets it on site. That's fail-safe behavior: it de-energizes, and it doesn't trust the controller it watches. It isn't a certified safety function.

The trip acts through wires, not Modbus writes. On the field bus the PLC is a slave and the node the only master, so the PLC can't command the battery over Modbus, and a protective layer shouldn't depend on messages anyway. On a real site, relay 2 is a wire to the battery controller's enable input, and the current comes from a transducer into a PLC input. On the bench the battery simulator stands in for both over Modbus TCP, reading relay 2 and writing the measured current into a PLC register, labeled simulated. The stand-in fails the way the wire would: a failed or stale read of relay 2 counts as the enable dropped.

### Its states

| State | Relay 1, the contactor | Relay 2, the enable | Leaves on | To |
| --- | --- | --- | --- | --- |
| 0 TRIPPED, latched: the state at power-up and after any PLC reset | open | open | a press of the reset (its edge), with the heartbeat healthy and the feedback open | STARTING |
| 1 STARTING: waits for the contactor's feedback, then a settle time | closed | open | the feedback closed for 200 ms without a break (the 200 ms starts over whenever the feedback opens) | RUNNING |
| | | | a stale heartbeat or one that jumped, or a mismatch: no feedback within 500 ms, or still not RUNNING 1 s after entering STARTING | TRIPPED |
| 2 RUNNING | closed | closed | a stale heartbeat or one that jumped, or a mismatch: the feedback open for 100 ms | STOPPING |
| 3 STOPPING: waits for the current to fall | closed | open | a fresh current reading under the low threshold, or 2 s | TRIPPED |

- **The heartbeat** is healthy when the node has changed it within its timeout (1 s to start) and at least once since power-up, since a timer alone would read healthy for its first period, and its last change wasn't a jump.
- **A beat and a jump.** The PLC takes each change as a step modulo 65536, worked out in DINT: 0 is no change, 1 to 16 is a beat, and anything else is a jump, which clears what it has seen of the heartbeat, so it reads unhealthy until the next beat. The state table does the rest: RUNNING goes to STOPPING, STARTING to TRIPPED, and TRIPPED stays latched, so a jump is a trip and a reset needs a beat after it. A wrap from 65535 to 0, or from 32767 to the INT's -32768, is a step of 1. The first change after power-up has nothing to step from, so it's never a jump, and a node already counting when the PLC powers up is healthy at once. A jump catches two masters writing the register in turn, however close their counts (every other change goes back), a step back, and a node that restarted and began again from 0, whether its old count was below 65520 or above it. That last is only what a restart looks like from the PLC; the trip doesn't detect restarts as such, and the node's seed is none of its business. It's a second guard against two masters: `deploy/pse-build.sh` already keeps the KVM node and a PSE build with a field bus from both starting ([failure-modes.md](failure-modes.md#the-field-bus)). It's on as shipped, as `jump_trip_enabled` declares, and that turns it off ([docs/opta.md](opta.md#the-jump-trip)).
- **Why 16.** The node's counter counts control steps, one every 100 ms (`governor_node::site::PERIOD`), whatever the bus is doing, and its cycles write whatever the count is. Between two values the PLC reads one after the other, the gap is at most its 1 s quiet time, since a longer one makes the heartbeat stale anyway; and each of the two writes carries a count taken at its cycle's start, up to a worst cycle before it lands. So the counter moves at most (1 s + the worst cycle) / 100 ms steps, and one more for the step under way. The node's budget holds two worst cycles inside the 1 s heartbeat timeout, so the worst cycle is 500 ms at most, which gives 15 + 1 = 16; at the defaults, with the PLC and a SunSpec battery both silent, the worst cycle is over 400 ms and the bound 15. The node refuses a bus whose worst cycle would make it more than 16 (`Refused::PlcJump` in `crates/node/src/field.rs`, which node-config refuses too), and a build whose period would leave no room for a beat with no cycle at all doesn't compile. Ten a second and 16 leave a jump of 17 or more to mean something went wrong.
- **The current** is fresh on the same terms: the simulator bumps a counter with every write, and a counter unchanged for 500 ms means the reading is stale. A stale reading is unknown, so STOPPING waits the full 2 s.
- **The contactor's feedback** comes from one of the relay module's contacts, wired back to a PLC input. A mismatch between the command and the feedback (the E-stop pressed, the module unpowered, a contact stuck) trips the PLC and drops relay 2. The simulator reads the feedback, not the command.
- **STARTING is bounded as a whole.** Since the 200 ms settle starts over whenever the feedback opens, a contactor whose feedback keeps bouncing after it first closes would otherwise hold STARTING, with the coil energized, for as long as it bounces. A second TON, on the state itself, trips the PLC if it hasn't reached RUNNING 1 s after entering STARTING. A clean start needs at most 700 ms (the feedback within 500 ms, then 200 ms unbroken), so 1 s leaves room for a bounce or two as the contact settles, and a contactor that keeps chattering is latched out like any other mismatch.
- **The latch** starts tripped after power-on, a program upload or a watchdog reset.
- **The reset** comes only from a local input: on the bench, the Opta's own USER button. It acts on the edge of a press (on the Opta's USER button, the input going FALSE), so a stuck button can't restart anything after a trip, and only while the heartbeat is healthy. Never from the gateway or anything above Level 1.

The timer values are starting points. The Opta's acceptance test (milestone 5b, [docs/opta.md](opta.md#the-acceptance-test)) measures the real timings on the board, with a scope, a logic analyzer or slow-motion video of the relays, not from logs, and this table records what it settles.

- **The low threshold** is under 0.5 A either way: a reading strictly between -5 and 5 tenths of an amp. A reading at the ends of the INT range is never low. Like the timers, it's a starting point.
- **"No feedback within 500 ms"** is the feedback open for 500 ms at a stretch while STARTING, so a feedback that closes and opens again restarts the count, and the 1 s bound on STARTING catches one that keeps doing so.

### How it's written

`plc/governor_plc/pous/programs/trip.st`, in standard IEC 61131-3 Structured Text, with TON as the only function block: a CASE statement over an explicit state. Each TON is called once per scan, before the CASE, with its input computed from the state, and the relays are set after the CASE from the state alone, so each state has exactly one output pattern. The Opta's USER button reads TRUE at rest and FALSE while held, as checked on the board in the editor's debugger, so the program inverts it first, and a press is the input going FALSE. The press's edge is kept with a previous-value BOOL rather than R_TRIG; it starts TRUE, so a button held through a power-up or a program upload has to be released and pressed again. The state is an INT, 0 to 3, rather than an enumerated type, so the number goes out in a register as it is. The program runs as the project's one cyclic task, every 10 ms.

`plc/governor_plc` is an OpenPLC Editor 4.4.0 project for the Arduino Opta, its files as the editor writes them: `project.json` (the task and the program's one instance, and no `CONFIGURATION` in the program; the editor adds that when it builds), `devices/configuration.json` (the board, its I/O mapping and its network), `devices/pin-mapping.json`, `devices/servers/modbus.json` (the Modbus server) and the program. The board, slot and pin entries are from a working Opta project, unchanged. `scripts/plc-check.sh` checks the files against the shapes the editor's own schemas accept, and that every located variable is backed, as the editor's build checks (a bit by a channel in the board's I/O mapping, a `%MW` word by the server's `%MW` count), compiles the program to C++ with STruC++ 0.8.1 the way the editor does (`plc/compile.mjs`; the versions are pinned in [references.md](references.md)), builds that C++ with `plc/harness.cpp` into a library, and `plc/check_trip.py` drives every row of the table above on a stepped clock, scan by scan, writing the button and the feedback as the input bits; `scripts/ci.sh` runs that. The README's [PLC section](../README.md#the-plcs-trip) says how to open, build and upload it in the editor. The trip was first checked with the matiec of OpenPLC v3, which was archived Apr 4, 2026.

### Its registers

Unit 1 on the project's Modbus server, over TCP on port 502 and over RTU on the Opta's RS-485 terminals at 19200 8N1 ([opta.md](opta.md#modbus-rtu-on-the-rs-485-port)), the same map on both. TCP is at the Opta's static address on the field network, 10.98.0.10, with DHCP off, set in the project's network settings (`devices/configuration.json`). The subnet there is 255.255.255.0 and the gateway and DNS are left empty, since the field network has neither; the board firmware passes the subnet only along with a DNS server, so the Opta takes the Arduino library's defaults for the rest, which is still to be confirmed on the board. The server's counts are explicit: 20 `%MW` words and every other count 0, so it publishes holding registers 0 to 19 and no `%QW` ahead of them, and holding register n is `%MWn`; a client gets exception 2 at holding register 20, and there are no input registers. The board's own inputs and relays are wired in the program, one `AT` each, and the status goes out in holding registers rather than input registers, because the editor's build refuses an `%IW` that only the Modbus server backs, and no pin of the Opta's backs these words. Grouped so a write to one block can't touch another:

| Address | Located at | Direction | What |
| --- | --- | --- | --- |
| holding 0 | `%MW0` | in, written by the node | the heartbeat: a counter of the node's control steps, written every cycle with function 16; a change of 1 to 16 modulo 65536, a wrap included, is a beat, and any other change is a jump that trips it ([above](#its-states)) |
| holding 8 | `%MW8` | in, written by the battery simulator | the measured current, in tenths of an amp, signed, simulated |
| holding 9 | `%MW9` | in, written by the battery simulator | the current's counter, bumped with every write |
| holding 16 | `%MW16` | out, read by the node and the simulator | the state number, 0 to 3 |
| holding 17 to 19 | `%MW17` to `%MW19` | out | relay 1, relay 2 and the feedback as read: 1 closed, 0 open |
| none | `%IX0.0` | in, the Opta's USER button | the reset: TRUE at rest, FALSE while held; the program inverts it |
| none | `%IX0.1` | in, the Opta's input I1 | the contactor's feedback contact: TRUE while closed |
| none | `%QX0.0`, `%QX0.1` | out | relay 1 and relay 2, the Opta's O1 and O2 |
| none | `%QX0.2` to `%QX0.7` | out | relays 3 and 4 and LEDs 1 to 4, unused: held off every scan, except relay 4 when the missing-pulse output is turned on ([opta.md](opta.md#the-missing-pulse-output)) |

The input and relay addresses come from that working project's I/O mapping. The USER button's address and polarity are confirmed on the board. I1 and the feedback's wiring were confirmed on the bench on Dec 6, with the build before the button's inversion: the trip started in TRIPPED, and a reset with the heartbeat healthy took it to RUNNING and lit the lamp, which needs the feedback closing on I1. Holding registers 16 to 19 can be written by any client, but the program sets them every scan, so a write lasts at most one scan. The project asks the server for no coils and no discrete inputs. The board firmware sizes those two blocks from the image, which counts the board's own I/O, and on the bench coil 0 and discrete input 0 answer; every output may be writable as a coil too, which the coil 2 probe below settles. So the program sets every output of the board every scan, relays 1 and 2 from the state and the rest off, and a write to any output's coil lasts a scan at most; `plc/check_trip.py` turns each one on between scans and checks that the next scan puts it back. `scripts/plc-check.sh bench` checks the map against the board one address at a time, expecting holding registers 0 to 19, coil 0 and discrete input 0 to answer and exception 2 at holding register 20 and input register 0, and reports any that answer otherwise. The PLC stand-in answers the same: reading a coil or a discrete input gives the board's own outputs and inputs, eight outputs and nine inputs as the project's I/O mapping lists them, and a coil write answers exception 2 until the probe says what the board does. `scripts/plc-check.sh bench --probe-coil-2`, with the field fuse open, writes coil 2 (relay 3, the Opta's O3) on once and reports whether the board refused the write, kept it, or the program cleared it on a following scan. The battery simulator plays its part on them when given `--plc HOST:PORT`: it reads relay 2 as its enable, counting a failed read as the enable off, and writes the current and bumps its counter; `plc/check_trip.py` plays the same part in the compiled checks.

Modbus has no authentication: anything on the field network can write these registers, and OpenPLC's debugger function codes can force any value. The field network is trusted only because it's physically isolated ([the threat model](remote-access.md#the-threat-model)).

## The panel the trip drives

On the bench, the Opta drives a small panel on a DIN rail. The numbers below are from the Arduino Opta datasheet and user manual and the Mean Well GST60A specification, cited in [references.md](references.md):

- **Power.** A Mean Well GST60A24-P1J, 24 V at 2.5 A, into the panel through a screw-terminal DC jack. At 105 to 150% of its rated load it goes into hiccup mode, which limits a short to a few amps, well under the Opta's 10 A contacts. The Opta's reverse-polarity protection covers its inputs, not its supply, so the jack's polarity is checked with a meter before the first power-up.
- **Fuses.** 5×20 mm slow-blow fuses in fuse terminals in the +24 V lead, right after the jack: 1 A for the Opta's own feed and 2 A for the field circuit. The fuses protect the branches and the hiccup mode protects the supply: the hiccup mode starts only at 105 to 150% of the supply's 2.5 A, so an overload on one branch that stays under that (1.5 A on the Opta's 1 A feed, say) is the fuse's to clear, and the supply never sees it as a fault. The fuses also serve as disconnects, and as the external fuse the Opta's datasheet asks for on its relay outputs, which have no short-circuit protection of their own. The 0 V side is a bus of jumpered terminal blocks, not connected to earth.
- **Relay 1, the contactor's stand-in:** a DPDT relay module with a 24 V DC coil (about 0.9 W) and an LED. Its second pole is the feedback contact. A 1N4007 goes across its coil, band to +, so the coil's turn-off spike doesn't arc the Opta's contact; it also slows the release by a few milliseconds, which shows in any timing read through the feedback.
- **Relay 2, the enable:** a 22 mm pilot light (24 V, 20 mA, about 0.48 W), so a trip reads as the light going out, then the relay module clicking off.
- **Minimum load.** Each relay output must switch at least 300 mW (and at least 5 V and 5 mA), the datasheet's minimum switching load. Both loads above clear it.
- **Wear.** The relays are rated for 10 million mechanical operations, which matters only if a spare output later toggles a missing-pulse timer: every 10 s or slower.

Later, a DIN contactor with a 24 V DC coil takes relay 1's place, with an NC E-stop in its coil circuit.
