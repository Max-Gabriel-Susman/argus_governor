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
