#!/usr/bin/env python3
"""A PLC stand-in for the drills: the real trip program behind Modbus.

The program is the one in plc/governor_plc, as STruC++ compiles it and
scripts/plc-check.sh builds it with plc/harness.cpp into
target/plc/build/libtrip.so: not a copy written again in Python. This
loads that library and scans it every 10 ms, the project's task interval,
on the real clock, and serves its registers the way the project's Modbus
server publishes them on the Opta (docs/register-map.md, "The PLC's
trip"): holding registers 0 to 19 are %MW0 to %MW19, and holding register
20 and input registers answer exception 2. Reading coils and discrete
inputs gives the board's own outputs and inputs, as the Opta's firmware
answers them; writing a coil answers exception 2, until the coil 2 probe
on the board says what the Opta does with one. It serves them over Modbus TCP, over Modbus RTU framed on a TCP stream (what
QEMU's `-serial tcp:` gives a guest's COM port), and over Modbus RTU on a
serial line, any of them at once.

The panel around the PLC is simulated, as plc/check_trip.py simulates it:
relay 1 drives a contactor whose feedback contact, the Opta's input I1,
closes a little after relay 1 closes and opens a little after it opens,
unless the E-stop is pressed (the E-stop is in the coil's circuit, so the
contactor drops and the feedback opens) or the contact is set stuck. The
USER button is a reset that someone presses. The heartbeat and the current
come in over Modbus, from the node and the battery simulator, as on the
bench.

    .venv/bin/python -I plc/standin.py --lib target/plc/build/libtrip.so \\
        --tcp 127.0.0.1:1502 --control 127.0.0.1:1600

The control port takes one command a line, for whoever plays the panel (a
drill, or someone at a terminal with `nc`), and answers each with a line
that starts `ok` or `error`:

    press                 the reset: held for 100 ms, then let go
    hold, release         the reset held, or let go
    estop on, estop off   the E-stop pressed, or released
    feedback stuck closed the contact welded closed (and `stuck open`,
                          broken open; `feedback free` follows relay 1 again)
    power-cycle           the PLC powered off and on: the program restarts,
                          tripped, with every register 0
    status                the status line below

It prints a status line every --status-ms (1000 by default), and an event
line at once whenever the state, a relay, the feedback or the panel
changes:

    plc event t_ms=5120 state=STOPPING relay1=1 relay2=0 feedback=1
        heartbeat_age_ms=1010 current=0 current_age_ms=none estop=off

(one line). t_ms is when the scan that made the change ran, counted from
the start on the monotonic clock; heartbeat_age_ms is how long before it
the heartbeat last changed, as a Modbus write put it there, and
current_age_ms the same for the current's counter (none before the first
change). A scan that runs more than one interval after its time is late,
and counted as late_scans in the status line; the scans still each move the
program's clock one interval, so a late stand-in stretches the trip's
timings rather than skipping a scan.

Everything here is simulated. It listens only on loopback addresses, and
runs until stopped with Ctrl-C or SIGTERM. Needs pymodbus, and pyserial for
--rtu-serial, as pinned in sim/battery/requirements.txt.
"""

import argparse
import asyncio
import ipaddress
import os
import signal
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from check_trip import Compiled  # noqa: E402

HOLDING_COUNT = 20
HEARTBEAT, CURRENT, CURRENT_COUNT = 0, 8, 9
ILLEGAL_FUNCTION, ILLEGAL_DATA_ADDRESS = 1, 2
READ_COILS, READ_DISCRETE, READ_HOLDING, READ_INPUT = 1, 2, 3, 4
WRITE_COIL, WRITE_SINGLE, WRITE_COILS, WRITE_MULTIPLE = 5, 6, 15, 16
HOLDING_CODES = {READ_HOLDING, WRITE_SINGLE, WRITE_MULTIPLE}
# Function codes the stand-in answers with exception 2, as for an address
# past a block: input registers, which the board has none of, and coil
# writes, which the board hasn't been seen to take or refuse yet.
EMPTY_BLOCK_CODES = {READ_INPUT, WRITE_COIL, WRITE_COILS}
# Reading coils and discrete inputs: the board's firmware sizes those
# blocks from the board's own I/O, so they answer, though the project's
# server asks for neither.
BIT_CODES = {READ_COILS: 'QX', READ_DISCRETE: 'IX'}


def board_bits():
    """How many coils and discrete inputs the board has, from the project's
    I/O mapping: its digital outputs and inputs."""
    import json

    path = os.path.join(HERE, 'governor_plc', 'devices', 'configuration.json')
    with open(path) as f:
        entries = json.load(f)['vendorScreenData']['io-mapping']['entries']
    kinds = [e['channelType'] for e in entries]
    return {'QX': kinds.count('digitalOutput'), 'IX': kinds.count('digitalInput')}

STATES = {0: 'TRIPPED', 1: 'STARTING', 2: 'RUNNING', 3: 'STOPPING'}
RELEASED, HELD = 1, 0  # the USER button's bit: TRUE at rest, FALSE while held
PRESS_MS = 100

# The located variables the stand-in writes and reads, by address.
BUTTON, FEEDBACK = '%IX0.0', '%IX0.1'
RELAY1, RELAY2 = '%QX0.0', '%QX0.1'
STATE_WORD = '%MW16'


class Panel:
    """The simulated panel: the contactor relay 1 drives, its feedback
    contact on I1, the E-stop in the coil's circuit, and the reset button.

    The feedback closes `close_ms` after the coil is energized (relay 1
    closed and the E-stop released) and opens `open_ms` after it isn't;
    a change back before the delay is up starts it over. Stuck, it reads
    closed or open whatever the coil does."""

    def __init__(self, close_ms=30, open_ms=15):
        self.close_ms = close_ms
        self.open_ms = open_ms
        self.estop = False
        self.stuck = None  # None, 'closed' or 'open'
        self.contact = False
        self.coil = False
        self.coil_since = 0
        self.button = RELEASED
        self.release_at = None

    def drive(self, relay1, now_ms):
        """Relay 1 as the last scan left it, at `now_ms`."""
        coil = bool(relay1) and not self.estop
        if coil != self.coil:
            self.coil = coil
            self.coil_since = now_ms

    def inputs(self, now_ms):
        """The button's bit and the feedback's, as the board reads them
        before a scan at `now_ms`."""
        if self.release_at is not None and now_ms >= self.release_at:
            self.button = RELEASED
            self.release_at = None
        if self.estop and self.coil:
            self.coil = False
            self.coil_since = now_ms
        if self.contact != self.coil:
            delay = self.close_ms if self.coil else self.open_ms
            if now_ms - self.coil_since >= delay:
                self.contact = self.coil
        if self.stuck == 'closed':
            feedback = True
        elif self.stuck == 'open':
            feedback = False
        else:
            feedback = self.contact
        return self.button, feedback

    def press(self, now_ms):
        self.button = HELD
        self.release_at = now_ms + PRESS_MS

    def hold(self):
        self.button = HELD
        self.release_at = None

    def release(self):
        self.button = RELEASED
        self.release_at = None


class StandIn:
    """The compiled program, its 20 %MW words as Modbus sees them, and the
    panel, on a clock in milliseconds that the caller passes in. Not
    thread-safe by itself: serve() holds `lock` around every call."""

    def __init__(self, lib, panel=None, start_ms=0):
        self.plc = Compiled(lib)
        self.interval = self.plc.interval
        self.panel = panel or Panel()
        self.lock = threading.Lock()
        self.words = {}
        for n in range(HOLDING_COUNT):
            address = f'%MW{n}'
            self.words[n] = self.plc.index.get(address)
        self.bit_counts = board_bits()
        self.power_up(start_ms)

    def power_up(self, now_ms):
        """A power-up at `now_ms`: the program at its initial values, every
        word 0, the first scan due now."""
        self.plc.power_up()
        self.scratch = [0] * HOLDING_COUNT  # the words no variable is located at
        self.start_ms = now_ms
        self.next_scan = now_ms
        self.scans = 0
        self.late_scans = 0
        self.last_beat = None
        self.last_count = None
        self.panel.drive(False, now_ms)
        self.last = None
        self.events = []

    # The register image, as the Modbus server reads and writes it.
    def read(self, address, count):
        """Holding registers `address` on: a list of `count` values, or an
        exception code."""
        if address < 0 or count < 1 or address + count > HOLDING_COUNT:
            return ILLEGAL_DATA_ADDRESS
        return [self.word(n) for n in range(address, address + count)]

    def read_bits(self, kind, address, count):
        """Coils (kind 'QX') or discrete inputs ('IX') `address` on, eight
        to a byte as %QX0.0 to %QX0.7, %QX1.0 and so on: a list of `count`
        0s and 1s, or an exception code. A bit no variable is located at
        reads 0."""
        if address < 0 or count < 1 or address + count > self.bit_counts[kind]:
            return ILLEGAL_DATA_ADDRESS
        bits = []
        for n in range(address, address + count):
            i = self.plc.index.get(f'%{kind}{n // 8}.{n % 8}')
            bits.append(1 if i is not None and self.plc.lib.trip_located_read(i) else 0)
        return bits

    def word(self, n):
        i = self.words[n]
        if i is None:
            return self.scratch[n]
        return self.plc.lib.trip_located_read(i) & 0xFFFF

    def write(self, address, values, now_ms):
        """Writes holding registers `address` on, between scans; returns
        None, or an exception code and writes nothing."""
        if address < 0 or not values or address + len(values) > HOLDING_COUNT:
            return ILLEGAL_DATA_ADDRESS
        for n, value in enumerate(values, address):
            value &= 0xFFFF
            if n == HEARTBEAT and value != self.word(n):
                self.last_beat = now_ms
            if n == CURRENT_COUNT and value != self.word(n):
                self.last_count = now_ms
            i = self.words[n]
            if i is None:
                self.scratch[n] = value
            else:
                self.plc.lib.trip_located_write(i, value - 0x10000 if value >= 0x8000 else value)
        return None

    def located(self, address):
        return self.plc.lib.trip_located_read(self.plc.index[address])

    # The scans.
    def run_due(self, now_ms):
        """Runs every scan due by `now_ms`, each at its own time; returns
        the event lines they made."""
        lines = []
        while self.next_scan <= now_ms:
            if now_ms - self.next_scan > self.interval:
                self.late_scans += 1
            lines += self.scan(self.next_scan)
            self.next_scan += self.interval
        return lines

    def scan(self, at_ms):
        button, feedback = self.panel.inputs(at_ms)
        lib, index = self.plc.lib, self.plc.index
        lib.trip_located_write(index[BUTTON], button)
        lib.trip_located_write(index[FEEDBACK], 1 if feedback else 0)
        if not lib.trip_scan():
            raise RuntimeError('the program faulted in a scan')
        self.scans += 1
        relay1 = self.located(RELAY1)
        self.panel.drive(relay1, at_ms)
        seen = (self.located(STATE_WORD), relay1, self.located(RELAY2), 1 if feedback else 0, self.panel.estop)
        if seen != self.last:
            self.last = seen
            return [self.line('plc event', at_ms)]
        return []

    def age(self, since, now_ms):
        return 'none' if since is None else str(now_ms - since)

    def line(self, head, now_ms):
        state, relay1, relay2, feedback, estop = self.last or (self.located(STATE_WORD), 0, 0, 0, self.panel.estop)
        signed = self.word(CURRENT)
        signed = signed - 0x10000 if signed >= 0x8000 else signed
        return (f'{head} t_ms={now_ms - self.start_ms} state={STATES.get(state, state)} relay1={relay1} '
                f'relay2={relay2} feedback={feedback} heartbeat_age_ms={self.age(self.last_beat, now_ms)} '
                f'current={signed} current_age_ms={self.age(self.last_count, now_ms)} '
                f'estop={"on" if estop else "off"}')

    def status(self, now_ms):
        return self.line('plc', now_ms) + f' scans={self.scans} late_scans={self.late_scans}'

    # The panel, from the control port.
    def command(self, text, now_ms):
        """One control line; returns the answer."""
        words = text.split()
        p = self.panel
        if words == ['press']:
            p.press(now_ms)
        elif words == ['hold']:
            p.hold()
        elif words == ['release']:
            p.release()
        elif words in (['estop', 'on'], ['estop', 'off']):
            p.estop = words[1] == 'on'
        elif words in (['feedback', 'stuck', 'closed'], ['feedback', 'stuck', 'open']):
            p.stuck = words[2]
        elif words == ['feedback', 'free']:
            p.stuck = None
        elif words == ['power-cycle']:
            p.release()
            self.power_up(now_ms)
            return 'ok powered up, tripped'
        elif words == ['status']:
            return 'ok ' + self.status(now_ms)
        else:
            return f'error no such command: {text.strip()!r}'
        return 'ok ' + ' '.join(words)


def parse_address(text):
    """`HOST:PORT`, refused unless HOST is a loopback address."""
    host, sep, port = text.rpartition(':')
    if not sep:
        raise argparse.ArgumentTypeError(f'{text!r} is not HOST:PORT')
    host = host.strip('[]')
    try:
        if not ipaddress.ip_address(host).is_loopback:
            raise argparse.ArgumentTypeError(f'{host} is not a loopback address')
        port = int(port)
    except ValueError as e:
        raise argparse.ArgumentTypeError(f'{text!r}: {e}') from e
    if not 0 <= port <= 65535:
        raise argparse.ArgumentTypeError(f'port {port} is out of range')
    return host, port


def monotonic_ms():
    return time.monotonic_ns() // 1_000_000


def make_action(standin, clock):
    """The hook pymodbus calls on every request, on any transport."""
    from pymodbus.constants import ExcCodes

    async def action(function_code, start_address, address, count, registers, set_values):
        if function_code in EMPTY_BLOCK_CODES:
            return ExcCodes.ILLEGAL_ADDRESS
        if function_code in BIT_CODES:
            # For bits, pymodbus passes the bit address and the number of
            # 16-bit registers the request spans, bit (address % 16) of
            # register `address` first. The bit count isn't passed, so the
            # stand-in answers every bit the span holds: a read that starts
            # in the block and runs past its end isn't refused.
            first = address % 16
            span = [address - first + k for k in range(count * 16)]
            with standin.lock:
                kind = BIT_CODES[function_code]
                if address >= standin.bit_counts[kind]:
                    return ExcCodes.ILLEGAL_ADDRESS
                inside = [n for n in span if address <= n < standin.bit_counts[kind]]
                bits = dict(zip(inside, standin.read_bits(kind, inside[0], len(inside))))
            words = [0] * count
            for k, n in enumerate(span):
                if bits.get(n):
                    words[k // 16] |= 1 << (k % 16)
            registers[address - start_address:address - start_address + count] = words
            return None
        if function_code not in HOLDING_CODES:
            return ExcCodes.ILLEGAL_FUNCTION
        with standin.lock:
            if set_values is None:
                result = standin.read(address, count)
            else:
                result = standin.write(address, [int(v) for v in set_values], clock())
        if isinstance(result, int):
            return ExcCodes(result)
        if result is not None:
            registers[address - start_address:address - start_address + count] = result
        return None
    return action


def make_device(standin, unit, clock):
    from pymodbus.simulator import DataType, SimData, SimDevice

    # One block of scratch registers wide enough that every request in the
    # first 32 addresses reaches the action, which answers it; pymodbus
    # answers anything beyond with exception 2 itself.
    return SimDevice(id=unit, simdata=[SimData(address=0, count=32, values=0, datatype=DataType.REGISTERS)],
                     action=make_action(standin, clock))


def answer_own_unit_only(server):
    """Make an RTU `server` stay silent for any unit but its own.

    On a serial line the stand-in may share the bus with other slaves (the
    battery simulator at another unit, in the drills), and the serial line
    specification has a slave answer only its own address: a reply to
    another unit's request would collide with that unit's. pymodbus 3.16's
    simulator core serves an unknown unit from unit 0's device, or fails
    with a device failure, so ignore_missing_devices never comes into play;
    this core raises the exception that setting looks for instead. The
    battery simulator does the same in sim/battery/battery_sim.py."""
    from pymodbus.exceptions import NoSuchIdException

    core = server.context

    class OwnUnitOnly(type(core)):
        def _check(self, device_id):
            if device_id not in self.devices:
                raise NoSuchIdException(f'unit {device_id}')

        async def async_getValues(self, device_id, func_code, address, count=1):
            self._check(device_id)
            return await super().async_getValues(device_id, func_code, address, count)

        async def async_setValues(self, device_id, func_code, address, values):
            self._check(device_id)
            return await super().async_setValues(device_id, func_code, address, values)

    core.__class__ = OwnUnitOnly
    return server


def make_servers(standin, args, clock):
    from pymodbus.framer import FramerType
    from pymodbus.server import ModbusSerialServer, ModbusTcpServer

    servers = []
    for address in args.tcp:
        servers.append((f'Modbus TCP on {address[0]}:{address[1]}',
                        ModbusTcpServer(make_device(standin, args.unit, clock), address=address)))
    for address in args.rtu_tcp:
        servers.append((f'Modbus RTU framed on TCP at {address[0]}:{address[1]}',
                        answer_own_unit_only(ModbusTcpServer(make_device(standin, args.unit, clock),
                                                             address=address, framer=FramerType.RTU,
                                                             ignore_missing_devices=True))))
    for device in args.rtu_serial:
        servers.append((f'Modbus RTU on {device} at {args.baud} {args.data_bits}{args.parity}{args.stop_bits}',
                        answer_own_unit_only(ModbusSerialServer(
                            make_device(standin, args.unit, clock), port=device, baudrate=args.baud,
                            parity=args.parity, stopbits=args.stop_bits, bytesize=args.data_bits,
                            framer=FramerType.RTU, ignore_missing_devices=True))))
    return servers


def scanner(standin, clock, stop, out):
    """The scan thread: wakes every interval and runs the scans due."""
    while not stop.is_set():
        with standin.lock:
            lines = standin.run_due(clock())
            wait = standin.next_scan - clock()
        for line in lines:
            out(line)
        if wait > 0:
            stop.wait(wait / 1000)


async def control(standin, clock, host, port, out):
    async def handle(reader, writer):
        try:
            while True:
                raw = await reader.readline()
                if not raw:
                    break
                text = raw.decode('utf-8', 'replace')
                if not text.strip():
                    continue
                with standin.lock:
                    answer = standin.command(text, clock())
                if not answer.startswith('ok plc '):
                    out(f'plc control: {text.strip()}: {answer}')
                writer.write((answer + '\n').encode())
                await writer.drain()
        except (ConnectionError, asyncio.IncompleteReadError):
            pass
        finally:
            writer.close()
    return await asyncio.start_server(handle, host, port)


async def serve(standin, args, clock=monotonic_ms):
    lock = threading.Lock()

    def out(line):
        with lock:
            print(line, flush=True)

    servers = make_servers(standin, args, clock)
    for _, server in servers:
        await server.serve_forever(background=True)
    ctl = await control(standin, clock, *args.control, out) if args.control else None
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)
    halt = threading.Event()
    thread = threading.Thread(target=scanner, args=(standin, clock, halt, out), daemon=True)
    thread.start()
    out(f'plc: simulated stand-in, the compiled trip program from {args.lib}, unit {args.unit}, '
        f'scanning every {standin.interval} ms')
    for what, _ in servers:
        out(f'plc: serving {what}')
    if ctl:
        out(f'plc: control on {args.control[0]}:{args.control[1]}')
    try:
        while not stop.is_set():
            with standin.lock:
                line = standin.status(clock())
            out(line)
            try:
                await asyncio.wait_for(stop.wait(), args.status_ms / 1000)
            except asyncio.TimeoutError:
                pass
    finally:
        halt.set()
        thread.join(5)
        if ctl:
            ctl.close()
        for _, server in servers:
            await server.shutdown()
    out('plc: stopped')


def build_parser():
    p = argparse.ArgumentParser(
        description=__doc__.split('\n\n')[0],
        epilog=__doc__.split('\n\n', 1)[1],
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--lib', default=os.path.join(os.path.dirname(HERE), 'target', 'plc', 'build', 'libtrip.so'),
                   help='the compiled program, as scripts/plc-check.sh builds it (default '
                        'target/plc/build/libtrip.so)')
    p.add_argument('--tcp', type=parse_address, action='append', default=[], metavar='HOST:PORT',
                   help='serve Modbus TCP here, loopback only; may be given more than once')
    p.add_argument('--rtu-tcp', type=parse_address, action='append', default=[], metavar='HOST:PORT',
                   help='serve Modbus RTU framed on a TCP stream here, loopback only')
    p.add_argument('--rtu-serial', action='append', default=[], metavar='DEVICE',
                   help='serve Modbus RTU on this serial device (needs pyserial)')
    p.add_argument('--baud', type=int, default=19200, help='the serial line\'s speed (default 19200)')
    p.add_argument('--parity', choices='NEO', default='N', help='the serial line\'s parity (default N)')
    p.add_argument('--stop-bits', type=int, choices=(1, 2), default=1, help='stop bits (default 1)')
    p.add_argument('--data-bits', type=int, choices=(7, 8), default=8, help='data bits (default 8)')
    p.add_argument('--unit', type=int, default=1, help='the unit id it answers to (default 1)')
    p.add_argument('--control', type=parse_address, metavar='HOST:PORT',
                   help='the control port, loopback only (see below)')
    p.add_argument('--feedback-close-ms', type=int, default=30,
                   help='how long the feedback takes to close after the coil is energized (default 30)')
    p.add_argument('--feedback-open-ms', type=int, default=15,
                   help='how long the feedback takes to open after it isn\'t (default 15)')
    p.add_argument('--status-ms', type=int, default=1000, help='how often to print the status line (default 1000)')
    return p


def main(argv=None):
    args = build_parser().parse_args(argv)
    if not (args.tcp or args.rtu_tcp or args.rtu_serial):
        print('plc: say at least one of --tcp, --rtu-tcp and --rtu-serial', file=sys.stderr)
        return 2
    if args.status_ms < 1 or not 1 <= args.unit <= 247 or args.feedback_close_ms < 0 or args.feedback_open_ms < 0:
        print('plc: --status-ms must be at least 1, --unit 1 to 247, and the feedback delays 0 or more',
              file=sys.stderr)
        return 2
    if not os.path.isfile(args.lib):
        print(f'plc: no compiled program at {args.lib}: scripts/plc-check.sh builds it', file=sys.stderr)
        return 2
    import logging
    logging.getLogger('pymodbus').setLevel(logging.CRITICAL)
    standin = StandIn(args.lib, Panel(args.feedback_close_ms, args.feedback_open_ms), monotonic_ms())
    asyncio.run(serve(standin, args))
    return 0


if __name__ == '__main__':
    sys.exit(main())
