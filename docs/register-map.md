# The register map

**Planned. Nothing in this document is built.** The register map will be the contract between the core, the PLC's program and the battery simulator: each follows it, so moving the PLC from OpenPLC's runtime in Docker to the Arduino Opta changes no Rust. The battery's registers will follow SunSpec's IEEE 1547-2018 Modbus profile, and the heartbeat and lease registers will go in a vendor-specific model of the project's own design. Addresses are assigned when the code exists (milestones 3 and 3b). This first part is the PLC's trip, the one state machine at Level 1.

## The PLC's trip

The PLC watches the node's heartbeat. When the heartbeat goes stale, the PLC trips: it drops the battery controller's enable first, so the controller ramps to 0 kW by itself, then opens the contactor once the measured current has fallen, or after 2 s, whichever comes first, and stays tripped until someone resets it on site. That's fail-safe behavior: it de-energizes, and it doesn't trust the controller it watches. It isn't a certified safety function.

The trip acts through wires, not Modbus writes. On the field bus the PLC is a slave and the node the only master, so the PLC can't command the battery over Modbus, and a protective layer shouldn't depend on messages anyway. On a real site, relay 2 is a wire to the battery controller's enable input, and the current comes from a transducer into a PLC input. On the bench the battery simulator stands in for both over Modbus TCP, reading relay 2 and writing the measured current into a PLC register, labeled simulated. The stand-in fails the way the wire would: a failed or stale read of relay 2 counts as the enable dropped.

### Its states

| State | Relay 1, the contactor | Relay 2, the enable | Leaves on | To |
| --- | --- | --- | --- | --- |
| 0 TRIPPED, latched: the state at power-up and after any PLC reset | open | open | the reset input's rising edge, with the heartbeat healthy and the feedback open | STARTING |
| 1 STARTING: waits for the contactor's feedback, then a settle time | closed | open | the feedback closed for 200 ms | RUNNING |
| | | | a stale heartbeat, or a mismatch: no feedback within 500 ms | TRIPPED |
| 2 RUNNING | closed | closed | a stale heartbeat, or a mismatch: the feedback open for 100 ms | STOPPING |
| 3 STOPPING: waits for the current to fall | closed | open | a fresh current reading under the low threshold, or 2 s | TRIPPED |

- **The heartbeat** is healthy when the node has changed it within its timeout (1 s to start) and at least once since power-up, since a timer alone would read healthy for its first period.
- **The current** is fresh on the same terms: the simulator bumps a counter with every write, and a counter unchanged for 500 ms means the reading is stale. A stale reading is unknown, so STOPPING waits the full 2 s.
- **The contactor's feedback** comes from one of the relay module's contacts, wired back to a PLC input. A mismatch between the command and the feedback (the E-stop pressed, the module unpowered, a contact stuck) trips the PLC and drops relay 2. The simulator reads the feedback, not the command.
- **The latch** starts tripped after power-on, a program upload or a watchdog reset.
- **The reset** comes only from a local input: a pushbutton wired to an Opta input, or on the stand-in a register the simulator writes as that wire. It acts on its rising edge, so a stuck button can't restart anything after a trip, and only while the heartbeat is healthy. Never from the gateway or anything above Level 1.

The timer values are starting points. The Opta's acceptance test (milestone 5b) measures the real timings on an input or with a meter, not from logs, and this table records what it settles.

### How it's written

In standard IEC 61131-3 Structured Text, with TON as the only function block: a CASE statement over an explicit state. Each TON is called once per scan, before the CASE, with its input computed from the state, and the relays are set after the CASE from the state alone, so each state has exactly one output pattern. The reset's edge is kept with a previous-value BOOL rather than R_TRIG. The state is an enumerated type if the toolchain compiles one for the Opta, or INT constants 0 to 3 otherwise. One OpenPLC project serves both targets, with the Modbus map entered once.

### Its registers

Grouped so a write to one block can't touch another:

| Block | Direction | What |
| --- | --- | --- |
| The heartbeat | in, written by the node | a counter the node changes every cycle |
| The simulator's readings | in, written by the battery simulator | the measured current and its counter, in a block of their own, away from the heartbeat and the latch |
| The reset, on the stand-in | in, written by the simulator as the pushbutton's wire | the reset input |
| The trip | out, read by the node and the simulator | the state number, relay 1, relay 2 and the contactor's feedback |

The state number goes out in an input register, which clients can't write, if the runtime lets the program write one past the Opta's analog inputs, and otherwise in a holding register the program rewrites every scan.

Modbus has no authentication: anything on the field network can write these registers, the reset among them, and OpenPLC's debugger function codes can force any value. The field network is trusted only because it's physically isolated ([the threat model](remote-access.md#the-threat-model)).

## The panel the trip drives

On the bench, the Opta drives a small panel on a DIN rail. The numbers below are from the Arduino Opta datasheet and user manual and the Mean Well GST60A specification, cited in [references.md](references.md):

- **Power.** A Mean Well GST60A24-P1J, 24 V at 2.5 A, into the panel through a screw-terminal DC jack. At 105 to 150% of its rated load it goes into hiccup mode, which limits a short to a few amps, well under the Opta's 10 A contacts. The Opta's reverse-polarity protection covers its inputs, not its supply, so the jack's polarity is checked with a meter before the first power-up.
- **Fuses.** 5×20 mm slow-blow fuses in fuse terminals in the +24 V lead, right after the jack: 1 A for the Opta's own feed and 2 A for the field circuit. The supply's hiccup mode acts before either fuse would, so they serve as disconnects and branch protection, and as the external fuse the Opta's datasheet asks for on its relay outputs, which have no short-circuit protection of their own. The 0 V side is a bus of jumpered terminal blocks, not connected to earth.
- **Relay 1, the contactor's stand-in:** a DPDT relay module with a 24 V DC coil (about 0.9 W) and an LED. Its second pole is the feedback contact. A 1N4007 goes across its coil, band to +, so the coil's turn-off spike doesn't arc the Opta's contact; it also slows the release by a few milliseconds, which shows in any timing read through the feedback.
- **Relay 2, the enable:** a 22 mm pilot light (24 V, 20 mA, about 0.48 W), so a trip reads as the light going out, then the relay module clicking off.
- **Minimum load.** Each relay output must switch at least 300 mW (and at least 5 V and 5 mA), the datasheet's minimum switching load. Both loads above clear it.
- **Wear.** The relays are rated for 10 million mechanical operations, which matters only if a spare output later toggles a missing-pulse timer: every 10 s or slower.

Later, a DIN contactor with a 24 V DC coil takes relay 1's place, with an NC E-stop in its coil circuit.
