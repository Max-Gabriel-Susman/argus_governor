#!/usr/bin/env python3
"""Checks for plc/standin.py, the PLC stand-in, on the compiled program.

    .venv/bin/python -I plc/check_standin.py --compiled target/plc/build/libtrip.so

scripts/plc-check.sh runs it once it has built the library. Two kinds of
check:

- On a stepped clock, with no network: the stand-in's panel, its register
  image and its scans, driven a millisecond at a time, so the timings are
  exact.
- On the real clock, the stand-in run as a program: plc/bench.py's map
  check passes against it over Modbus TCP, over RTU framed on TCP, and
  over RTU on a serial line (a pseudo-terminal), and the drills' sequence
  (a start, the heartbeat lost, the trip latched, a reset) shows in its
  event lines.

Needs pymodbus and pyserial in the venv. Exits 0 when every check passes.
"""

import argparse
import contextlib
import io
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import bench  # noqa: E402
import standin  # noqa: E402

LIB = None
TRIPPED, STARTING, RUNNING, STOPPING = 0, 1, 2, 3


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


class Stepped:
    """A stand-in on a clock this steps a millisecond at a time, with a node
    that writes the heartbeat every 100 ms while it beats, and a simulator
    that writes the current and bumps its counter every 100 ms while it
    feeds, as the drills' processes would over Modbus."""

    def __init__(self, close_ms=30, open_ms=15):
        self.now = 0
        self.s = standin.StandIn(LIB, standin.Panel(close_ms, open_ms), 0)
        self.beating = False
        self.beat = 0
        self.feeding = None
        self.count = 0
        self.events = []

    def wait(self, ms):
        for _ in range(ms):
            self.now += 1
            if self.beating and self.now % 100 == 0:
                self.beat = (self.beat + 1) & 0xFFFF
                self.s.write(standin.HEARTBEAT, [self.beat], self.now)
            if self.feeding is not None and self.now % 100 == 0:
                self.count = (self.count + 1) & 0xFFFF
                self.s.write(standin.CURRENT, [self.feeding & 0xFFFF, self.count], self.now)
            self.events += self.s.run_due(self.now)

    def state(self):
        return self.s.read(16, 4)

    def until(self, pattern, limit_ms):
        """Steps until state, relay 1, relay 2 and feedback read `pattern`;
        returns how long that took."""
        start = self.now
        while self.state() != list(pattern):
            if self.now - start > limit_ms:
                raise AssertionError(f'not {pattern} within {limit_ms} ms: {self.state()}')
            self.wait(1)
        return self.now - start

    def running(self, test):
        self.beating = True
        self.wait(200)
        self.s.command('press', self.now)
        self.until([RUNNING, 1, 1, 1], 400)


class OnASteppedClock(unittest.TestCase):
    def test_it_powers_up_tripped_with_every_register_0_and_scans_every_10_ms(self):
        t = Stepped()
        t.wait(50)
        self.assertEqual(t.s.read(0, 20), [0] * 20)
        # At 0, 10, 20, 30, 40 and 50 ms.
        self.assertEqual(t.s.scans, 6)

    def test_a_press_with_a_healthy_heartbeat_reaches_running_through_the_feedback(self):
        t = Stepped()
        t.beating = True
        t.wait(200)
        t.s.command('press', t.now)
        took = t.until([STARTING, 1, 0, 0], 20)
        self.assertLessEqual(took, 10)
        # The contactor closes 30 ms after its coil, and the program reads it
        # on the next scan; then 200 ms unbroken to RUNNING.
        took = t.until([STARTING, 1, 0, 1], 50)
        self.assertTrue(30 <= took <= 40, took)
        took = t.until([RUNNING, 1, 1, 1], 230)
        self.assertTrue(200 <= took <= 220, took)

    def test_the_heartbeat_lost_drops_the_enable_within_1_s_and_2_scans_and_the_trip_latches(self):
        t = Stepped()
        t.running(self)
        t.beating = False
        last = t.s.last_beat
        t.until([STOPPING, 1, 0, 1], 1100)
        self.assertTrue(1000 <= t.now - last <= 1020, t.now - last)
        # No current reading, so STOPPING waits the full 2 s.
        took = t.until([TRIPPED, 0, 0, 1], 2100)
        self.assertTrue(1990 <= took <= 2010, took)
        t.until([TRIPPED, 0, 0, 0], 30)
        # Beats again: still tripped, until a press.
        t.beating = True
        t.wait(1000)
        self.assertEqual(t.state(), [TRIPPED, 0, 0, 0])
        t.s.command('press', t.now)
        t.until([RUNNING, 1, 1, 1], 300)

    def test_a_fresh_low_current_while_stopping_opens_the_contactor_at_once(self):
        t = Stepped()
        t.feeding = 120
        t.running(self)
        t.beating = False
        t.until([STOPPING, 1, 0, 1], 1100)
        t.feeding = 3
        took = t.until([TRIPPED, 0, 0, 1], 300)
        self.assertLessEqual(took, 120)

    def test_the_estop_opens_the_feedback_and_the_mismatch_stops_it(self):
        t = Stepped()
        t.running(self)
        t.s.command('estop on', t.now)
        took = t.until([STOPPING, 1, 0, 0], 200)
        # The feedback opens 15 ms after the coil drops, then 100 ms open.
        self.assertTrue(110 <= took <= 140, took)
        t.until([TRIPPED, 0, 0, 0], 2100)

    def test_a_start_with_the_estop_pressed_trips_on_no_feedback(self):
        t = Stepped()
        t.beating = True
        t.wait(200)
        t.s.command('estop on', t.now)
        t.s.command('press', t.now)
        t.until([STARTING, 1, 0, 0], 20)
        took = t.until([TRIPPED, 0, 0, 0], 600)
        self.assertTrue(490 <= took <= 520, took)

    def test_a_feedback_stuck_closed_refuses_the_start(self):
        t = Stepped()
        t.beating = True
        t.wait(200)
        t.s.command('feedback stuck closed', t.now)
        t.wait(20)
        t.s.command('press', t.now)
        t.wait(300)
        self.assertEqual(t.state(), [TRIPPED, 0, 0, 1])

    def test_a_held_button_is_one_press(self):
        t = Stepped()
        t.beating = True
        t.wait(200)
        t.s.command('hold', t.now)
        t.until([RUNNING, 1, 1, 1], 400)
        t.beating = False
        t.until([TRIPPED, 0, 0, 0], 3200)
        t.beating = True
        t.wait(500)
        self.assertEqual(t.state(), [TRIPPED, 0, 0, 0], 'a button held through the trip restarted it')

    def test_a_write_to_the_state_block_lasts_one_scan(self):
        t = Stepped()
        t.wait(5)
        self.assertIsNone(t.s.write(16, [2, 1, 1, 1], t.now))
        self.assertEqual(t.state(), [2, 1, 1, 1])
        t.wait(10)
        self.assertEqual(t.state(), [TRIPPED, 0, 0, 0])

    def test_the_words_no_variable_uses_keep_what_is_written(self):
        t = Stepped()
        t.s.write(1, [4660, 65535], t.now)
        t.wait(30)
        self.assertEqual(t.s.read(1, 2), [4660, 65535])

    def test_an_address_past_the_block_is_exception_2(self):
        t = Stepped()
        self.assertEqual(t.s.read(19, 2), standin.ILLEGAL_DATA_ADDRESS)
        self.assertEqual(t.s.write(20, [1], 0), standin.ILLEGAL_DATA_ADDRESS)

    def test_coils_and_discrete_inputs_are_the_boards_own_io(self):
        t = Stepped()
        t.wait(20)
        # Tripped: the outputs off, the USER button released (TRUE), the
        # feedback open.
        self.assertEqual(t.s.read_bits('QX', 0, 8), [0] * 8)
        self.assertEqual(t.s.read_bits('IX', 0, 2), [1, 0])
        t.running(self)
        self.assertEqual(t.s.read_bits('QX', 0, 8), [1, 1, 0, 0, 0, 0, 0, 0])
        self.assertEqual(t.s.read_bits('IX', 0, 2), [1, 1])
        # Nine inputs and eight outputs, as the project's I/O mapping has.
        self.assertEqual(t.s.read_bits('IX', 8, 1), [0])
        self.assertEqual(t.s.read_bits('IX', 8, 2), standin.ILLEGAL_DATA_ADDRESS)
        self.assertEqual(t.s.read_bits('QX', 7, 2), standin.ILLEGAL_DATA_ADDRESS)

    def test_a_power_cycle_restarts_tripped(self):
        t = Stepped()
        t.running(self)
        self.assertEqual(t.s.command('power-cycle', t.now), 'ok powered up, tripped')
        t.wait(1)
        self.assertEqual(t.state(), [TRIPPED, 0, 0, 1])
        # The coil lost its power with the PLC's, so the contact opens 15 ms on.
        t.wait(30)
        self.assertEqual(t.s.read(0, 20), [0] * 20)

    def test_a_late_scan_is_counted_and_still_moves_the_clock_one_interval(self):
        t = Stepped()
        t.wait(10)
        before = t.s.scans
        # Scans due at 20 to 60 ms, run at 65: all but the last are late.
        t.s.run_due(t.now + 55)
        self.assertEqual(t.s.scans - before, 5)
        self.assertEqual(t.s.late_scans, 4)

    def test_event_lines_name_the_change(self):
        t = Stepped()
        t.running(self)
        self.assertRegex(t.events[0], r'^plc event t_ms=0 state=TRIPPED relay1=0 relay2=0 feedback=0 ')
        self.assertTrue(any(' state=RUNNING relay1=1 relay2=1 feedback=1 ' in e for e in t.events))
        self.assertEqual(t.s.command('dance', t.now), "error no such command: 'dance'")

    def test_the_ages_count_from_the_last_change_not_the_last_write(self):
        # The program counts a heartbeat or a reading only when its word
        # changes, so a rewrite of the same value must not reset the age
        # the status line reports.
        t = Stepped()
        t.s.write(standin.HEARTBEAT, [7], 100)
        t.s.write(standin.HEARTBEAT, [7], 600)
        t.s.write(standin.CURRENT, [5, 3], 100)
        t.s.write(standin.CURRENT, [5, 3], 600)
        line = t.s.status(700)
        self.assertIn(' heartbeat_age_ms=600 ', line)
        self.assertIn(' current_age_ms=600 ', line)


class Process:
    """plc/standin.py run as a program, on the real clock."""

    def __init__(self, *extra):
        self.tcp, self.rtu_tcp, self.control = free_port(), free_port(), free_port()
        self.log = tempfile.TemporaryFile('w+')
        self.proc = subprocess.Popen(
            [sys.executable, '-I', os.path.join(HERE, 'standin.py'), '--lib', LIB,
             '--tcp', f'127.0.0.1:{self.tcp}', '--rtu-tcp', f'127.0.0.1:{self.rtu_tcp}',
             '--control', f'127.0.0.1:{self.control}', '--status-ms', '200', *extra],
            stdout=self.log, stderr=subprocess.STDOUT, text=True)
        deadline = time.monotonic() + 15
        while 'control on' not in self.text():
            if time.monotonic() > deadline or self.proc.poll() is not None:
                raise AssertionError(f'the stand-in did not start:\n{self.text()}')
            time.sleep(0.05)
        self.sock = socket.create_connection(('127.0.0.1', self.control), timeout=5)
        self.reader = self.sock.makefile('r')

    def text(self):
        self.log.seek(0)
        return self.log.read()

    def say(self, line):
        self.sock.sendall((line + '\n').encode())
        return self.reader.readline().strip()

    def close(self):
        self.sock.close()
        self.proc.terminate()
        self.proc.wait(10)
        self.log.close()


def bench_args(*args):
    return bench.parse_args(list(args))


class OnTheRealClock(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import logging
        logging.getLogger('pymodbus').setLevel(logging.CRITICAL)
        cls.p = Process()

    @classmethod
    def tearDownClass(cls):
        cls.p.close()

    def map_check(self, args):
        out = io.StringIO()
        client = bench.make_client(args)
        self.assertTrue(client.connect(), bench.describe_transport(args))
        try:
            with contextlib.redirect_stdout(out):
                bad = bench.check_map(client, args.unit, print)
        finally:
            client.close()
        self.assertEqual(bad, 0, out.getvalue())
        self.assertIn(f'map: {len(bench.CHECKS)} of {len(bench.CHECKS)} as expected', out.getvalue())

    def test_the_bench_map_check_passes_over_modbus_tcp(self):
        self.map_check(bench_args('--host', '127.0.0.1', '--port', str(self.p.tcp)))

    def test_the_bench_map_check_passes_over_rtu_framed_on_tcp(self):
        self.map_check(bench_args('--rtu-tcp', f'127.0.0.1:{self.p.rtu_tcp}'))

    def test_on_rtu_only_its_own_unit_gets_an_answer(self):
        # The stand-in shares the drills' field bus with the battery at
        # unit 2: any reply to unit 2's requests would collide with the
        # battery's.
        with socket.create_connection(('127.0.0.1', self.p.rtu_tcp), timeout=5) as sock:
            def ask(unit):
                frame = bytes([unit, 3, 0, 16, 0, 4])
                sock.sendall(frame + crc16(frame))
                sock.settimeout(0.5)
                got = b''
                try:
                    while len(got) < 13:
                        chunk = sock.recv(64)
                        if not chunk:
                            break
                        got += chunk
                except socket.timeout:
                    pass
                return got

            self.assertEqual(ask(2), b'')
            self.assertEqual(ask(0x11), b'')
            got = ask(1)
            self.assertEqual(got[:3], bytes([1, 3, 8]))
            self.assertEqual(got[-2:], crc16(got[:-2]))

    def test_the_bench_tool_itself_passes_its_map_check(self):
        with tempfile.TemporaryDirectory() as logs, contextlib.redirect_stdout(io.StringIO()) as out:
            code = bench.main(['--host', '127.0.0.1', '--port', str(self.p.tcp), '--log-dir', logs, '--map-only'],
                              stdin=None)
        self.assertEqual(code, 0, out.getvalue())

    def test_a_start_a_lost_heartbeat_and_a_latched_trip_show_in_the_events(self):
        args = bench_args('--host', '127.0.0.1', '--port', str(self.p.tcp))
        client = bench.make_client(args)
        self.assertTrue(client.connect())
        try:
            def beat_for(seconds, n=[0]):
                end = time.monotonic() + seconds
                while time.monotonic() < end:
                    n[0] = (n[0] + 1) % 65536
                    client.write_register(0, n[0], device_id=1)
                    time.sleep(0.1)

            beat_for(0.5)
            self.assertEqual(self.p.say('press'), 'ok press')
            beat_for(1.0)
            self.assertEqual(client.read_holding_registers(16, count=4, device_id=1).registers, [RUNNING, 1, 1, 1])
            time.sleep(3.6)
            self.assertEqual(client.read_holding_registers(16, count=4, device_id=1).registers, [TRIPPED, 0, 0, 0])
            beat_for(1.2)
            self.assertEqual(client.read_holding_registers(16, count=1, device_id=1).registers, [TRIPPED])
        finally:
            client.close()
        text = self.p.text()
        stopping = re.search(r'plc event t_ms=\d+ state=STOPPING relay1=1 relay2=0 feedback=1 heartbeat_age_ms=(\d+)',
                             text)
        self.assertIsNotNone(stopping, text)
        # 1 s of quiet plus up to two scans, with room for a loaded machine.
        self.assertTrue(1000 <= int(stopping.group(1)) <= 1100, stopping.group(0))
        self.assertIn('state=TRIPPED relay1=0 relay2=0 feedback=1', text)
        self.assertRegex(self.p.say('status'), r'^ok plc t_ms=\d+ state=TRIPPED .* scans=\d+ late_scans=\d+$')

    def test_a_bad_command_is_refused(self):
        self.assertTrue(self.p.say('open the pod bay doors').startswith('error no such command'))


def crc16(data):
    crc = 0xFFFF
    for b in data:
        crc ^= b
        for _ in range(8):
            crc = (crc >> 1) ^ 0xA001 if crc & 1 else crc >> 1
    return crc.to_bytes(2, 'little')


class OnASerialLine(unittest.TestCase):
    """RTU on a serial device: the stand-in opens one end of a
    pseudo-terminal and this writes frames into the other."""

    def test_rtu_on_a_serial_line_answers_reads_and_exceptions(self):
        import termios
        import tty

        master, slave = os.openpty()
        tty.setraw(master)
        path = os.ttyname(slave)
        p = Process('--rtu-serial', path)
        try:
            time.sleep(0.5)

            def ask(pdu):
                frame = bytes([1]) + pdu
                termios.tcflush(master, termios.TCIFLUSH)
                os.write(master, frame + crc16(frame))
                got = b''
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    try:
                        os.set_blocking(master, False)
                        got += os.read(master, 256)
                    except BlockingIOError:
                        pass
                    if len(got) >= 5 and crc16(got[:-2]) == got[-2:]:
                        return got
                    time.sleep(0.01)
                self.fail(f'no answer to {pdu.hex()}: {got.hex()}')

            # Holding registers 16 to 19: the state block, tripped.
            got = ask(bytes([3, 0, 16, 0, 4]))
            self.assertEqual(got[:3], bytes([1, 3, 8]))
            self.assertEqual(got[3:11], bytes(8))
            # Holding register 20 and input register 0: exception 2.
            self.assertEqual(ask(bytes([3, 0, 20, 0, 1]))[:3], bytes([1, 0x83, 2]))
            self.assertEqual(ask(bytes([4, 0, 0, 0, 1]))[:3], bytes([1, 0x84, 2]))
            # Coil 0, relay 1, and discrete inputs 0 and 1, the USER button
            # (released) and the feedback (open), from the board's own I/O;
            # past the eight outputs, and a coil write, exception 2.
            self.assertEqual(ask(bytes([1, 0, 0, 0, 1]))[:4], bytes([1, 1, 1, 0]))
            self.assertEqual(ask(bytes([2, 0, 0, 0, 2]))[:4], bytes([1, 2, 1, 1]))
            self.assertEqual(ask(bytes([1, 0, 8, 0, 1]))[:3], bytes([1, 0x81, 2]))
            self.assertEqual(ask(bytes([5, 0, 2, 0xFF, 0]))[:3], bytes([1, 0x85, 2]))
            # A write, read back.
            self.assertEqual(ask(bytes([6, 0, 1, 0x12, 0x34]))[:6], bytes([1, 6, 0, 1, 0x12, 0x34]))
            self.assertEqual(ask(bytes([3, 0, 1, 0, 1]))[:5], bytes([1, 3, 2, 0x12, 0x34]))
        finally:
            p.close()
            os.close(master)
            os.close(slave)


def main():
    global LIB
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--compiled', required=True, metavar='LIB', help='the library scripts/plc-check.sh builds')
    args, rest = parser.parse_known_args()
    LIB = os.path.abspath(args.compiled)
    result = unittest.main(argv=[sys.argv[0], '-v', *rest], exit=False).result
    return 0 if result.wasSuccessful() else 1


if __name__ == '__main__':
    sys.exit(main())
