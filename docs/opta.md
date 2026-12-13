# The Opta's software

What the Arduino Opta runs beside [the PLC's trip](register-map.md#the-plcs-trip), and how its acceptance test goes. The project is `plc/governor_plc`, for OpenPLC Editor 4.4.0 with the Opta package com.openplc.arduino-industrial 2.2.0. **Built and checked compiled here; nothing on this page has run on the Opta yet.**

## Modbus RTU on the RS-485 port

The project's one Modbus server answers on two transports: TCP at 10.98.0.10, port 502, and RTU on the Opta's RS-485 terminals, both as unit 1, with the same register map. The editor keeps them as one server with two transports, and the board firmware serves one register file to both, so a write over one is read over the other.

The RTU line, as the project sets it:

| Setting | Value | Where |
|---|---|---|
| UART | `Serial2` | the server's `serialPort` in `devices/servers/modbus.json` |
| Speed | 19200 baud | the server's `baudRate` |
| Character | 8 data bits, no parity, 1 stop bit | what the firmware opens the UART at; the server's `parity` says `N` to match |
| Unit | 1 | the server's `slaveId` |
| Driver enable | Arduino pin 56 | the serial screen's RS-485 pin in `devices/configuration.json` |

`Serial2` and pin 56 come from ArduinoCore-mbed's OPTA variant: `RS485_SERIAL_PORT` is `Serial2`, and the transceiver's driver enable, `RS485_DEFAULT_DE_PIN`, is PB_14, which the variant's pin table makes pin 56. The editor's connection stays on USB, so RTU runs on a UART of its own (`MBSERIAL_ON_SECONDARY`) and the editor's debugger is unaffected.

What the editor's Opta target can't do, from reading its baremetal build (`modbus-defines.ts`, `modbus_serial.cpp` and `Baremetal.ino` in OpenPLC Editor 4.4.0):

- **The receiver enable isn't driven.** The firmware drives one pin for direction, high while it sends and low after. The Opta's transceiver also has a receiver enable, `RS485_DEFAULT_RE_PIN`, PB_13 (pin 55), which ArduinoRS485 drives low to listen. Nothing in the editor's build touches pin 55, so the Opta hears requests only if that pin rests low by itself on the board. The acceptance test's first RTU step finds out: a map check over RTU that gets no answers at all, while TCP answers, points here.
- **No parity, and one stop bit.** The editor's schema takes a parity, but the build never passes it to the UART, which opens at 8N1. The Modbus serial line specification's default is even parity, and two stop bits when there's none; 8N1 is outside it, though common. The workstation's side is set to match (`--parity N --stop-bits 1`, the defaults of `plc/bench.py` and `plc/soak.py`). `plc/compile.mjs` refuses a parity other than `N`, since the build would drop it.
- **The direction turnaround waits 3.5 characters** before and after each reply (about 3 ms each at 19200), on top of the UART's flush, so a master's timeout has to allow for that.

`plc/compile.mjs` writes `comms-defines.h` next to its other output: the `//Comms Configuration` block the editor's build should write into `defines.h` for this project, by the rules the editor follows. It's how to check that the editor took the server as the project states it, once the package is installed and the board's screens are the ones it shows:

```
scripts/plc-check.sh                     # here: compiles, and writes target/plc/build/comms-defines.h
scripts/plc-check.sh defines             # after building in the editor: compares its defines.h with that block
```

The comparison finds the `defines.h` under `plc/governor_plc/build/`, or takes a path, and prints any line that differs. A missing `MBSERIAL` line means the editor dropped RTU for this board (it narrows a server's transports to what the board's package says it carries), and a missing `MBSERIAL_TXPIN` means the RS-485 pin didn't reach the build.

## The workstation's udev rules

`plc/udev/70-governor-opta.rules` holds the two rules the workstation needs for the Opta on USB:

- **The bootloader for the user at the seat.** The upload talks to the Opta's bootloader, USB ID 2341:0364, as a USB device rather than a serial port. `TAG+="uaccess"` gives the logged-in user access to it, so an upload needs neither root nor a device anyone can write.
- **ModemManager leaves the Opta alone.** ModemManager probes new serial ports for modems by sending AT commands, which can land in the Opta and hold its port while the editor or the bench tools want it. `ENV{ID_MM_DEVICE_IGNORE}="1"` on 2341:0064, 0164, 0264 and 0364 tells it not to.

The IDs are ArduinoCore-mbed's for the Opta (its `boards.txt`: the upload goes to 0364, and the other three are the running board's serial ports). The file's number puts it before `73-seat-late.rules`, which applies `uaccess`, and ModemManager's `77-mm-` rules, which read the flag. `plc/test_udev.py` parses the rules and matches them against an Opta's ports, its bootloader, other Arduino boards and two USB serial adapters, without udev; `scripts/plc-check.sh` runs it.

On the workstation (prometheus@argus-workstation-iii), once:

```
sudo install -m 644 plc/udev/70-governor-opta.rules /etc/udev/rules.d/
sudo udevadm control --reload
sudo udevadm trigger --subsystem-match=usb --subsystem-match=tty
```

Then unplug the Opta and plug it back in, and check with it running:

```
udevadm info --query=property --name=/dev/ttyACM0 | grep ID_MM_DEVICE_IGNORE   # ID_MM_DEVICE_IGNORE=1
mmcli -L                                                                        # no modem listed for it
```

And in the bootloader (a double press of the Opta's reset button puts it there, or the editor does during an upload): `lsusb -d 2341:0364` names the bus and device, and `getfacl /dev/bus/usb/BUS/DEVICE` shows a `user:prometheus:rw-` line. **Not run on the workstation yet.**

## The missing-pulse output

An optional sign of life for something outside the Opta to watch: with it turned on, relay 4 (the Opta's O4) changes every 10 s for as long as the program scans, whatever the trip's state. A missing-pulse relay on O4, one that drops out when its input stops changing for longer than its setting, then tells a running program from a stopped or stuck one, which the trip can't report about itself. A program stuck in a loop shows why that matters: it leaves the relays as they were.

It's off as shipped, and relay 4 is held off with the other unused outputs. To turn it on, set `pulse_enabled` to `TRUE` in the trip program's declarations (`pulse_enabled : BOOL := TRUE;`), then build and upload. The output changes on the scan after its 10 s timer runs out, and the timer restarts on the scan after that, so the period is 10 s and a scan or two (10.02 s at the 10 ms scan), never shorter. A missing-pulse relay set to 15 to 25 s rides over one late change and drops out after one missed. Nothing reads the pulse back over Modbus; a write to relay 4's coil lasts one scan, as for the other outputs.

`scripts/plc-check.sh` compiles a copy of the project with the pulse on and runs every scenario of `plc/check_trip.py` against it, with the pulse's two: relay 4 changes every 10 s to within two scans, starting 10 s after power-up, through TRIPPED, RUNNING and TRIPPED again, going on, off, on; and a write to it between scans lasts a scan. Without the pulse, one scenario holds relay 4 off for longer than the period, tripped and running.

## The jump trip

The trip's second guard against two masters on the field bus: a heartbeat that jumps trips it as a stale one does ([register-map.md](register-map.md#its-states)). A change of 1 to 16, modulo 65536, is a beat, and any other is a jump, so the node's own wraps, from 32767 to -32768 as the program's INT reads it and from 65535 to 0, are beats, and so is any change the node can make between two of the PLC's reads ([why 16](register-map.md#its-states)). A jump makes the heartbeat unhealthy until its next beat: RUNNING goes to STOPPING, STARTING to TRIPPED, and a reset starts nothing until a beat has come after it.

It's on as shipped, declared the way `pulse_enabled` is. To turn it off, set `jump_trip_enabled` to `FALSE` in the trip program's declarations (`jump_trip_enabled : BOOL := FALSE;`), then build and upload; the trip is then the one where any change is a beat. Turning it off makes sense only if something writes the heartbeat that jumps about, and nothing in this repository does: the node, `plc/bench.py`, `plc/soak.py` and the drills count up by one. `heartbeat_max_step`, the 16, is declared beside it as a constant: nothing writes it, and the node holds its bus to the same number (`PLC_MAX_STEP` in `crates/node/src/field.rs`), so change both or neither.

`scripts/plc-check.sh` runs `plc/check_trip.py`'s scenarios against the program as shipped, with the jump ones: a change of 16 is a beat (across 32767) and 17 a jump; the counter running up through 32767 and through 65535 keeps it RUNNING; a step back of 1 stops it from RUNNING and trips it from STARTING within a scan; a node restarting from 1000 (a step back) and from 40000 (a step forward of 25537) stops it; two counters writing in turn, 300 apart and 5 apart, stop it within a scan of the second's first write, and it ends TRIPPED; the same value written over and over is a stale heartbeat; a reset after a jump and before the next beat starts nothing and one after it does; and a node already counting at 40000 when the PLC powers up reaches RUNNING. It compiles a copy with the jump trip off too, and runs every scenario against it, with three of its own: jumps back, forward and from a restart, two counters writing in turn, and a heartbeat alternating 65535 and 0 all leave it RUNNING. On the board, step 4 of the acceptance test below does the same with `plc/bench.py`'s `s`, `j`, `b` and `w`.

## The hang test

What the Opta's relays do when its program stops scanning. `plc/hang_test` is an editor project of its own, kept apart from the trip so it can't be uploaded by mistake as part of it. Its one program, `hang`, closes relay 1 (the Opta's O1, the contactor's stand-in) from the first scan, scans normally for 5 s so the output is written to the board, and then enters `WHILE TRUE DO END_WHILE;`, a scan that never returns. It has the same board, I/O mapping and Modbus server as the trip.

`scripts/plc-check.sh` compiles it with STruC++ the way it compiles the trip and runs `plc/check_hang.py` on the result: relay 1 reads closed after every scan, scans finish every 10 ms until 5 s, and then one never returns. That checks the program, not the board. What the board does is the test below, and it hasn't been run.

On the bench, with the stand-in relay on O1 and nothing else switched by it (no battery, no contactor):

1. On the workstation, in one terminal, watch the USB bus: `sudo dmesg -w`. A reset of the Opta shows as its serial port going and coming back.
2. In the editor, **File > Open**, then `plc/hang_test`. Build it and upload it as for the trip.
3. In a second terminal, as soon as the upload finishes: `scripts/plc-check.sh bench --map-only`. The board should answer (with exceptions where the trip has registers, since this project has none).
4. Watch O1's LED and the stand-in relay for 5 s: both should come on and stay on.
5. After 10 s, run `scripts/plc-check.sh bench --map-only` again, and once more over RTU through the Waveshare adapter (`scripts/plc-check.sh bench --map-only --rtu /dev/serial/by-id/...`, the adapter's own name there).
6. Keep watching O1 and the `dmesg` terminal for 2 minutes, and note the time of anything that changes.
7. Upload `plc/governor_plc` again, check the editor's console for a DEMO-mode notice, and run `scripts/plc-check.sh bench --map-only`, which should match.

What each outcome means:

- **O1 stays closed, Modbus stops answering, no reset in 2 minutes.** Nothing on the board acts on a program that has stopped: the outputs freeze where they were. A stuck program would then leave the contactor closed and the enable on, and the node couldn't trip it over Modbus. The cover is outside the Opta: the missing-pulse output on O4 driving a missing-pulse relay in the contactor's coil circuit.
- **The board resets.** Something watches the program. Note the time from the hang (5 s after the upload) to the reset. At the reset O1 opens, then closes again on the first scan and the program hangs again, so it cycles; that period is the board's watchdog period.
- **Modbus keeps answering while O1 holds.** The server runs outside the scan. The register values then go stale without saying so, which matters for the node's view of the trip.

Record which it was, with the times, in the checkoff list.

## The acceptance test

Milestone 5b's test of the trip on the board. None of it has been run. The scripts it uses pass against the PLC stand-in in CI (`plc/check_standin.py`, `plc/check_soak.py`), which runs the same compiled program; what they can't show is the board, its firmware and its wiring. Do the steps in order, in one session, and record each result in the checkoff list.

What it needs: the Opta on the field network at 10.98.0.10 with the workstation on that network; the Waveshare USB to RS-485 adapter on the workstation, its A+ to the Opta's RS-485 terminal labeled A, B- to B, and PE to the Opta's RS-485 ground (if nothing answers over RTU, swap A and B, since vendors disagree on the names); the stand-in relay on O1 with its second pole on I1, as in [docs/register-map.md](register-map.md#the-panel-the-trip-drives); no battery and no contactor; the udev rules installed; and something to time the relays (step 8).

1. **The build.** Build `plc/governor_plc` in the editor, then run `scripts/plc-check.sh defines`: it should say the comms block matches. For the soak's relay cycling, build it with the missing-pulse output on ([above](#the-missing-pulse-output)), so relay 4 cycles every 10 s for the whole soak.
2. **The upload, and the console.** Upload, then read the editor's console to the end. It must not show the notice that the application will run in DEMO mode. On Dec 6 it showed the GPLv3 notice instead ("This target does not have a commercial license, therefore your program is running under the GPLv3 terms"), which is expected ([below](#the-license-notice)). Record what it shows.
3. **The map, over both.** `scripts/plc-check.sh bench --map-only`, then `scripts/plc-check.sh bench --map-only --rtu /dev/serial/by-id/...` with the adapter's name. Each should end `map: 24 of 24 as expected`. This is the check that passes on the stand-in.
4. **A start in TRIPPED.** Switch the Opta's 24 V off and on. Run `scripts/plc-check.sh bench`, which writes the heartbeat: its first reading should be state 0 TRIPPED with both relays open, and it should stay there with a healthy heartbeat until a press of USER. Press USER: STARTING, then RUNNING about 200 ms after the feedback closes. Then the jump trip. Type `s` and Enter, which makes the next write 16 ahead of the last: it should stay RUNNING. Type `w` and Enter, which counts up 16 a write until the counter is near 32767, then by 1 through the wrap (up to 3.5 minutes from a fresh start; the bench prints when it counts by 1 again): it should stay RUNNING through it. Type `j` and Enter, a write 17 ahead: STOPPING at once, then TRIPPED 2 s later. Press USER: STARTING, then RUNNING, since the bench has beaten since. Type `b` and Enter, a write 1 back: STOPPING, then TRIPPED. Press USER again to bring it back to RUNNING. (The soak in step 7 rides through both wraps, 32767 about 55 minutes in and 65535 at about 1 hour 49 minutes. A press after a jump and before the next beat starting nothing is checked on the compiled program; by hand, 100 ms is too short to catch.) Stop the bench with Ctrl-C.
5. **The console after a reboot, and the debugger.** With the Opta just restarted in step 4, wait for it to finish starting up (the debugger can't connect before), then connect the editor's debugger over USB (RTU on `/dev/ttyACM0`, the project's communication port), and read the console again for a DEMO-mode notice. Then, with `scripts/plc-check.sh bench` writing the heartbeat, watch `state`, `reset_button`, `feedback_contact`, `relay1` and `relay2` live while you press USER: they should follow the same path as the bench's readings, TRIPPED to STARTING to RUNNING. Force `feedback_contact` to FALSE while RUNNING: STOPPING, then TRIPPED 2 s later, as in step 6. Remove the force, and press USER to bring it back to RUNNING. Force only inputs: a forced relay overrides the trip's own outputs, and so its protective limits. Remove every force and disconnect the debugger before step 6, as the editor stays disconnected during drills ([docs/remote-access.md](remote-access.md#the-threat-model)).
6. **A feedback mismatch.** With `scripts/plc-check.sh bench` running and the trip RUNNING, pull I1's wire for a second: STOPPING, then TRIPPED 2 s later (nothing writes the current, so STOPPING waits the full 2 s). Put the wire back; it stays TRIPPED. Then, while TRIPPED, put a jumper across the stand-in's feedback contact, so I1 reads closed with relay 1 open, and press USER: it should stay TRIPPED, since a start needs the feedback open. Remove the jumper.
7. **The soak.** With the trip TRIPPED, start `scripts/plc-check.sh soak --rtu /dev/serial/by-id/...`, and once it prints its token line, press USER so the trip reaches RUNNING. Leave it for the full 2.5 hours, without touching the Opta. It writes the heartbeat over TCP, polls over both, logs the error counts every minute, counts the relays' changes, and checks the token in holding register 1 on every reading, so a reboot anywhere in the run fails it. It should end `soak: passed`. Count relay 4's changes on the board if the soak says coil 3 doesn't answer: about 900 in 2.5 hours. After it ends the heartbeat has stopped, so the trip stops too; that's expected.
8. **The timings.** These are measured on the board, not read from the bench's log, which only gives the order of events to within a poll (100 ms). With a two-channel scope or logic analyzer on the switched sides of O1 and O2 (through a divider where 24 V is past its inputs), or, without one, a phone's slow-motion video of the relay LEDs (240 frames a second gives about 4 ms):
   - **STOPPING's 2 s:** with the trip RUNNING and nothing writing the current, stop the heartbeat (Enter in `scripts/plc-check.sh bench`). O2 opens, then O1 about 2.00 s later, plus a scan or two and the relay's release.
   - **The 500 ms start bound:** take the stand-in's second pole off I1, then press USER with the heartbeat healthy. O1 closes and opens again about 500 ms later, and the trip is TRIPPED.
   - **The 100 ms feedback debounce:** with the trip RUNNING, pull I1's wire. O2 opens about 100 ms after I1 drops (put a channel on I1 for this one).
   - **The heartbeat's 1 s:** this one has no electrical start, since the heartbeat stops in a Modbus message. Read it from the bench's log, the time between `heartbeat off` and the STOPPING line: 1.0 to 1.2 s.

   Record each, and settle the table in [docs/register-map.md](register-map.md#its-states) from them.

The hang test ([above](#the-hang-test)) is a separate upload, and comes after this, since it leaves the board running another program until the trip is uploaded again.

## The license notice

When it uploads to the Opta, the editor prints: "This target does not have a commercial license, therefore your program is running under the GPLv3 terms". It printed that on the bench on Dec 6, and no DEMO-mode notice. By that notice the firmware it builds is under GPLv3 terms: it links the compiled trip with the board runtime from the editor's own sources, which are GPL-3.0. This repository holds the project's files, the Structured Text and its own tools, under Apache-2.0, and no built firmware; anyone who passes a built binary on passes it under GPLv3, with its source.
