#!/usr/bin/env python3
"""Tests for plc/bench.py, against a simulated Opta: a pymodbus server on
loopback with the project's map (holding registers 0 to 19 and nothing
else), so nothing here needs the board.

    .venv/bin/python -I -m unittest discover -s plc -p 'test_*.py'
"""

import asyncio
import contextlib
import io
import json
import logging
import os
import socket
import sys
import tempfile
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import bench  # noqa: E402

READ_HOLDING, WRITE_SINGLE, WRITE_MULTIPLE = 3, 6, 16


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


class SimulatedOpta:
    """Holding registers 0 to 19, as the project's server publishes them, in
    a thread of its own. `extra` adds function codes that answer at address
    0 (a coil, say), to stand in for a map that doesn't match. Every write
    is recorded as (address, values)."""

    def __init__(self, extra=()):
        self.regs = [0] * bench.HOLDING_COUNT
        self.writes = []
        self.extra = set(extra)
        self.port = free_port()
        self.loop = asyncio.new_event_loop()
        self.ready = threading.Event()
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)

    async def action(self, function_code, start_address, address, count, registers, set_values):
        from pymodbus.constants import ExcCodes

        if function_code in self.extra and address == 0:
            registers[address - start_address:address - start_address + count] = [1] * count
            return None
        if function_code not in (READ_HOLDING, WRITE_SINGLE, WRITE_MULTIPLE):
            return ExcCodes.ILLEGAL_ADDRESS
        if address + count > bench.HOLDING_COUNT:
            return ExcCodes.ILLEGAL_ADDRESS
        if set_values is None:
            registers[address - start_address:address - start_address + count] = self.regs[address:address + count]
        else:
            self.writes.append((address, [int(v) for v in set_values]))
            self.regs[address:address + count] = [int(v) for v in set_values]
        return None

    def __enter__(self):
        from pymodbus.server import ModbusTcpServer
        from pymodbus.simulator import DataType, SimData, SimDevice

        sim = SimDevice(id=1, simdata=[SimData(address=0, count=32, values=0, datatype=DataType.REGISTERS)],
                        action=self.action)
        self.thread.start()

        async def start():
            self.server = ModbusTcpServer(sim, address=('127.0.0.1', self.port))
            await self.server.serve_forever(background=True)

        asyncio.run_coroutine_threadsafe(start(), self.loop).result(10)
        return self

    def __exit__(self, *exc):
        asyncio.run_coroutine_threadsafe(self.server.shutdown(), self.loop).result(10)
        self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join(10)
        self.loop.close()


class Bench(unittest.TestCase):
    def setUp(self):
        logging.getLogger('pymodbus').setLevel(logging.CRITICAL)
        self.logs = tempfile.TemporaryDirectory()
        self.addCleanup(self.logs.cleanup)

    def run_bench(self, opta, *more):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = bench.main(['--host', '127.0.0.1', '--port', str(opta.port), '--log-dir', self.logs.name, *more],
                              stdin=None)
        return code, out.getvalue()

    def test_the_map_check_passes_on_a_server_with_the_projects_map(self):
        with SimulatedOpta() as opta:
            code, text = self.run_bench(opta, '--map-only')
        self.assertEqual(code, 0, text)
        self.assertIn(f'map: {len(bench.CHECKS)} of {len(bench.CHECKS)} as expected', text)
        self.assertIn('map: coil 0: exception 2, as expected', text)
        self.assertEqual(opta.writes, [])

    def test_the_map_it_checks_is_the_one_the_projects_modbus_server_publishes(self):
        with open(os.path.join(HERE, 'governor_plc', 'devices', 'servers', 'modbus.json')) as f:
            mapping = json.load(f)['modbusSlaveConfig']['bufferMapping']
        self.assertEqual(mapping, {
            'holdingRegisters': {'qwCount': 0, 'mwCount': bench.HOLDING_COUNT, 'mdCount': 0, 'mlCount': 0},
            'coils': {'qxBits': 0, 'mxBits': 0},
            'discreteInputs': {'ixBits': 0},
            'inputRegisters': {'iwCount': 0},
        })

    def test_a_coil_that_answers_is_a_mismatch_and_fails_the_run(self):
        with SimulatedOpta(extra=[1]) as opta:
            code, text = self.run_bench(opta, '--map-only')
        self.assertEqual(code, 1)
        self.assertIn('map: coil 0: value, expected exception 2  MISMATCH', text)
        self.assertIn(f'map: {len(bench.CHECKS) - 1} of {len(bench.CHECKS)} as expected', text)

    def test_the_heartbeat_is_the_only_write_and_it_counts_up_every_100_ms(self):
        with SimulatedOpta() as opta:
            code, text = self.run_bench(opta, '--duration', '1.05')
        self.assertEqual(code, 0, text)
        self.assertTrue(opta.writes, text)
        self.assertEqual({a for a, _ in opta.writes}, {bench.HEARTBEAT})
        beats = [v[0] for _, v in opta.writes]
        self.assertEqual(beats, list(range(1, len(beats) + 1)))
        self.assertGreaterEqual(len(beats), 9)
        self.assertLessEqual(len(beats), 12)

    def test_a_change_in_the_state_is_printed_with_its_name_and_logged(self):
        with SimulatedOpta() as opta:
            timer = threading.Timer(0.5, lambda: opta.regs.__setitem__(16, 1))
            timer.start()
            code, text = self.run_bench(opta, '--duration', '1.0')
            timer.join()
        self.assertEqual(code, 0, text)
        self.assertIn('state 0 TRIPPED -> state 1 STARTING', text)
        self.assertIn(bench.NOTE, text)
        logs = os.listdir(self.logs.name)
        self.assertEqual(len(logs), 1)
        with open(os.path.join(self.logs.name, logs[0]), encoding='utf-8') as f:
            self.assertIn('state 0 TRIPPED -> state 1 STARTING', f.read())

    def test_toggling_stops_the_heartbeat_and_the_register_is_left_as_it_is(self):
        with SimulatedOpta() as opta:
            out = bench.Out(io.StringIO(), io.StringIO())
            from pymodbus.client import ModbusTcpClient

            client = ModbusTcpClient('127.0.0.1', port=opta.port, timeout=1, retries=0)
            self.assertTrue(client.connect())
            try:
                b = bench.Bench(client, 1, out)
                b.tick()
                b.tick()
                b.toggle()
                b.tick()
                b.tick()
            finally:
                client.close()
        self.assertEqual(opta.writes, [(0, [1]), (0, [2])])
        self.assertEqual(opta.regs[0], 2)

    def test_no_server_is_a_failure_that_says_so(self):
        port = free_port()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = bench.main(['--host', '127.0.0.1', '--port', str(port), '--log-dir', self.logs.name], stdin=None)
        self.assertEqual(code, 1)
        self.assertIn(f'no connection to 127.0.0.1:{port}', out.getvalue())


if __name__ == '__main__':
    unittest.main()
