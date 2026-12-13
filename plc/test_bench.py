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

READ_COILS, READ_DISCRETE, READ_HOLDING, WRITE_COIL, WRITE_SINGLE, WRITE_MULTIPLE = 1, 2, 3, 5, 6, 16
# The board's own outputs and inputs, from the project's I/O mapping: the
# firmware sizes its coil and discrete input blocks from them.
BOARD_BITS = {READ_COILS: 8, READ_DISCRETE: 9}


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


class SimulatedOpta:
    """Holding registers 0 to 19, as the project's server publishes them,
    and the coils and discrete inputs of the board's own I/O, reading off,
    as the Opta answered them on the bench, in a thread of its own.
    `refused` names function codes that answer exception 2 at address 0
    instead (reading coils, say), to stand in for a map that doesn't match.
    Every write is recorded as (address, values).

    `coil2` stands in for the ways the Opta might take the probe's write to
    coil 2: None refuses it with exception 2; 'keep' takes it and keeps it
    on; 'clear' takes it and reads on once, then off, as a program that
    holds the output off would on its next scan; 'off' takes it and reads
    off from the start. Coil writes, taken or refused, are recorded as
    (address, values) in `coil_writes`."""

    def __init__(self, refused=(), coil2=None):
        self.regs = [0] * bench.HOLDING_COUNT
        self.writes = []
        self.refused = set(refused)
        self.coil2 = coil2
        self.coil = 0
        self.coil_writes = []
        self.port = free_port()
        self.loop = asyncio.new_event_loop()
        self.ready = threading.Event()
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)

    async def action(self, function_code, start_address, address, count, registers, set_values):
        from pymodbus.constants import ExcCodes

        if self.coil2 is not None and function_code in (READ_COILS, WRITE_COIL) and address == bench.PROBE_COIL:
            # Coils share the simulator's scratch registers with the
            # holding registers, bit (address % 16) of register `address`;
            # the holding registers' values live in self.regs, so this
            # doesn't touch them.
            if set_values is not None:
                self.coil_writes.append((address, [int(v) for v in set_values]))
                self.coil = int(set_values[0]) if self.coil2 != 'off' else 0
            registers[address - start_address] = self.coil << (address % 16)
            if function_code == READ_COILS and self.coil2 == 'clear':
                self.coil = 0
            return None
        if function_code == WRITE_COIL and set_values is not None:
            self.coil_writes.append((address, [int(v) for v in set_values]))
        if function_code in self.refused and address == 0:
            return ExcCodes.ILLEGAL_ADDRESS
        if function_code in BOARD_BITS:
            # Off, which leaves the scratch registers' bits at 0.
            if address + count > BOARD_BITS[function_code]:
                return ExcCodes.ILLEGAL_ADDRESS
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


class Writes:
    """A client that answers each of the bench's writes and reads, so its
    counting can be followed without an Opta or a simulator."""

    class Answer:
        registers = [0] * 20

        def isError(self):
            return False

    def write_registers(self, address, values, device_id):
        return Writes.Answer()

    def read_holding_registers(self, address, count, device_id):
        return Writes.Answer()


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
        self.assertIn('map: coil 0: value (0), as expected', text)
        self.assertIn('map: discrete input 0: value (0), as expected', text)
        self.assertIn('map: input register 0: exception 2, as expected', text)
        self.assertEqual(opta.writes, [])
        self.assertEqual(opta.coil_writes, [])

    def test_it_names_the_transport_it_talks(self):
        self.assertEqual(bench.describe_transport(bench.parse_args([])), 'Modbus TCP at 10.98.0.10:502, unit 1')
        self.assertEqual(bench.describe_transport(bench.parse_args(['--rtu', '/dev/ttyUSB0', '--parity', 'E'])),
                         'Modbus RTU on /dev/ttyUSB0 at 19200 8E1, unit 1')
        self.assertEqual(bench.describe_transport(bench.parse_args(['--rtu-tcp', '127.0.0.1:1503'])),
                         'Modbus RTU framed on TCP at 127.0.0.1:1503, unit 1')
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            bench.parse_args(['--rtu', '/dev/ttyUSB0', '--rtu-tcp', '127.0.0.1:1503'])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            bench.parse_args(['--rtu-tcp', 'nowhere'])

    def test_the_map_it_checks_is_the_one_the_projects_modbus_server_publishes(self):
        with open(os.path.join(HERE, 'governor_plc', 'devices', 'servers', 'modbus.json')) as f:
            mapping = json.load(f)['modbusSlaveConfig']['bufferMapping']
        self.assertEqual(mapping, {
            'holdingRegisters': {'qwCount': 0, 'mwCount': bench.HOLDING_COUNT, 'mdCount': 0, 'mlCount': 0},
            'coils': {'qxBits': 0, 'mxBits': 0},
            'discreteInputs': {'ixBits': 0},
            'inputRegisters': {'iwCount': 0},
        })

    def test_a_coil_that_doesnt_answer_is_a_mismatch_and_fails_the_run(self):
        with SimulatedOpta(refused=[READ_COILS]) as opta:
            code, text = self.run_bench(opta, '--map-only')
        self.assertEqual(code, 1)
        self.assertIn('map: coil 0: exception 2, expected value  MISMATCH', text)
        self.assertIn(f'map: {len(bench.CHECKS) - 1} of {len(bench.CHECKS)} as expected', text)

    def test_the_heartbeat_is_the_only_write_and_it_counts_up_every_100_ms(self):
        with SimulatedOpta() as opta:
            code, text = self.run_bench(opta, '--duration', '1.05')
        self.assertEqual(code, 0, text)
        self.assertTrue(opta.writes, text)
        self.assertEqual({a for a, _ in opta.writes}, {bench.HEARTBEAT})
        self.assertEqual(opta.coil_writes, [])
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

    def bench_ticks(self, opta, *steps):
        """Runs a Bench against opta: each step is "tick" or a command line."""
        out = bench.Out(io.StringIO(), io.StringIO())
        from pymodbus.client import ModbusTcpClient

        client = ModbusTcpClient('127.0.0.1', port=opta.port, timeout=1, retries=0)
        self.assertTrue(client.connect())
        try:
            b = bench.Bench(client, 1, out)
            for step in steps:
                if step == 'tick':
                    b.tick()
                else:
                    b.command(step)
        finally:
            client.close()
        return b

    def test_s_j_and_b_make_the_next_write_16_ahead_17_ahead_and_1_back(self):
        with SimulatedOpta() as opta:
            self.bench_ticks(opta, 'tick', 's\n', 'tick', 'j\n', 'tick', 'b\n', 'tick', 'tick')
        self.assertEqual([v[0] for _, v in opta.writes], [1, 17, 34, 33, 34])

    def test_b_from_the_first_write_wraps_back(self):
        with SimulatedOpta() as opta:
            self.bench_ticks(opta, 'tick', 'b\n', 'tick')
        self.assertEqual([v[0] for _, v in opta.writes], [1, 0])

    def test_w_counts_up_in_beats_to_near_the_wrap_then_by_1_through_it(self):
        out = []
        b = bench.Bench(Writes(), 1, out.append)
        b.beat = 65400
        b.command('w\n')
        written = []
        for _ in range(60):
            b.tick()
            written.append(b.beat)
        steps = [(n - p) % 65536 for p, n in zip([65400] + written, written)]
        self.assertTrue(all(1 <= d <= bench.MAX_STEP for d in steps), steps)
        self.assertIn(0, written)
        self.assertEqual(written[written.index(0) - 1], 65535)
        self.assertEqual(steps[-1], 1)
        b = bench.Bench(Writes(), 1, out.append)
        b.beat = 32000
        b.command('w')
        for _ in range(80):
            b.tick()
        self.assertGreater(b.beat, 32767)
        self.assertLess(b.beat, 32800)

    def test_any_other_line_toggles_the_heartbeat(self):
        with SimulatedOpta() as opta:
            b = self.bench_ticks(opta, 'tick', '\n', 'tick', 'x\n', 'tick')
        self.assertTrue(b.beating)
        self.assertEqual(opta.writes, [(0, [1]), (0, [2])])

    def test_the_probe_reports_a_refused_write_and_writes_nothing_else(self):
        with SimulatedOpta() as opta:
            code, text = self.run_bench(opta, '--probe-coil-2')
        self.assertEqual(code, 0, text)
        self.assertIn('probe: coil 2 before the write: value (off)', text)
        self.assertIn('probe: refused: the write answered exception 2, so coil 2 can\'t be written', text)
        self.assertNotIn('read back', text)
        self.assertEqual(opta.coil_writes, [(bench.PROBE_COIL, [1])])
        self.assertEqual(opta.writes, [])

    def test_the_probe_reports_a_write_the_program_clears_on_its_next_scan(self):
        with SimulatedOpta(coil2='clear') as opta:
            code, text = self.run_bench(opta, '--probe-coil-2')
        self.assertEqual(code, 0, text)
        self.assertIn('probe: coil 2 before the write: value (off)', text)
        self.assertIn('probe: read back 1, 0 ms after the write: value (on)', text)
        self.assertIn('probe: read back 2, 100 ms after the write: value (off)', text)
        self.assertIn('probe: read back 3, 500 ms after the write: value (off)', text)
        self.assertIn('probe: cleared: the write was taken, and coil 2 read on, then off, so the program put it '
                      'back on a following scan', text)
        self.assertEqual(opta.coil_writes, [(bench.PROBE_COIL, [1])])
        self.assertEqual(opta.writes, [])

    def test_the_probe_reports_a_kept_write_as_a_failure_and_leaves_it_on(self):
        with SimulatedOpta(coil2='keep') as opta:
            code, text = self.run_bench(opta, '--probe-coil-2')
        self.assertEqual(code, 1, text)
        self.assertIn('probe: read back 3, 500 ms after the write: value (on)', text)
        self.assertIn('probe: kept: the write was taken, and coil 2 still on 500 ms after the write', text)
        self.assertIn('it is left on, since the probe writes once', text)
        self.assertEqual(opta.coil_writes, [(bench.PROBE_COIL, [1])])
        self.assertEqual(opta.coil, 1)

    def test_a_taken_write_that_never_reads_on_is_cleared_and_says_the_readings_cant_tell_why(self):
        with SimulatedOpta(coil2='off') as opta:
            code, text = self.run_bench(opta, '--probe-coil-2')
        self.assertEqual(code, 0, text)
        self.assertIn('probe: cleared: the write was taken, and coil 2 read off from the first read back on, so '
                      'either the program put it back before the first read or the write never reached the '
                      'output; the readings can\'t tell which', text)
        self.assertEqual(opta.coil_writes, [(bench.PROBE_COIL, [1])])

    def test_a_read_back_that_doesnt_answer_with_a_value_cant_tell_and_fails(self):
        verdict, why, code = bench.classify([('value', [True]), ('exception 2', None), ('value', [False])])
        self.assertEqual((verdict, code), ('unknown', 1))
        self.assertEqual(why, 'read back 2 got exception 2, so it can\'t tell')
        verdict, why, code = bench.classify([('value', [False]), ('value', [False]), ('no answer', 'timed out')])
        self.assertEqual((verdict, code), ('unknown', 1))
        self.assertIn('read back 3 got no answer (timed out)', why)

    def test_no_answer_to_the_probes_write_cant_tell_and_fails(self):
        from pymodbus.exceptions import ModbusException

        class Silent:
            def read_coils(self, *args, **kwargs):
                raise ModbusException('timed out')

            write_coil = read_coils

        lines = io.StringIO()
        code = bench.probe(Silent(), 1, bench.Out(io.StringIO(), lines))
        self.assertEqual(code, 1)
        self.assertIn('probe: unknown: no answer to the write', lines.getvalue())
        self.assertIn('so it can\'t tell whether it took', lines.getvalue())

    def test_the_probe_reads_back_at_once_then_100_ms_and_500_ms_after_the_write(self):
        class Answer:
            def __init__(self, bits):
                self.bits = bits

            def isError(self):
                return False

        class Keeps:
            def __init__(self):
                self.calls = []

            def read_coils(self, address, **kwargs):
                self.calls.append(('read', address))
                return Answer([True])

            def write_coil(self, address, value, **kwargs):
                self.calls.append(('write', address))
                return Answer([value])

        client, waits = Keeps(), []
        bench.probe(client, 1, bench.Out(io.StringIO(), io.StringIO()), sleep=waits.append)
        self.assertEqual(client.calls, [('read', 2), ('write', 2), ('read', 2), ('read', 2), ('read', 2)])
        self.assertEqual(len(waits), 2, waits)
        self.assertAlmostEqual(waits[0], 0.1, delta=0.02)
        self.assertAlmostEqual(waits[1], 0.5, delta=0.02)

    def test_the_probe_runs_on_its_own(self):
        for more in (['--map-only'], ['--duration', '1']):
            with self.assertRaises(SystemExit) as raised, contextlib.redirect_stderr(io.StringIO()):
                bench.parse_args(['--probe-coil-2', *more])
            self.assertEqual(raised.exception.code, 2)

    def test_no_server_is_a_failure_that_says_so(self):
        port = free_port()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = bench.main(['--host', '127.0.0.1', '--port', str(port), '--log-dir', self.logs.name], stdin=None)
        self.assertEqual(code, 1)
        self.assertIn(f'no connection to 127.0.0.1:{port}', out.getvalue())


if __name__ == '__main__':
    unittest.main()
