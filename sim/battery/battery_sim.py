#!/usr/bin/env python3
"""A simulated battery, served over Modbus TCP on loopback.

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
from device import Device, check_fits  # noqa: E402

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


def make_server(device, host, port, clock):
    """The pymodbus server for `device`, not yet listening."""
    from pymodbus.constants import ExcCodes
    from pymodbus.server import ModbusTcpServer
    from pymodbus.simulator import DataType, SimData, SimDevice

    inner = make_action(device, clock)

    async def action(*args):
        code = await inner(*args)
        return None if code is None else ExcCodes(code)

    profile = device.profile
    simdata = [SimData(address=start, count=count, values=0, datatype=DataType.REGISTERS)
               for start, count in sorted(profile.ranges)]
    sim = SimDevice(id=profile.unit_id, simdata=simdata, action=action)
    return ModbusTcpServer(sim, address=(host, port))


async def serve(device, host, port, status_ms, clock=monotonic_ms):
    server = make_server(device, host, port, clock)
    await server.serve_forever(background=True)
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)
    print(f'battery: simulated, profile {device.profile.name}, unit {device.profile.unit_id}, '
          f'listening on {host}:{port}', flush=True)
    try:
        while not stop.is_set():
            print(device.status(clock()), flush=True)
            try:
                await asyncio.wait_for(stop.wait(), status_ms / 1000)
            except asyncio.TimeoutError:
                pass
    finally:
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
    p.add_argument('--listen', type=parse_listen, default=('127.0.0.1', 1502),
                   metavar='HOST:PORT', help='where to listen, loopback only (default 127.0.0.1:1502)')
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
    host, port = args.listen
    device = Device(profile, config, monotonic_ms())
    asyncio.run(serve(device, host, port, args.status_ms))
    return 0


if __name__ == '__main__':
    sys.exit(main())
