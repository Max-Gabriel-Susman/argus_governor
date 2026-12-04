#!/usr/bin/env python3
"""The bench check for the PLC's trip on the Arduino Opta, over Modbus TCP.

    .venv/bin/python plc/bench.py [--host 10.98.0.10] [--port 502] [--unit 1]

scripts/plc-check.sh bench runs it. It does three things, in order:

1. Checks the register map, one address at a time: holding registers 0 to
   19 must answer, and holding register 20 (the first past the block),
   input register 0, coil 0 and discrete input 0 must each answer
   exception 2, illegal data address, since the project's Modbus server
   publishes 20 %MW words and nothing else (docs/register-map.md). A
   mismatch is reported and the bench goes on; the exit status says
   whether the map matched.
2. Writes the heartbeat, holding register 0, every 100 ms, counting up
   and wrapping at 65535. It is the only thing this tool writes. Enter
   toggles it, so the heartbeat can go stale on purpose and the trip can
   be watched; it starts on.
3. Polls holding registers 0 to 19 and prints each change with the time
   it was seen, the state by name.

Everything printed also goes to a log under target/plc-bench/.

Readings show order, not timing. A line is stamped when this tool's poll
saw the change, up to 100 ms plus a network round trip after the Opta
made it, so the log gives the order of events, not the trip's timings;
the timings are checked on the compiled program, on a stepped clock, by
plc/check_trip.py.

Stop it with Ctrl-C. --duration stops it after that many seconds, and
--map-only after the map check. Needs pymodbus, as pinned in
sim/battery/requirements.txt and installed in .venv/ by scripts/ci.sh.
"""

import argparse
import datetime
import logging
import os
import select
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

HOLDING_COUNT = 20
HEARTBEAT = 0
ILLEGAL_DATA_ADDRESS = 2
PERIOD_S = 0.1

STATES = {0: 'TRIPPED', 1: 'STARTING', 2: 'RUNNING', 3: 'STOPPING'}
NAMES = {
    0: 'heartbeat',
    8: 'current',
    9: 'current count',
    16: 'state',
    17: 'relay 1',
    18: 'relay 2',
    19: 'feedback',
}
NOTE = ('readings show order, not timing: a change is stamped when the poll saw it, '
        'up to 100 ms and a round trip after the Opta made it')

# The map check, in order: what is read, at which address, and whether it
# should answer with a value or with exception 2.
CHECKS = ([('holding register', 'read_holding_registers', a, 'value') for a in range(HOLDING_COUNT)]
          + [('holding register', 'read_holding_registers', HOLDING_COUNT, 'exception 2'),
             ('input register', 'read_input_registers', 0, 'exception 2'),
             ('coil', 'read_coils', 0, 'exception 2'),
             ('discrete input', 'read_discrete_inputs', 0, 'exception 2')])


class Out:
    """Prints a line and writes it to the log, both at once."""

    def __init__(self, log, stream=None):
        self.log = log
        self.stream = stream or sys.stdout
        self.start = time.monotonic()

    def __call__(self, text):
        now = datetime.datetime.now().isoformat(timespec='milliseconds')
        line = f'{now} +{time.monotonic() - self.start:8.3f}s {text}'
        print(line, file=self.stream, flush=True)
        self.log.write(line + '\n')
        self.log.flush()


def ask(client, method, address, unit):
    """One read: ('value', values), ('exception N', None) or ('no answer', why)."""
    from pymodbus.exceptions import ModbusException

    try:
        r = getattr(client, method)(address, count=1, device_id=unit)
    except ModbusException as e:
        return 'no answer', str(e)
    if r.isError():
        return f'exception {getattr(r, "exception_code", "?")}', None
    return 'value', list(getattr(r, 'registers', None) or getattr(r, 'bits', [])[:1])


def check_map(client, unit, out):
    """Runs CHECKS; returns how many didn't answer as expected."""
    bad = 0
    for what, method, address, expect in CHECKS:
        got, detail = ask(client, method, address, unit)
        if got == expect:
            shown = f' ({detail[0]})' if got == 'value' else ''
            out(f'map: {what} {address}: {got}{shown}, as expected')
        else:
            bad += 1
            extra = f' ({detail})' if got == 'no answer' else ''
            out(f'map: {what} {address}: {got}{extra}, expected {expect}  MISMATCH')
    out(f'map: {len(CHECKS) - bad} of {len(CHECKS)} as expected')
    return bad


def describe(address, value):
    name = NAMES.get(address, f'holding register {address}')
    if address == 16:
        return f'{name} {value} {STATES.get(value, "(not a state)")}'
    if address in (17, 18, 19):
        return f'{name} {"closed" if value == 1 else "open" if value == 0 else value}'
    if address == 8:
        signed = value - 65536 if value >= 32768 else value
        return f'{name} {signed} tenths of an amp'
    return f'{name} {value}'


class Bench:
    """The heartbeat and the poll, one tick at a time."""

    def __init__(self, client, unit, out):
        self.client = client
        self.unit = unit
        self.out = out
        self.beating = True
        self.beat = 0
        self.last = None
        self.answering = True

    def toggle(self):
        self.beating = not self.beating
        self.out('heartbeat on' if self.beating else 'heartbeat off: holding register 0 left as it is')

    def tick(self):
        from pymodbus.exceptions import ModbusException

        try:
            if self.beating:
                self.beat = (self.beat + 1) % 65536
                w = self.client.write_register(HEARTBEAT, self.beat, device_id=self.unit)
                if w.isError():
                    self.out(f'heartbeat write: exception {getattr(w, "exception_code", "?")}')
            r = self.client.read_holding_registers(0, count=HOLDING_COUNT, device_id=self.unit)
        except ModbusException as e:
            if self.answering:
                self.out(f'no answer from the Opta ({e})')
            self.answering = False
            return
        if not self.answering:
            self.out('the Opta answers again')
            self.answering = True
        if r.isError():
            self.out(f'poll: exception {getattr(r, "exception_code", "?")}')
            return
        values = list(r.registers)
        if self.last is None:
            self.out('first reading: ' + ', '.join(describe(a, values[a]) for a in sorted(NAMES)))
        else:
            for a in range(HOLDING_COUNT):
                if a == HEARTBEAT and self.beating:
                    continue
                if values[a] != self.last[a]:
                    self.out(f'{describe(a, self.last[a])} -> {describe(a, values[a])}')
        self.last = values


def run(bench, duration, stdin):
    """Ticks every PERIOD_S until Ctrl-C or `duration` seconds; a line on
    `stdin`, when there is one, toggles the heartbeat."""
    end = None if duration is None else time.monotonic() + duration
    nxt = time.monotonic()
    while end is None or time.monotonic() < end:
        bench.tick()
        nxt += PERIOD_S
        while True:
            wait = nxt - time.monotonic()
            if wait <= 0:
                break
            if stdin is None:
                time.sleep(wait)
                break
            ready, _, _ = select.select([stdin], [], [], wait)
            if ready:
                if not stdin.readline():
                    stdin = None
                else:
                    bench.toggle()


def parse_args(argv):
    p = argparse.ArgumentParser(
        description='Check the Opta\'s register map, write the heartbeat and watch the trip.',
        epilog='Readings show order, not timing. See the module docstring for more.')
    p.add_argument('--host', default='10.98.0.10', help='the Opta (default 10.98.0.10)')
    p.add_argument('--port', type=int, default=502, help='Modbus TCP port (default 502)')
    p.add_argument('--unit', type=int, default=1, help='unit id (default 1)')
    p.add_argument('--log-dir', default=os.path.join(ROOT, 'target', 'plc-bench'),
                   help='where the log goes (default target/plc-bench/)')
    p.add_argument('--duration', type=float, help='stop after this many seconds')
    p.add_argument('--map-only', action='store_true', help='stop after the map check')
    return p.parse_args(argv)


def main(argv=None, stdin=sys.stdin):
    args = parse_args(argv)
    from pymodbus.client import ModbusTcpClient

    # pymodbus logs its own retries and traffic; this tool says what matters.
    logging.getLogger('pymodbus').setLevel(logging.CRITICAL)

    os.makedirs(args.log_dir, exist_ok=True)
    name = datetime.datetime.now().strftime('bench-%Y%m%d-%H%M%S.log')
    path = os.path.join(args.log_dir, name)
    with open(path, 'a', encoding='utf-8') as log:
        out = Out(log)
        out(f'bench: {args.host}:{args.port}, unit {args.unit}; logging to {path}')
        out(f'bench: {NOTE}')
        client = ModbusTcpClient(args.host, port=args.port, timeout=1, retries=0)
        if not client.connect():
            out(f'bench: no connection to {args.host}:{args.port}')
            return 1
        try:
            bad = check_map(client, args.unit, out)
            if not args.map_only:
                interactive = stdin is not None and stdin.isatty()
                out('bench: heartbeat on holding register 0 every 100 ms'
                    + ('; Enter toggles it, Ctrl-C stops' if interactive else '; Ctrl-C stops'))
                try:
                    run(Bench(client, args.unit, out), args.duration, stdin if interactive else None)
                except KeyboardInterrupt:
                    pass
                out('bench: stopped')
        finally:
            client.close()
    return 1 if bad else 0


if __name__ == '__main__':
    sys.exit(main())
