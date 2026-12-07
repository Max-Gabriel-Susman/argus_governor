#!/usr/bin/env python3
"""A simulated battery, served over Modbus TCP or Modbus RTU on loopback.

The battery is simulated: an energy store with no losses behind an inverter,
with its controller's controls and its own protective limit, the heartbeat.
Its registers follow a device profile, a JSON file in profiles/: SunSpec's
models 1, 701, 704, 713 and 802 with the project's vendor model, or a
deliberately awkward vendor map. docs/register-map.md describes both.

The master must change the heartbeat register at least once every timeout
(2 s by default). From the moment it hasn't, the battery ramps to 0 W and
0 var by itself, at its own ramp rate, and clears its setpoints once. A
setpoint written after that is kept, and acted on once a beat revives the
battery. Until the first beat, and without the enable, it holds 0 W.

It refuses to start (exit 2) with a capacity, rating or heartbeat timeout
that a point of the profile can't show at its type and scale factor, rather
than serve it held at the type's limit.

Once a second it prints a status line on stdout, for whoever is watching:

    battery t_ms=12000 output_w=3000 output_var=1500 soc_permille=497
        state=running w_zero_age_ms=none var_zero_age_ms=none
        heartbeat_age_ms=80

(one line; t_ms counts from the start, and state is stopped, running or
heartbeat_lost). Once the heartbeat is lost, w_zero_age_ms and
var_zero_age_ms say how long after the last beat each output reached 0,
to the millisecond, worked out from the ramp rather than from when a line
was printed; they're none until it has, and again after a beat.

With --plc HOST:PORT it plays its part on the PLC's registers too, as
docs/register-map.md ("The PLC's trip") says, simulated: every 100 ms it
reads holding registers 16 to 19 there (the state, relay 1, relay 2 and
the contactor's feedback), takes relay 2 as the wire to the controller's
enable input and the feedback as the contactor, and writes the DC current
(the output over the bank's 400 V, in tenths of an amp, positive
discharging) to holding register 8 with its counter, one up each write,
in 9. It fails the way the wire would: a read that fails counts as the
enable off. Each change prints a line:

    battery plc t_ms=12340 plc_enable=0 contactor=closed link=ok
        heartbeat_age_ms=1010 output_w=2980

(one line). The PLC may be anywhere: the Opta on the field network, or
plc/standin.py on loopback.

By default it serves Modbus TCP on 127.0.0.1:1502 (--listen). For the
node's field bus it serves Modbus RTU instead: framed on a TCP stream with
--rtu-tcp HOST:PORT, as QEMU's serial ports carry it, or on a serial device
with --rtu-serial DEVICE (needs pyserial) at --baud, --parity and
--stop-bits, 19200 8E1 by default, RTU's default character. --unit sets the
unit ID it answers to, the profile's by default; a battery sharing a bus
with the PLC needs one of its own. Given an RTU option, it serves Modbus TCP
only if --listen asks for it too.

It listens only on a loopback address, and runs until stopped with Ctrl-C
or SIGTERM.

Needs pymodbus, pinned in sim/battery/requirements.txt:

    python3 -m venv .venv
    .venv/bin/pip install -r sim/battery/requirements.txt
    .venv/bin/python sim/battery/battery_sim.py --profile profiles/sunspec.json
"""

import argparse
import asyncio
import ipaddress
import os
import signal
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import battery  # noqa: E402
import regmap  # noqa: E402
from device import Device, check_fits, current_tenths  # noqa: E402

# The function codes for holding registers: read (3), write one (6) and
# write several (16). The map is all holding registers, as SunSpec's is.
HOLDING = {3, 6, 16}


def parse_listen(text):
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


def parse_host_port(text):
    """`HOST:PORT`, any host: the PLC needn't be on loopback."""
    host, sep, port = text.rpartition(':')
    if not sep or not host or not port.isdigit() or not 0 < int(port) < 65536:
        raise argparse.ArgumentTypeError(f'{text!r} is not HOST:PORT')
    return host.strip('[]'), int(port)


DEFAULT_LISTEN = ('127.0.0.1', 1502)


def monotonic_ms():
    """Milliseconds on the monotonic clock, counted from the first call."""
    start = monotonic_ms.__dict__.setdefault('start', time.monotonic_ns())
    return (time.monotonic_ns() - start) // 1_000_000


def make_action(device, clock):
    """The hook pymodbus calls on every request: the device answers it.
    Returns an exception code, or None after putting the registers read in
    place."""
    async def action(function_code, start_address, address, count, registers, set_values):
        if function_code not in HOLDING:
            return regmap.ILLEGAL_FUNCTION
        now = clock()
        if set_values is None:
            result = device.read(address, count, now)
            if isinstance(result, int):
                return result
            registers[address - start_address:address - start_address + count] = result
            return None
        return device.write(address, [int(v) for v in set_values], now)
    return action


# The PLC's registers, as docs/register-map.md gives them.
PLC_CURRENT = 8
PLC_STATE_BLOCK = 16  # the state, relay 1, relay 2, the feedback
PLC_PERIOD_MS = 100


class PlcLink:
    """The simulator's side of the PLC: one step every PLC_PERIOD_MS. Reads
    the state block, applies relay 2 and the feedback to the battery, and
    writes the current and its counter. A failed read counts as the enable
    off, as docs/register-map.md says a cut wire would, and leaves the
    contactor as last read."""

    def __init__(self, device, client, unit, out):
        self.device = device
        self.client = client
        self.unit = unit
        self.out = out
        self.count = 0
        self.isolated = True  # until the first read: no current flows
        self.shown = None

    async def step(self, now_ms):
        from pymodbus.exceptions import ModbusException

        battery = self.device.battery
        enable = False
        try:
            r = await self.client.read_holding_registers(PLC_STATE_BLOCK, count=4, device_id=self.unit)
            ok = not r.isError() and len(r.registers) == 4
        except (ModbusException, OSError, asyncio.TimeoutError):
            ok = False
        if ok:
            _, _, relay2, feedback = r.registers
            enable = relay2 == 1
            self.isolated = feedback != 1
        battery.plc(enable, self.isolated, now_ms)
        shown = (int(enable), self.isolated, not ok)
        if shown != self.shown:
            self.shown = shown
            age = 'none' if battery.last_beat_ms is None else str(now_ms - battery.last_beat_ms)
            self.out(f'battery plc t_ms={now_ms} plc_enable={int(enable)} '
                     f'contactor={"open" if self.isolated else "closed"} link={"stale" if shown[2] else "ok"} '
                     f'heartbeat_age_ms={age} output_w={regmap.to_raw(battery.output_mw, 0, regmap.MILLI)}')
        self.count = (self.count + 1) & 0xFFFF
        amps = current_tenths(battery.output_mw) & 0xFFFF
        try:
            await self.client.write_registers(PLC_CURRENT, [amps, self.count], device_id=self.unit)
        except (ModbusException, OSError, asyncio.TimeoutError):
            pass


async def run_plc_link(device, host, port, unit, clock, out, stop):
    from pymodbus.client import AsyncModbusTcpClient

    client = AsyncModbusTcpClient(host, port=port, timeout=0.2, retries=0, reconnect_delay=0.1,
                                  reconnect_delay_max=1)
    link = PlcLink(device, client, unit, out)
    try:
        while not stop.is_set():
            if not client.connected:
                try:
                    await asyncio.wait_for(client.connect(), 0.5)
                except (OSError, asyncio.TimeoutError):
                    pass
            started = clock()
            await link.step(started)
            wait = PLC_PERIOD_MS - (clock() - started)
            try:
                await asyncio.wait_for(stop.wait(), max(wait, 0) / 1000)
            except asyncio.TimeoutError:
                pass
    finally:
        client.close()


def make_device(device, clock, unit=None):
    """The pymodbus device for `device`, answering to `unit`, the profile's
    unit ID by default."""
    from pymodbus.constants import ExcCodes
    from pymodbus.simulator import DataType, SimData, SimDevice

    inner = make_action(device, clock)

    async def action(*args):
        code = await inner(*args)
        return None if code is None else ExcCodes(code)

    profile = device.profile
    simdata = [SimData(address=start, count=count, values=0, datatype=DataType.REGISTERS)
               for start, count in sorted(profile.ranges)]
    return SimDevice(id=profile.unit_id if unit is None else unit, simdata=simdata, action=action)


def make_server(device, host, port, clock, rtu=False, unit=None):
    """The pymodbus server for `device` on a TCP port, not yet listening:
    Modbus TCP, or with `rtu` Modbus RTU framed on the stream. Built inside
    a running event loop, as pymodbus requires.

    On RTU a request for another unit gets no answer at all: the line may
    carry other slaves, and the serial line specification has a slave
    answer only its own address. Modbus TCP keeps pymodbus's exception for
    an unknown unit."""
    from pymodbus.framer import FramerType
    from pymodbus.server import ModbusTcpServer

    framer = FramerType.RTU if rtu else FramerType.SOCKET
    server = ModbusTcpServer(make_device(device, clock, unit), address=(host, port), framer=framer,
                             ignore_missing_devices=rtu)
    return answer_own_unit_only(server) if rtu else server


def answer_own_unit_only(server):
    """Make `server` stay silent for any unit but its device's.

    pymodbus 3.16's simulator core serves an unknown unit from unit 0's
    device, and with no unit 0 fails with a device failure, so its
    ignore_missing_devices never comes into play. This core raises the
    exception that setting looks for instead."""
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


def listeners(args):
    """What the options ask to serve, as (description, kind, where), where
    kind is 'tcp', 'rtu-tcp' or 'rtu-serial'. Modbus TCP on the default
    address is served when no option names a listener; an RTU option
    replaces it unless --listen is given too."""
    found = []
    listen = args.listen
    if listen is None and not (args.rtu_tcp or args.rtu_serial):
        listen = DEFAULT_LISTEN
    if listen is not None:
        found.append((f'Modbus TCP on {listen[0]}:{listen[1]}', 'tcp', listen))
    for host, port in args.rtu_tcp:
        found.append((f'Modbus RTU framed on TCP at {host}:{port}', 'rtu-tcp', (host, port)))
    for path in args.rtu_serial:
        found.append((f'Modbus RTU on {path} at {args.baud} 8{args.parity}{args.stop_bits}',
                      'rtu-serial', path))
    return found


def make_servers(device, args, clock):
    """Every server the options ask for, each with what it serves. Call it
    inside a running event loop."""
    from pymodbus.framer import FramerType
    from pymodbus.server import ModbusSerialServer

    servers = []
    for what, kind, where in listeners(args):
        if kind == 'rtu-serial':
            server = answer_own_unit_only(ModbusSerialServer(
                make_device(device, clock, args.unit), port=where, baudrate=args.baud,
                parity=args.parity, stopbits=args.stop_bits, bytesize=8,
                framer=FramerType.RTU, ignore_missing_devices=True))
        else:
            server = make_server(device, *where, clock, rtu=kind == 'rtu-tcp', unit=args.unit)
        servers.append((what, server))
    return servers


async def serve(device, args, status_ms, clock=monotonic_ms, plc=None):
    servers = make_servers(device, args, clock)
    for _, server in servers:
        await server.serve_forever(background=True)
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)
    print(f'battery: simulated, profile {device.profile.name}', flush=True)
    for what, _ in servers:
        print(f'battery: serving {what}', flush=True)
    link = None
    if plc is not None:
        (plc_host, plc_port), plc_unit = plc
        print(f'battery: linked to the PLC at {plc_host}:{plc_port}, unit {plc_unit}: relay 2 is the enable '
              'wire, the feedback the contactor, and the current goes to holding register 8', flush=True)
        link = asyncio.create_task(run_plc_link(device, plc_host, plc_port, plc_unit, clock,
                                                lambda line: print(line, flush=True), stop))
    try:
        while not stop.is_set():
            print(device.status(clock()), flush=True)
            try:
                await asyncio.wait_for(stop.wait(), status_ms / 1000)
            except asyncio.TimeoutError:
                pass
    finally:
        if link is not None:
            await link
        for _, server in servers:
            await server.shutdown()
    print('battery: stopped', flush=True)


def build_parser():
    p = argparse.ArgumentParser(
        description=__doc__.split('\n\n')[0],
        epilog=__doc__.split('\n\n', 1)[1],
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--profile', required=True,
                   help='the device profile, a JSON file (profiles/sunspec.json, '
                        'profiles/vendor-awkward.json)')
    p.add_argument('--listen', type=parse_listen, metavar='HOST:PORT',
                   help='serve Modbus TCP here, loopback only (default 127.0.0.1:1502, unless an RTU '
                        'option is given)')
    p.add_argument('--rtu-tcp', type=parse_listen, action='append', default=[], metavar='HOST:PORT',
                   help='serve Modbus RTU framed on a TCP stream here, loopback only; may be given '
                        'more than once')
    p.add_argument('--rtu-serial', action='append', default=[], metavar='DEVICE',
                   help='serve Modbus RTU on this serial device (needs pyserial)')
    p.add_argument('--baud', type=int, default=19200, help='the serial line\'s speed (default 19200)')
    p.add_argument('--parity', choices='NEO', default='E', help='the serial line\'s parity (default E)')
    p.add_argument('--stop-bits', type=int, choices=(1, 2), default=1, help='stop bits (default 1)')
    p.add_argument('--unit', type=int, help='the unit ID it answers to (default: the profile\'s)')
    d = battery.Config()
    p.add_argument('--capacity-wh', type=int, default=d.capacity_wh,
                   help=f'the energy rating (default {d.capacity_wh})')
    p.add_argument('--soc-permille', type=int, default=d.start_soc_permille,
                   help=f'the state of charge at the start (default {d.start_soc_permille})')
    p.add_argument('--w-max', type=int, default=d.w_max,
                   help=f'the charge and discharge rating in W (default {d.w_max})')
    p.add_argument('--var-max', type=int, default=d.var_max,
                   help=f'the reactive rating in var, either way (default {d.var_max})')
    p.add_argument('--ramp-w-per-s', type=int, default=d.ramp_w_per_s,
                   help=f'the ramp rate, in W a second and var a second (default {d.ramp_w_per_s})')
    p.add_argument('--heartbeat-timeout-ms', type=int, default=d.heartbeat_timeout_ms,
                   help=f'how long the heartbeat may stay unchanged (default {d.heartbeat_timeout_ms})')
    p.add_argument('--status-ms', type=int, default=1000,
                   help='how often to print the status line (default 1000)')
    p.add_argument('--plc', type=parse_host_port, metavar='HOST:PORT',
                   help='play the battery\'s part on the PLC\'s registers there (see below)')
    p.add_argument('--plc-unit', type=int, default=1, help='the PLC\'s unit id (default 1)')
    return p


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        profile = regmap.load(args.profile)
        config = battery.Config(
            capacity_wh=args.capacity_wh, start_soc_permille=args.soc_permille,
            w_max=args.w_max, var_max=args.var_max, ramp_w_per_s=args.ramp_w_per_s,
            heartbeat_timeout_ms=args.heartbeat_timeout_ms).check()
        check_fits(profile, config)
    except (OSError, ValueError) as e:
        print(f'battery: {e}', file=sys.stderr)
        return 2
    if args.status_ms < 1:
        print('battery: --status-ms must be at least 1', file=sys.stderr)
        return 2
    if args.unit is not None and not 1 <= args.unit <= 247:
        print('battery: --unit must be 1 to 247', file=sys.stderr)
        return 2
    import logging
    logging.getLogger('pymodbus').setLevel(logging.CRITICAL)
    device = Device(profile, config, monotonic_ms())
    plc = (args.plc, args.plc_unit) if args.plc else None
    asyncio.run(serve(device, args, args.status_ms, plc=plc))
    return 0


if __name__ == '__main__':
    sys.exit(main())
