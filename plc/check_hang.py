#!/usr/bin/env python3
"""Check the hang test's program, as STruC++ compiles it from
plc/hang_test, on the stepped clock of plc/harness.cpp: relay 1 is closed
after the first scan, scans keep finishing for 5 s, and then a scan never
returns.

The program runs in a child process, since the scan that hangs can't be
interrupted: the child prints each finished scan's time and relay 1, and
this waits until no line has come for a few seconds of real time, then
stops the child and judges what it printed. Nothing here says what the
Opta does when its program hangs; that's the hang test on the board
(docs/opta.md).

    .venv/bin/python -I plc/check_hang.py --compiled target/plc/hang-build/libtrip.so

Exits 0 when the program does what the test needs.
"""

import argparse
import ctypes
import os
import subprocess
import sys
import threading
import time
from queue import Empty, Queue

SCAN_MS = 10
SETTLE_MS = 5000
QUIET_S = 3.0  # real time with no finished scan before the child counts as hung
LIMIT_S = 60.0  # real time before the check gives up on the child
RUN_MS = 30000  # program time the child scans for before it stops by itself


def child(path):
    """Scans until a scan doesn't return, or for RUN_MS of program time,
    printing "t_ms relay1" after each."""
    lib = ctypes.CDLL(os.path.abspath(path))
    lib.trip_interval_ms.restype = ctypes.c_ulong
    lib.trip_located_count.restype = ctypes.c_uint
    lib.trip_located_read.restype = ctypes.c_int
    lib.trip_located_read.argtypes = [ctypes.c_uint]
    lib.trip_power_up()
    interval = lib.trip_interval_ms()
    relay1 = None
    area, size, byte, bit = (ctypes.c_uint() for _ in range(4))
    for i in range(lib.trip_located_count()):
        if lib.trip_located_address(i, ctypes.byref(area), ctypes.byref(size), ctypes.byref(byte), ctypes.byref(bit)):
            if (area.value, size.value, byte.value, bit.value) == (1, 0, 0, 0):
                relay1 = i
    if relay1 is None:
        print('no %QX0.0', flush=True)
        return 1
    print(f'interval {interval}', flush=True)
    scans = 0
    while scans * interval < RUN_MS:
        lib.trip_scan()
        scans += 1
        print(f'{scans * interval} {lib.trip_located_read(relay1)}', flush=True)


def judge(lines):
    """What's wrong with the child's output, or None."""
    if not lines or lines[0] != f'interval {SCAN_MS}':
        return f'the program should run every {SCAN_MS} ms; the child said {lines[:1]}'
    scans = [tuple(int(x) for x in line.split()) for line in lines[1:]]
    if not scans:
        return 'no scan finished at all'
    if any(relay != 1 for _, relay in scans):
        first = next(t for t, relay in scans if relay != 1)
        return f'relay 1 read open after the scan at {first} ms'
    last = scans[-1][0]
    if not SETTLE_MS <= last <= SETTLE_MS + 2 * SCAN_MS:
        return f'the last scan to finish was at {last} ms, not within {SETTLE_MS} to {SETTLE_MS + 2 * SCAN_MS} ms'
    return None


def read_lines(stream, queue):
    for line in stream:
        queue.put(line)
    queue.put(None)


def main():
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--compiled', required=True, metavar='LIB', help='the hang test built with plc/harness.cpp')
    p.add_argument('--child', action='store_true', help=argparse.SUPPRESS)
    args = p.parse_args()
    if args.child:
        return child(args.compiled)

    proc = subprocess.Popen([sys.executable, '-I', os.path.abspath(__file__), '--child', '--compiled', args.compiled],
                            stdout=subprocess.PIPE, text=True)
    # A thread reads the child's lines, so the wait for the next one can time out.
    queue = Queue()
    threading.Thread(target=read_lines, args=(proc.stdout, queue), daemon=True).start()
    lines, ended = [], False
    start = time.monotonic()
    try:
        while time.monotonic() - start < LIMIT_S:
            try:
                line = queue.get(timeout=QUIET_S)
            except Empty:
                break
            if line is None:
                ended = True
                break
            lines.append(line.rstrip('\n'))
        hung = not ended and proc.poll() is None
    finally:
        proc.kill()
        proc.wait()
    problem = judge(lines)
    if problem is None and not hung:
        problem = f'the child ended by itself, with status {proc.returncode}'
    if problem is not None:
        print(f'check_hang: FAIL: {problem}')
        return 1
    last_ms = lines[-1].split()[0]
    print(f'check_hang: relay 1 closed from the first scan, scans finished until {last_ms} ms, then one never returned: ok')
    return 0


if __name__ == '__main__':
    sys.exit(main())
