#!/usr/bin/env python3
"""Tests for the server: the simulator over Modbus TCP on loopback, read and
written by pymodbus's client, with the simulator on a fake clock so nothing
waits for real time to pass.

    .venv/bin/python -m unittest discover -s sim/battery -v
"""

import argparse
import contextlib
import io
import os
import socket
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import battery_sim  # noqa: E402
import regmap  # noqa: E402
from battery import Config  # noqa: E402
from device import Device  # noqa: E402

PROFILES = os.path.join(HERE, '..', '..', 'profiles')


class FakeClock:
    def __init__(self):
        self.now_ms = 0

    def __call__(self):
        return self.now_ms


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


class OverTcp(unittest.IsolatedAsyncioTestCase):
    async def start(self, name):
        from pymodbus.client import AsyncModbusTcpClient

        self.clock = FakeClock()
        profile = regmap.load(os.path.join(PROFILES, name))
        self.device = Device(profile, Config(), self.clock())
        port = free_port()
        self.server = battery_sim.make_server(self.device, '127.0.0.1', port, self.clock)
        await self.server.serve_forever(background=True)
        self.addAsyncCleanup(self.server.shutdown)
        self.client = AsyncModbusTcpClient('127.0.0.1', port=port)
        self.assertTrue(await self.client.connect(), 'the client could not connect')
        self.addCleanup(self.client.close)
        self.unit = profile.unit_id

    async def write(self, address, values):
        r = await self.client.write_registers(address, values, device_id=self.unit)
        return getattr(r, 'exception_code', 0) if r.isError() else 0

    async def read(self, address, count):
        r = await self.client.read_holding_registers(address, count=count, device_id=self.unit)
        if r.isError():
            return r.exception_code
        return list(r.registers)

    async def beat(self):
        hb = self.device.profile.point('heartbeat').address
        value = (await self.read(hb, 1))[0]
        self.assertEqual(await self.write(hb, [(value + 1) & 0xFFFF]), 0)

    async def test_a_master_drives_the_sunspec_map_and_the_battery_stops_when_it_does(self):
        await self.start('sunspec.json')
        p = self.device.profile
        for point, value in (('enable', [1]), ('wset_ena', [1]), ('wset', [0, 2000])):
            self.assertEqual(await self.write(p.point(point).address, value), 0, point)
        for t in range(0, 3001, 500):
            self.clock.now_ms = t
            await self.beat()
        w = p.point('w').address
        self.assertEqual(await self.read(w, 1), [2000])
        # The master goes quiet at 3000; 2 s later the battery ramps down by
        # itself, at 2 kW a second.
        self.clock.now_ms = 6000
        self.assertEqual(await self.read(w, 1), [0])

    async def test_the_awkward_map_refuses_a_locked_setpoint_with_an_illegal_value(self):
        await self.start('vendor-awkward.json')
        p = self.device.profile
        wset = p.point('wset').address
        self.assertEqual(await self.write(wset, [100, 0]), regmap.ILLEGAL_VALUE)
        self.assertEqual(await self.write(p.point('write_enable').address, [0x55AA]), 0)
        self.assertEqual(await self.write(wset, [100, 0]), 0)
        self.assertEqual(await self.read(wset, 2), [100, 0])

    async def test_addresses_outside_the_map_answer_with_an_illegal_address(self):
        await self.start('sunspec.json')
        self.assertEqual(await self.read(39990, 4), regmap.ILLEGAL_ADDRESS)
        self.assertEqual(await self.write(40080, [1]), regmap.ILLEGAL_ADDRESS)

    async def test_input_registers_and_coils_are_not_served(self):
        await self.start('sunspec.json')
        r = await self.client.read_input_registers(40000, count=2, device_id=self.unit)
        self.assertTrue(r.isError())
        self.assertEqual(r.exception_code, regmap.ILLEGAL_FUNCTION)
        r = await self.client.read_coils(40000, count=1, device_id=self.unit)
        self.assertTrue(r.isError())


class CommandLine(unittest.TestCase):
    def test_it_listens_only_on_loopback(self):
        self.assertEqual(battery_sim.parse_listen('127.0.0.1:1502'), ('127.0.0.1', 1502))
        self.assertEqual(battery_sim.parse_listen('[::1]:1502'), ('::1', 1502))
        for bad in ('0.0.0.0:1502', '192.168.1.5:502', 'localhost:1502', '127.0.0.1', '127.0.0.1:70000'):
            with self.assertRaises(argparse.ArgumentTypeError, msg=bad):
                battery_sim.parse_listen(bad)

    def test_help_says_it_is_simulated(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            battery_sim.main(['--help'])
        self.assertIn('simulated', out.getvalue())
        self.assertIn('--heartbeat-timeout-ms', out.getvalue())

    def test_a_bad_profile_or_setting_exits_with_status_2(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(battery_sim.main(['--profile', '/nonexistent.json']), 2)
            self.assertEqual(battery_sim.main(['--profile', os.path.join(PROFILES, 'sunspec.json'),
                                               '--soc-permille', '1001']), 2)


if __name__ == '__main__':
    unittest.main()
