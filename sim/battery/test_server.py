#!/usr/bin/env python3
"""Tests for the server: the simulator over Modbus TCP on loopback, read and
written by pymodbus's client, with the simulator on a fake clock so nothing
waits for real time to pass.

    .venv/bin/python -m unittest discover -s sim/battery -v
"""

import argparse
import asyncio
import contextlib
import io
import logging
import os
import socket
import sys
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import battery_sim  # noqa: E402
import regmap  # noqa: E402
from battery import Config  # noqa: E402
from device import Device, check_fits  # noqa: E402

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


class OverRtuOnTcp(unittest.IsolatedAsyncioTestCase):
    """The same device served as Modbus RTU framed on a TCP stream, as the
    node's field bus reaches it through QEMU, at a unit ID of its own."""

    async def asyncSetUp(self):
        from pymodbus import FramerType
        from pymodbus.client import AsyncModbusTcpClient

        self.clock = FakeClock()
        profile = regmap.load(os.path.join(PROFILES, 'sunspec.json'))
        self.device = Device(profile, Config(), self.clock())
        port = free_port()
        self.server = battery_sim.make_server(self.device, '127.0.0.1', port, self.clock, rtu=True, unit=2)
        await self.server.serve_forever(background=True)
        self.addAsyncCleanup(self.server.shutdown)
        self.client = AsyncModbusTcpClient('127.0.0.1', port=port, framer=FramerType.RTU, timeout=0.3,
                                           retries=0)
        self.assertTrue(await self.client.connect(), 'the client could not connect')
        self.addCleanup(self.client.close)

    async def test_the_unit_it_was_given_answers_and_the_profiles_does_not(self):
        # The unanswered read below makes pymodbus log its last frames at
        # error level; the timeout is what this test expects.
        quiet = logging.getLogger('pymodbus')
        level = quiet.level
        quiet.setLevel(logging.CRITICAL)
        self.addCleanup(quiet.setLevel, level)
        p = self.device.profile
        self.assertNotEqual(p.unit_id, 2)
        enable = p.point('enable').address
        r = await self.client.write_registers(enable, [1], device_id=2)
        self.assertFalse(r.isError())
        r = await self.client.read_holding_registers(enable, count=1, device_id=2)
        self.assertEqual(list(r.registers), [1])
        from pymodbus.exceptions import ModbusException
        with self.assertRaises(ModbusException):
            await self.client.read_holding_registers(enable, count=1, device_id=p.unit_id)


def crc16(frame):
    """The Modbus RTU CRC, low byte first, written out here so the test does
    not check pymodbus against itself."""
    crc = 0xFFFF
    for byte in frame:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ 0xA001 if crc & 1 else crc >> 1
    return bytes([crc & 0xFF, crc >> 8])


class OverRtuOnASerialPort(unittest.IsolatedAsyncioTestCase):
    """--rtu-serial on a pseudo-terminal, driven with frames built by hand.

    A pseudo-terminal carries no parity bit, and some kernels refuse to have
    one set on it, so this runs at 8N1; the default of 8E1 is checked on the
    description alone."""

    async def asyncSetUp(self):
        import tty

        self.clock = FakeClock()
        profile = regmap.load(os.path.join(PROFILES, 'sunspec.json'))
        self.device = Device(profile, Config(), self.clock())
        self.master, slave = os.openpty()
        tty.setraw(self.master)
        path = os.ttyname(slave)
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, slave)
        args = battery_sim.build_parser().parse_args(
            ['--profile', os.path.join(PROFILES, 'sunspec.json'), '--rtu-serial', path, '--unit', '3',
             '--parity', 'N'])
        [(what, self.server)] = battery_sim.make_servers(self.device, args, self.clock)
        self.assertEqual(what, f'Modbus RTU on {path} at 19200 8N1')
        await self.server.serve_forever(background=True)
        self.addAsyncCleanup(self.server.shutdown)

    async def exchange(self, request, wait=0.5):
        """Send `request` with its CRC and return what comes back in `wait`."""
        loop = asyncio.get_running_loop()
        os.write(self.master, request + crc16(request))
        got = b''
        deadline = loop.time() + wait
        while loop.time() < deadline:
            await asyncio.sleep(0.02)
            try:
                got += os.read(self.master, 256)
            except BlockingIOError:
                pass
        return got

    async def test_its_unit_answers_and_another_stays_silent(self):
        os.set_blocking(self.master, False)
        enable = self.device.profile.point('enable').address
        address = enable.to_bytes(2, 'big')
        await asyncio.sleep(0.2)
        reply = await self.exchange(bytes([3, 6]) + address + b'\x00\x01')
        self.assertEqual(reply, bytes([3, 6]) + address + b'\x00\x01' + crc16(bytes([3, 6]) + address + b'\x00\x01'))
        read = bytes([3, 3]) + address + b'\x00\x01'
        reply = await self.exchange(read)
        self.assertEqual(reply[:5], bytes([3, 3, 2, 0, 1]))
        self.assertEqual(reply[5:], crc16(reply[:5]))
        self.assertEqual(await self.exchange(bytes([1, 3]) + address + b'\x00\x01'), b'')


def servers_for(argv):
    """What the simulator would serve for `argv`, without serving it."""
    args = battery_sim.build_parser().parse_args(['--profile', os.path.join(PROFILES, 'sunspec.json')] + argv)
    return [what for what, _, _ in battery_sim.listeners(args)]


async def no_serve(*args, **kwargs):
    pass


class CommandLine(unittest.TestCase):
    def test_it_listens_only_on_loopback(self):
        self.assertEqual(battery_sim.parse_listen('127.0.0.1:1502'), ('127.0.0.1', 1502))
        self.assertEqual(battery_sim.parse_listen('[::1]:1502'), ('::1', 1502))
        for bad in ('0.0.0.0:1502', '192.168.1.5:502', 'localhost:1502', '127.0.0.1', '127.0.0.1:70000'):
            with self.assertRaises(argparse.ArgumentTypeError, msg=bad):
                battery_sim.parse_listen(bad)

    def test_modbus_tcp_is_the_default_and_rtu_replaces_it_unless_listen_is_given(self):
        self.assertEqual(servers_for([]), ['Modbus TCP on 127.0.0.1:1502'])
        self.assertEqual(servers_for(['--rtu-tcp', '127.0.0.1:5020']),
                         ['Modbus RTU framed on TCP at 127.0.0.1:5020'])
        self.assertEqual(servers_for(['--rtu-tcp', '127.0.0.1:5020', '--listen', '127.0.0.1:1600']),
                         ['Modbus TCP on 127.0.0.1:1600', 'Modbus RTU framed on TCP at 127.0.0.1:5020'])
        self.assertEqual(servers_for(['--rtu-serial', '/dev/ttyS1']),
                         ['Modbus RTU on /dev/ttyS1 at 19200 8E1'])
        self.assertEqual(servers_for(['--rtu-serial', '/dev/ttyS1', '--baud', '9600', '--parity', 'N',
                                      '--stop-bits', '2']),
                         ['Modbus RTU on /dev/ttyS1 at 9600 8N2'])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            servers_for(['--rtu-tcp', '10.0.0.5:5020'])

    def test_a_unit_outside_1_to_247_exits_with_status_2(self):
        err = io.StringIO()
        for unit in ('0', '248'):
            with contextlib.redirect_stderr(err), mock.patch.object(battery_sim, 'serve', no_serve):
                self.assertEqual(battery_sim.main(['--profile', os.path.join(PROFILES, 'sunspec.json'),
                                                   '--unit', unit]), 2)
        self.assertIn('--unit', err.getvalue())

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

    def test_a_setting_the_profile_cannot_show_exits_with_status_2(self):
        sunspec = os.path.join(PROFILES, 'sunspec.json')
        awkward = os.path.join(PROFILES, 'vendor-awkward.json')
        for profile, option, value, point in (
                (sunspec, '--capacity-wh', '100000', 'wh_rating'),
                (sunspec, '--heartbeat-timeout-ms', '70000', 'heartbeat_timeout_ms'),
                (sunspec, '--w-max', '40000', 'point w '),
                (sunspec, '--var-max', '40000', 'point var '),
                (awkward, '--heartbeat-timeout-ms', '70000', 'heartbeat_timeout_ms'),
                # 700 kWh is 70000 tens of watt-hours, past uint16.
                (awkward, '--capacity-wh', '700000', 'wh_rating')):
            err = io.StringIO()
            # Were it to start, it would serve until stopped: don't.
            with contextlib.redirect_stderr(err), mock.patch.object(battery_sim, 'serve', no_serve):
                self.assertEqual(battery_sim.main(['--profile', profile, option, value]), 2,
                                 msg=f'{profile} {option} {value}')
            self.assertIn(f'{option} {value}', err.getvalue())
            self.assertIn(point, err.getvalue())

    def test_a_dc_current_or_charge_rating_the_profile_cannot_show_is_refused(self):
        # In milliamps and milliamp-hours, the most these can show is 32.767 A
        # and 65.534 Ah: 13 kW and 26 kWh at the bank's 400 V.
        tight = regmap.Profile({
            'name': 'tight', 'unit_id': 1, 'word_order': 'high_first',
            'ranges': [{'start': 0, 'count': 2}],
            'points': [{'point': 'a_dc', 'address': 0, 'type': 'int16', 'sf': -3},
                       {'point': 'ah_rating', 'address': 1, 'type': 'uint16', 'sf': -3}]})
        check_fits(tight, Config(w_max=13_000, capacity_wh=26_000))
        with self.assertRaisesRegex(ValueError, '--w-max 14000 .* point a_dc'):
            check_fits(tight, Config(w_max=14_000, capacity_wh=26_000))
        with self.assertRaisesRegex(ValueError, '--capacity-wh 27000 .* point ah_rating'):
            check_fits(tight, Config(w_max=13_000, capacity_wh=27_000))

    def test_the_largest_settings_each_profile_can_show_are_accepted(self):
        for name, settings in (
                ('sunspec.json', dict(capacity_wh=65534, heartbeat_timeout_ms=65534,
                                      w_max=32767, var_max=32767)),
                ('vendor-awkward.json', dict(capacity_wh=655340, heartbeat_timeout_ms=65534,
                                             w_max=40000, var_max=40000))):
            check_fits(regmap.load(os.path.join(PROFILES, name)), Config(**settings))


class FakePlc:
    """The PLC's 20 holding registers on a pymodbus server, for the link."""

    def __init__(self):
        self.regs = [0] * 20
        self.writes = []

    async def action(self, function_code, start_address, address, count, registers, set_values):
        from pymodbus.constants import ExcCodes

        if function_code not in (3, 6, 16) or address + count > 20:
            return ExcCodes.ILLEGAL_ADDRESS
        if set_values is None:
            registers[address - start_address:address - start_address + count] = self.regs[address:address + count]
        else:
            self.writes.append((address, [int(v) for v in set_values]))
            self.regs[address:address + count] = [int(v) for v in set_values]
        return None


class ThePlcLink(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        from pymodbus.client import AsyncModbusTcpClient
        from pymodbus.server import ModbusTcpServer
        from pymodbus.simulator import DataType, SimData, SimDevice

        self.plc = FakePlc()
        port = free_port()
        sim = SimDevice(id=1, simdata=[SimData(address=0, count=32, values=0, datatype=DataType.REGISTERS)],
                        action=self.plc.action)
        self.server = ModbusTcpServer(sim, address=('127.0.0.1', port))
        await self.server.serve_forever(background=True)
        self.addAsyncCleanup(self.server.shutdown)
        self.client = AsyncModbusTcpClient('127.0.0.1', port=port, timeout=1, retries=0)
        self.assertTrue(await self.client.connect())
        self.addCleanup(self.client.close)
        profile = regmap.load(os.path.join(PROFILES, 'sunspec.json'))
        self.device = Device(profile, Config(), 0)
        b = self.device.battery
        for name, value in (('enable', 1), ('wset_ena', 1), ('wset_mw', 2_000_000)):
            b.set(name, value, 0)
        b.beat(1, 0)
        self.lines = []
        self.link = battery_sim.PlcLink(self.device, self.client, 1, self.lines.append)

    async def test_relay_2_enables_the_battery_and_the_current_goes_to_holding_8_with_its_counter(self):
        self.plc.regs[16:20] = [2, 1, 1, 1]  # RUNNING, both relays closed, the feedback closed
        for t in range(0, 1001, 100):
            self.device.battery.beat(t + 2, t)
            await self.link.step(t)
        self.assertTrue(self.device.battery.plc_enable)
        self.assertEqual(self.device.battery.output_mw, 2_000_000)
        # 2000 W over 400 V is 5 A: 50 tenths, and the counter one up a write.
        self.assertEqual(self.plc.regs[8:10], [50, 11])
        self.assertEqual(self.lines[0], 'battery plc t_ms=0 plc_enable=1 contactor=closed link=ok '
                                        'heartbeat_age_ms=0 output_w=0')

    async def test_a_charging_current_is_negative(self):
        self.device.battery.set('wset_mw', -1_000_000, 0)
        self.plc.regs[16:20] = [2, 1, 1, 1]
        for t in range(0, 1001, 100):
            self.device.battery.beat(t + 2, t)
            await self.link.step(t)
        self.assertEqual(self.plc.regs[8], 0x10000 - 25)

    async def test_relay_2_open_holds_the_battery_and_an_open_contactor_isolates_it(self):
        self.plc.regs[16:20] = [1, 1, 0, 0]  # STARTING: relay 2 open, the feedback still open
        await self.link.step(0)
        self.assertFalse(self.device.battery.plc_enable)
        self.assertTrue(self.device.battery.isolated)
        self.assertIn('plc_enable=0 contactor=open', self.device.status(0))

    async def test_a_failed_read_counts_as_the_enable_off(self):
        self.plc.regs[16:20] = [2, 1, 1, 1]
        await self.link.step(0)
        self.assertTrue(self.device.battery.plc_enable)
        await self.server.shutdown()
        self.client.close()
        await self.link.step(100)
        self.assertFalse(self.device.battery.plc_enable, 'a failed read kept the wire')
        self.assertFalse(self.link.isolated, 'a failed read moved the contactor')
        self.assertIn('link=stale', self.lines[-1])

    def test_the_plc_may_be_anywhere(self):
        self.assertEqual(battery_sim.parse_host_port('10.98.0.10:502'), ('10.98.0.10', 502))
        with self.assertRaises(argparse.ArgumentTypeError):
            battery_sim.parse_host_port('10.98.0.10')


if __name__ == '__main__':
    unittest.main()
