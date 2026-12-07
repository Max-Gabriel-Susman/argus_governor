#!/usr/bin/env python3
"""A simulated site: the node's control step in front of the simulated
battery, in one process, simulated.

The rules are the core's own, not a copy: leases go to the core's
controller (governor_core.Controller, built from crates/core by
crates/core-py), which clamps and ramps exactly as the node does, with the
node's own limits (governor_core.site_limits()). This file only carries
numbers between the controller and the battery: on each control step it
reads the battery's state of charge, asks the controller for the output,
and writes the setpoints and a heartbeat to the battery, as the node does
over Modbus. The battery keeps its own controller (battery.py): its ratings
and its heartbeat timeout stay a second layer, as on a real site.

No I/O and no clock of its own, like battery.py: every call takes the time
in milliseconds.

governor_core is a compiled extension. scripts/core-py.sh builds it and
prints the directory it's in; GOVERNOR_CORE_PY names that directory, and
without it this looks in target/python inside the clone. To watch one lease
go through:

    scripts/core-py.sh
    .venv/bin/python sim/battery/node_site.py --setpoint 3000 --duration 6000
"""

import argparse
import importlib
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from battery import Battery, Config  # noqa: E402

CLONE = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def core_directory():
    """Where governor_core should be: GOVERNOR_CORE_PY, or target/python
    under CARGO_TARGET_DIR or the clone's target."""
    named = os.environ.get('GOVERNOR_CORE_PY')
    if named:
        return named
    target = os.environ.get('CARGO_TARGET_DIR') or os.path.join(CLONE, 'target')
    return os.path.join(target, 'python')


def load_core():
    """The governor_core module, or ImportError saying how to build it."""
    directory = core_directory()
    if directory not in sys.path:
        sys.path.insert(0, directory)
    try:
        return importlib.import_module('governor_core')
    except ImportError as e:
        raise ImportError(
            f'governor_core is not in {directory} ({e}); build it with scripts/core-py.sh') from e


class Site:
    """The node's controller in front of a battery. `battery` is a
    battery.Battery; `core` the governor_core module."""

    def __init__(self, core, battery, boot_nonce, now_ms, limits=None):
        self.core = core
        self.battery = battery
        self.controller = core.Controller(
            limits if limits is not None else core.site_limits(),
            issuer=core.SITE_ISSUER,
            max_lease_ms=core.MAX_LEASE_MS,
            boot_nonce=boot_nonce,
            now_ms=now_ms)
        self.beats = 0
        self.now_ms = now_ms
        # The node enables the battery and its setpoints once, and from then
        # on writes only the setpoints and the heartbeat.
        for name in ('enable', 'wset_ena', 'varset_ena'):
            battery.set(name, 1, now_ms)

    def offer(self, sequence, setpoint_w, reactive_var, duration_ms, now_ms,
              issuer=None, boot_nonce=None):
        """Hands a lease to the controller; the primary host's, for this
        boot, unless `issuer` or `boot_nonce` says otherwise. Returns when it
        runs out, or raises governor_core.LeaseRejected."""
        return self.controller.offer(
            issuer=self.core.SITE_ISSUER if issuer is None else issuer,
            boot_nonce=self.controller.boot_nonce if boot_nonce is None else boot_nonce,
            sequence=sequence,
            setpoint_w=setpoint_w,
            reactive_var=reactive_var,
            duration_ms=duration_ms,
            now_ms=now_ms)

    def soc_permille(self):
        b = self.battery
        return b.energy_uj * 1000 // b.capacity_uj

    def step(self, now_ms):
        """One control step at `now_ms`: the battery run up to it, the
        controller's output written to it, and a beat. Returns the output
        commanded, in watts and vars."""
        self.battery.advance(now_ms)
        watts = self.controller.step(now_ms, self.soc_permille())
        var = self.controller.reactive_var
        self.battery.set('wset_mw', watts * 1000, now_ms)
        self.battery.set('varset_mvar', var * 1000, now_ms)
        self.beats = (self.beats + 1) % 65536
        self.battery.beat(self.beats, now_ms)
        self.now_ms = now_ms
        return watts, var

    def run(self, until_ms):
        """Control steps every PERIOD_MS, as the node's loop runs, up to
        `until_ms`."""
        period = self.core.PERIOD_MS
        while self.now_ms + period <= until_ms:
            self.step(self.now_ms + period)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description='One lease through the core and the simulated battery, simulated, '
                    'printed every 500 ms.')
    parser.add_argument('--setpoint', type=int, default=3000, help='watts, positive discharging')
    parser.add_argument('--reactive', type=int, default=0, help='vars, positive injecting')
    parser.add_argument('--duration', type=int, default=6000, help="the lease's milliseconds")
    parser.add_argument('--soc', type=int, default=500, help='the starting state of charge, permille')
    parser.add_argument('--run', type=int, default=12000, help='milliseconds to run')
    args = parser.parse_args(argv)
    core = load_core()
    battery = Battery(Config(start_soc_permille=args.soc), 0)
    site = Site(core, battery, boot_nonce=1, now_ms=0)
    site.offer(1, args.setpoint, args.reactive, args.duration, 0)
    print(f'site limits: {core.site_limits()}')
    while site.now_ms < args.run:
        site.run(site.now_ms + 500)
        status = site.controller.lease_status(site.now_ms)
        print(f'site t_ms={site.now_ms} lease={status[0]} '
              f'commanded_w={site.controller.output_w} commanded_var={site.controller.reactive_var} '
              f'output_w={battery.output_mw // 1000} output_var={battery.output_mvar // 1000} '
              f'soc_permille={site.soc_permille()}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
