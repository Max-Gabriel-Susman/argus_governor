#!/usr/bin/env python3
"""Writes a WDAT (Microsoft's Watchdog Action Table) for QEMU's q35 to the
file named on the command line, for the chipset's TCO watchdog, as
governor_platform::wdat's tests build it: 600 ms a count, the countdown in
TCO_TMR, the reload register as its reset, TCO1_CNT's halt bit as its start
and stop, and GCS's NO_REBOOT bit cleared to let it reset the machine. QEMU
takes it with -acpitable file=...; scripts/watchdog-check.sh and
scripts/node-update-drill.sh use it.

With OVMF, q35's PM block is at 0x600 (the FADT's PM timer at 0x608 says
so, which scripts/watchdog-check.sh checks), so the TCO is at 0x660; OVMF
maps ICH9's root complex block at 0xfed1c000, where GCS is at 0x3410.
"""

import struct, sys

TCO = 0x660
RLD, STS2, CNT1, TMR = TCO + 0x00, TCO + 0x06, TCO + 0x08, TCO + 0x12
GCS = 0xFED1C000 + 0x3410
MEMORY, IO = 0, 1
WORD, DWORD = 2, 3
KEEP = 0x80
RESET, GET_CURRENT, GET_COUNTDOWN, SET_COUNTDOWN = 1, 4, 5, 6
GET_RUNNING, SET_RUNNING, SET_STOPPED = 8, 9, 11
SET_REBOOT, GET_STATUS, SET_STATUS = 17, 32, 33
READ_VALUE, READ_COUNTDOWN, WRITE_VALUE, WRITE_COUNTDOWN = 0, 1, 2, 3

def entry(action, instruction, space, width, address, bit, value, mask):
    gas = struct.pack("<BBBBQ", space, 8 << (width - 1), bit, width, address)
    return struct.pack("<BBH", action, instruction, 0) + gas + struct.pack("<II", value, mask)

entries = [
    entry(RESET, WRITE_VALUE, IO, WORD, RLD, 0, 1, 0x3FF),
    entry(GET_CURRENT, READ_COUNTDOWN, IO, WORD, RLD, 0, 0, 0x3FF),
    entry(GET_COUNTDOWN, READ_COUNTDOWN, IO, WORD, TMR, 0, 0, 0x3FF),
    entry(SET_COUNTDOWN, WRITE_COUNTDOWN | KEEP, IO, WORD, TMR, 0, 0, 0x3FF),
    entry(GET_RUNNING, READ_VALUE, IO, WORD, CNT1, 11, 0, 1),
    entry(SET_RUNNING, WRITE_VALUE | KEEP, IO, WORD, CNT1, 11, 0, 1),
    entry(SET_STOPPED, WRITE_VALUE | KEEP, IO, WORD, CNT1, 11, 1, 1),
    entry(GET_STATUS, READ_VALUE, IO, WORD, STS2, 1, 1, 1),
    entry(SET_STATUS, WRITE_VALUE | KEEP, IO, WORD, STS2, 1, 0, 1),
    entry(SET_REBOOT, WRITE_VALUE | KEEP, MEMORY, DWORD, GCS, 5, 0, 1),
]
# Header length, then no PCI location (0xff), the period, the largest and
# smallest counts, ENABLED, and the entries.
body = struct.pack("<IHBBB3xIIIB3xI", 32, 0xFFFF, 0xFF, 0xFF, 0xFF, 600, 0x3FF, 2, 1, len(entries))
body += b"".join(entries)
table = bytearray(b"WDAT" + struct.pack("<IBB", 36 + len(body), 1, 0)
                  + b"ARGUS " + b"GOVERNOR" + struct.pack("<I", 1) + b"TEST" + struct.pack("<I", 1) + body)
table[9] = (-sum(table)) & 0xFF
open(sys.argv[1], "wb").write(table)
