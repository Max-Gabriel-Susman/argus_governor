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
