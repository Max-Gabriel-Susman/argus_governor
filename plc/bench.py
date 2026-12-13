#!/usr/bin/env python3
"""The bench check for the PLC's trip on the Arduino Opta, over Modbus TCP
or Modbus RTU.

    .venv/bin/python plc/bench.py [--host 10.98.0.10] [--port 502] [--unit 1]
    .venv/bin/python plc/bench.py --rtu /dev/ttyUSB0 [--baud 19200] [--parity N]

The first talks Modbus TCP to the Opta on the field network; the second
Modbus RTU on its RS-485 port, through a USB adapter on the workstation
(--rtu-tcp HOST:PORT talks RTU framed on a TCP stream instead, which is
how plc/standin.py serves it to a QEMU guest's COM port). Each check below
works the same way on either.

scripts/plc-check.sh bench runs it. By default it does three things, in order:

1. Checks the register map, one address at a time: holding registers 0 to
   19, coil 0 and discrete input 0 must answer, and holding register 20
   (the first past the block) and input register 0 must each answer
   exception 2, illegal data address. The project's Modbus server
   publishes 20 %MW words and nothing else, but the board's firmware sizes
   its coil and discrete input blocks from the board's own I/O, so those
   two answer, as they did on the board (docs/register-map.md). A mismatch
   is reported and the bench goes on; the exit status says whether the map
   matched.
2. Writes the heartbeat, holding register 0, every 100 ms with function
   16, counting up and wrapping at 65535. It is the only thing a default
   run writes. Enter toggles it, so the heartbeat can go stale on purpose
   and the trip can be watched; it starts on. The trip reads a change of
   1 to 16 as a beat and anything else as a jump (docs/register-map.md),
   and four lines move the counter before its next write: s and Enter
   makes that write 16 ahead of the last, the largest beat; j and Enter
   17 ahead, the smallest jump; b and Enter 1 back, a jump; and w and
   Enter counts up 16 a write, every one a beat, until it is close to
   the next wrap, 32767 to 32768 (-32768 as the program's INT reads it)
   or 65535 to 0, then by 1 again, so the trip can be seen to ride
   through the wrap without a wait of up to 55 minutes.
3. Polls holding registers 0 to 19 and prints each change with the time
   it was seen, the state by name.

Everything printed also goes to a log under target/plc-bench/.

Readings show order, not timing. A line is stamped when this tool's poll
saw the change, up to 100 ms plus a network round trip after the Opta
made it, so the log gives the order of events, not the trip's timings;
the timings are checked on the compiled program, on a stepped clock, by
plc/check_trip.py.

Stop it with Ctrl-C. --duration stops it after that many seconds, and
--map-only after the map check.

--probe-coil-2 does none of that, and is the only way this tool writes
anything but the heartbeat. It is for a bench with the field fuse open,
since coil 2 is relay 3, the Opta's O3, which nothing in the program uses
and which it switches off every scan (docs/register-map.md). It reads
coil 2, writes it on once, reads it back at once, 100 ms later and 500 ms
after the write, and says which of three things happened:

- refused: the write answered with an exception, so coil 2 can't be
  written;
- cleared: the write was taken and coil 2 read off by the last read back,
  so the program put it back on a following scan (if it never read on at
  all, the readings can't tell that from a write that never reached the
  output, and the report says so);
- kept: coil 2 still read on 500 ms after the write, so the program isn't
  holding it off. The probe doesn't switch it back, since it writes once.

It exits 0 for refused or cleared and 1 for kept, or when an answer is
missing and it can't tell. Needs pymodbus, and pyserial for --rtu, as
pinned in sim/battery/requirements.txt and installed in .venv/ by
scripts/ci.sh.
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
# The largest change the trip reads as a beat (trip.st's
# heartbeat_max_step), and what s, j and b make the next write.
MAX_STEP = 16
STEPS = {'s': MAX_STEP, 'j': MAX_STEP + 1, 'b': -1}
# w counts up MAX_STEP a write until the counter is this close to the
# last value before the next wrap, then by 1.
WRAP_NEAR = 20
WRAP_LAST = (32767, 65535)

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
# The probe: coil 2 is %QX0.2, relay 3, the Opta's O3. It reads it back at
# these times after the write, in seconds.
PROBE_COIL = 2
PROBE_READS_S = (0.0, 0.1, 0.5)

NOTE = ('readings show order, not timing: a change is stamped when the poll saw it, '
        'up to 100 ms and a round trip after the Opta made it')

# The map check, in order: what is read, at which address, and whether it
# should answer with a value or with exception 2. Coil 0 (relay 1) and
# discrete input 0 (the USER button) answer from the board's own I/O,
# though the project's server asks for neither.
CHECKS = ([('holding register', 'read_holding_registers', a, 'value') for a in range(HOLDING_COUNT)]
          + [('holding register', 'read_holding_registers', HOLDING_COUNT, 'exception 2'),
             ('input register', 'read_input_registers', 0, 'exception 2'),
             ('coil', 'read_coils', 0, 'value'),
             ('discrete input', 'read_discrete_inputs', 0, 'value')])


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
    return 'value', list(getattr(r, 'registers', None) or [int(b) for b in getattr(r, 'bits', [])[:1]])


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
        self.wrap_to = None

    def step_once(self, by):
        """The next write is `by` from the last, modulo 65536."""
        self.beat = (self.beat + by - 1) % 65536
        kind = 'a beat' if 1 <= by <= MAX_STEP else 'a jump'
        self.out(f'heartbeat: the next write is {(self.beat + 1) % 65536}, {by:+d} from the last, {kind}')

    def near_wrap(self):
        """Counts up MAX_STEP a write until close to the next wrap."""
        self.wrap_to = next(last for last in WRAP_LAST if last >= self.beat)
        self.out(f'heartbeat: counting up {MAX_STEP} a write to {self.wrap_to - WRAP_NEAR}, '
                 f'then by 1 through the wrap after {self.wrap_to}')

    def command(self, line):
        """A line typed while it runs: s, j and b move the counter before
        its next write, w counts up to near the next wrap, and anything
        else toggles the heartbeat."""
        word = line.strip().lower()
        if word in STEPS:
            self.step_once(STEPS[word])
        elif word == 'w':
            self.near_wrap()
        else:
            self.toggle()

    def toggle(self):
        self.beating = not self.beating
        self.out('heartbeat on' if self.beating else 'heartbeat off: holding register 0 left as it is')

    def tick(self):
        from pymodbus.exceptions import ModbusException

        try:
            if self.beating:
                stride = 1
                if self.wrap_to is not None:
                    if self.wrap_to - self.beat > WRAP_NEAR:
                        stride = min(MAX_STEP, self.wrap_to - WRAP_NEAR - self.beat)
                    else:
                        self.out(f'heartbeat: at {self.beat}, counting by 1 again')
                        self.wrap_to = None
                self.beat = (self.beat + stride) % 65536
                w = self.client.write_registers(HEARTBEAT, [self.beat], device_id=self.unit)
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


def classify(readings):
    """What the read backs after an accepted write say: (verdict, why,
    exit status). `readings` are ask()'s answers, in order."""
    for i, (got, detail) in enumerate(readings, 1):
        if got != 'value':
            extra = f' ({detail})' if got == 'no answer' else ''
            return 'unknown', f'read back {i} got {got}{extra}, so it can\'t tell', 1
    bits = [detail[0] for _, detail in readings]
    if bits[-1]:
        return ('kept', f'coil {PROBE_COIL} still on {PROBE_READS_S[-1] * 1000:.0f} ms after the write, so the '
                'program isn\'t holding it off; it is left on, since the probe writes once', 1)
    if any(bits):
        return ('cleared', f'coil {PROBE_COIL} read on, then off, so the program put it back on a following scan',
                0)
    return ('cleared', f'coil {PROBE_COIL} read off from the first read back on, so either the program put it '
            'back before the first read or the write never reached the output; the readings can\'t tell which',
            0)


def coil(got, detail):
    """ask()'s answer for a coil, as printed."""
    if got == 'value':
        return f'{got} ({"on" if detail[0] else "off"})'
    return f'{got} ({detail})' if got == 'no answer' else got


def probe(client, unit, out, sleep=time.sleep):
    """Writes coil 2 on once and reads it back; returns the exit status."""
    from pymodbus.exceptions import ModbusException

    out(f'probe: coil {PROBE_COIL} before the write: {coil(*ask(client, "read_coils", PROBE_COIL, unit))}')
    out(f'probe: writing coil {PROBE_COIL} on, once')
    try:
        w = client.write_coil(PROBE_COIL, True, device_id=unit)
    except ModbusException as e:
        out(f'probe: unknown: no answer to the write ({e}), so it can\'t tell whether it took')
        return 1
    if w.isError():
        out(f'probe: refused: the write answered exception {getattr(w, "exception_code", "?")}, '
            f'so coil {PROBE_COIL} can\'t be written')
        return 0
    start = time.monotonic()
    readings = []
    for at in PROBE_READS_S:
        wait = start + at - time.monotonic()
        if wait > 0:
            sleep(wait)
        readings.append(ask(client, 'read_coils', PROBE_COIL, unit))
        out(f'probe: read back {len(readings)}, {at * 1000:.0f} ms after the write: {coil(*readings[-1])}')
    verdict, why, code = classify(readings)
    out(f'probe: {verdict}: the write was taken, and {why}')
    return code


def run(bench, duration, stdin):
    """Ticks every PERIOD_S until Ctrl-C or `duration` seconds; a line on
    `stdin`, when there is one, is a command: Bench.command."""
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
                line = stdin.readline()
                if not line:
                    stdin = None
                else:
                    bench.command(line)


def parse_host_port(text):
    host, sep, port = text.rpartition(':')
    if not sep or not port.isdigit() or not 0 < int(port) < 65536:
        raise argparse.ArgumentTypeError(f'{text!r} is not HOST:PORT')
    return host.strip('[]'), int(port)


def add_transport_args(p):
    """The options that pick the transport, shared with plc/soak.py."""
    p.add_argument('--host', default='10.98.0.10', help='the Opta, for Modbus TCP (default 10.98.0.10)')
    p.add_argument('--port', type=int, default=502, help='Modbus TCP port (default 502)')
    p.add_argument('--rtu', metavar='DEVICE', help='talk Modbus RTU on this serial device instead (needs pyserial)')
    p.add_argument('--rtu-tcp', type=parse_host_port, metavar='HOST:PORT',
                   help='talk Modbus RTU framed on a TCP stream instead')
    p.add_argument('--baud', type=int, default=19200, help='the serial line\'s speed, for --rtu (default 19200)')
    p.add_argument('--parity', choices='NEO', default='N', help='its parity (default N)')
    p.add_argument('--stop-bits', type=int, choices=(1, 2), default=1, help='its stop bits (default 1)')
    p.add_argument('--unit', type=int, default=1, help='unit id (default 1)')


def endpoint(args):
    """Where the transport `args` picks connects: HOST:PORT or the device."""
    if args.rtu:
        return args.rtu
    host, port = args.rtu_tcp or (args.host, args.port)
    return f'{host}:{port}'


def describe_transport(args):
    if args.rtu:
        return f'Modbus RTU on {args.rtu} at {args.baud} 8{args.parity}{args.stop_bits}, unit {args.unit}'
    if args.rtu_tcp:
        return f'Modbus RTU framed on TCP at {args.rtu_tcp[0]}:{args.rtu_tcp[1]}, unit {args.unit}'
    return f'Modbus TCP at {args.host}:{args.port}, unit {args.unit}'


def make_client(args, timeout=1):
    """A pymodbus client for the transport `args` picks, not yet connected."""
    from pymodbus.client import ModbusSerialClient, ModbusTcpClient
    from pymodbus.framer import FramerType

    if args.rtu:
        return ModbusSerialClient(args.rtu, framer=FramerType.RTU, baudrate=args.baud, bytesize=8,
                                  parity=args.parity, stopbits=args.stop_bits, timeout=timeout, retries=0)
    if args.rtu_tcp:
        return ModbusTcpClient(args.rtu_tcp[0], port=args.rtu_tcp[1], framer=FramerType.RTU, timeout=timeout,
                               retries=0)
    return ModbusTcpClient(args.host, port=args.port, timeout=timeout, retries=0)


def parse_args(argv):
    p = argparse.ArgumentParser(
        description='Check the Opta\'s register map, write the heartbeat and watch the trip.',
        epilog='Readings show order, not timing. See the module docstring for more.')
    add_transport_args(p)
    p.add_argument('--log-dir', default=os.path.join(ROOT, 'target', 'plc-bench'),
                   help='where the log goes (default target/plc-bench/)')
    p.add_argument('--duration', type=float, help='stop after this many seconds')
    p.add_argument('--map-only', action='store_true', help='stop after the map check')
    p.add_argument('--probe-coil-2', action='store_true',
                   help='instead of the rest, write coil 2 (relay 3, O3) on once, read it back and say whether '
                        'the write was refused, kept or cleared by the program; only with the field fuse open')
    args = p.parse_args(argv)
    if args.rtu and args.rtu_tcp:
        p.error('say --rtu or --rtu-tcp, not both')
    if args.probe_coil_2 and (args.map_only or args.duration is not None):
        p.error('--probe-coil-2 runs on its own, without --map-only or --duration')
    return args


def main(argv=None, stdin=sys.stdin):
    args = parse_args(argv)

    # pymodbus logs its own retries and traffic; this tool says what matters.
    logging.getLogger('pymodbus').setLevel(logging.CRITICAL)

    os.makedirs(args.log_dir, exist_ok=True)
    name = datetime.datetime.now().strftime('bench-%Y%m%d-%H%M%S.log')
    path = os.path.join(args.log_dir, name)
    with open(path, 'a', encoding='utf-8') as log:
        out = Out(log)
        out(f'bench: {describe_transport(args)}; logging to {path}')
        out(f'bench: {NOTE}')
        client = make_client(args)
        if not client.connect():
            out(f'bench: no connection to {endpoint(args)}')
            return 1
        try:
            if args.probe_coil_2:
                out(f'bench: probing coil {PROBE_COIL}, relay 3, the Opta\'s O3; '
                    'only with the field fuse open; no map check and no heartbeat')
                return probe(client, args.unit, out)
            bad = check_map(client, args.unit, out)
            if not args.map_only:
                interactive = stdin is not None and stdin.isatty()
                out('bench: heartbeat on holding register 0 every 100 ms'
                    + ('; Enter toggles it, s steps 16, j jumps 17, b steps back 1, w counts up to near the wrap, Ctrl-C stops' if interactive else '; Ctrl-C stops'))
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
