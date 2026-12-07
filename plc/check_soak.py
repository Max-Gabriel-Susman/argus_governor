#!/usr/bin/env python3
"""Checks for plc/soak.py, the Opta's soak.

    .venv/bin/python -I plc/check_soak.py --compiled target/plc/build/libtrip.so

scripts/plc-check.sh runs it after the stand-in's checks. Two kinds:

- With no network: the soak's counts, its silence check and what it makes
  of each reading, on fake clients and a clock this sets.
- On the real clock: short soaks against plc/standin.py serving Modbus TCP
  and RTU framed on TCP at once. One passes; one where the stand-in is
  power-cycled fails on the token; one where the contactor's feedback
  sticks open fails on the trip leaving RUNNING.

Nothing here says the Opta passes the soak: that's 2.5 hours on the board
(docs/opta.md, "The acceptance test"). Needs pymodbus in the venv. Exits 0
when every check passes.
"""

import argparse
import contextlib
import io
import os
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import check_standin  # noqa: E402
import soak  # noqa: E402


class Clock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


class Response:
    def __init__(self, registers=None, error=False, message=None):
        self.registers = registers or []
        self.error = error
        self.message = message

    def isError(self):
        return self.error


class Client:
    """Answers each call from a list of what to do: a Response, or 'none'
    for a request that gets no answer."""

    def __init__(self, *answers):
        self.answers = list(answers)

    def __getattr__(self, name):
        def call(*args, **kwargs):
            from pymodbus.exceptions import ModbusIOException

            answer = self.answers.pop(0)
            if answer == 'none':
                raise ModbusIOException('no answer')
            return answer
        return call


def block(state=0, relay1=0, relay2=0, feedback=0, token=7):
    values = [0] * 20
    values[soak.TOKEN] = token
    values[16:20] = [state, relay1, relay2, feedback]
    return values


class WithNoNetwork(unittest.TestCase):
    def setUp(self):
        self.lines = []
        self.clock = Clock()
        self.soak = soak.Soak(self.lines.append, 7, self.clock)

    def link(self, name, *answers):
        return soak.Link(name, Client(*answers), 1, self.clock)

    def problems(self):
        return [line for line in self.lines if 'PROBLEM' in line]

    def test_a_link_counts_answers_exceptions_and_silence(self):
        link = self.link('tcp', Response(block()), Response(error=True), 'none', Response(block()))
        self.assertEqual(link.read_block(), block())
        self.assertIsNone(link.read_block())
        self.clock.now += 3
        self.assertIsNone(link.read_block())
        self.clock.now += 1
        self.assertEqual(link.read_block(), block())
        self.assertEqual((link.requests, link.answered, link.exceptions, link.no_answer), (4, 3, 1, 1))
        self.assertEqual(link.longest_silence, 4.0)
        self.assertIn('requests 4, answered 3, exceptions 1, no answer 1, longest without an answer 4.0 s',
                      link.counts())

    def test_silence_counts_as_a_problem_past_5_s_and_once_per_gap(self):
        link = self.link('rtu', *(['none'] * 4), Response(block()), 'none', 'none')
        for step in (2, 2, 0.9):
            self.clock.now += step
            link.read_block()
            self.soak.check_silence(link)
        self.assertEqual(self.problems(), [], 'not yet 5 s')
        self.clock.now += 0.2
        link.read_block()
        self.soak.check_silence(link)
        self.soak.check_silence(link)
        self.assertEqual(len(self.problems()), 1)
        self.assertIn('no answer over rtu for more than 5 s', self.problems()[0])
        link.read_block()
        self.soak.check_silence(link)
        self.clock.now += 5.1
        link.read_block()
        self.soak.check_silence(link)
        self.assertEqual(len(self.problems()), 2, 'a new gap is a new problem')

    def test_a_changed_token_is_a_problem_once_per_link(self):
        tcp, rtu = self.link('tcp'), self.link('rtu')
        self.soak.seen(tcp, block())
        self.soak.seen(rtu, block(token=0))
        self.soak.seen(rtu, block(token=0))
        self.soak.seen(tcp, block(token=9))
        self.assertEqual(len(self.problems()), 2)
        self.assertIn('read 0 over rtu, not the token 7', self.problems()[0])
        self.assertIn('read 9 over tcp', self.problems()[1])

    def test_leaving_running_is_a_problem_only_once_it_got_there(self):
        tcp = self.link('tcp')
        self.soak.seen(tcp, block(state=0))
        self.soak.seen(tcp, block(state=1, relay1=1))
        self.assertEqual(self.problems(), [])
        self.soak.seen(tcp, block(state=2, relay1=1, relay2=1, feedback=1))
        self.assertTrue(self.soak.reached_running)
        self.soak.seen(tcp, block(state=3, relay1=1, feedback=1))
        self.assertEqual(len(self.problems()), 1)
        self.assertIn('left RUNNING for STOPPING', self.problems()[0])
        self.assertEqual(self.soak.changes, {soak.RELAY1: 1, soak.RELAY2: 2})

    def test_rtu_readings_log_changes_but_count_nothing(self):
        rtu = self.link('rtu')
        self.soak.seen(rtu, block(state=2, relay1=1, relay2=1, feedback=1))
        self.soak.seen(rtu, block(state=3, relay1=1, feedback=1))
        self.assertEqual(self.problems(), [])
        self.assertFalse(self.soak.reached_running)
        self.assertEqual(self.soak.changes, {soak.RELAY1: 0, soak.RELAY2: 0})
        self.assertTrue(any('rtu: state 2 RUNNING -> state 3 STOPPING' in line for line in self.lines), self.lines)

    def test_coil_changes_count_from_the_first_reading(self):
        for bit in (False, True, True, False, True):
            self.soak.coil(bit)
        self.assertEqual(self.soak.pulse_changes, 3)
        self.assertIn('relay 4 3 times', self.soak.cycles())

    def test_server_counters_need_every_answer(self):
        link = self.link('rtu', *[Response(message=n) for n in range(8)])
        self.assertEqual(soak.read_diag(link),
                         'bus messages 0, bus communication errors 1, exception responses 2, server messages 3, '
                         'server no responses 4, server NAKs 5, server busy 6, character overruns 7')
        self.assertIsNone(soak.read_diag(self.link('rtu', Response(error=True))))
        self.assertIsNone(soak.read_diag(self.link('rtu', Response(message=1), 'none')))

    def test_the_arguments_want_one_place_for_rtu(self):
        for argv in (['--host', '127.0.0.1'], ['--rtu', '/dev/null', '--rtu-tcp', '127.0.0.1:1']):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                soak.parse_args(argv)
        self.assertEqual(soak.parse_args(['--rtu', '/dev/null']).duration, 9000)


class AgainstTheStandIn(unittest.TestCase):
    """Short soaks on the real clock, with the stand-in played through its
    control port while they run."""

    def soak(self, duration, at=()):
        """Runs plc/soak.py for `duration` s; `at` is (seconds, command)
        pairs for the stand-in. Returns (exit status, output)."""
        p = check_standin.Process()
        try:
            with tempfile.TemporaryDirectory() as logs:
                proc = subprocess.Popen(
                    [sys.executable, '-I', os.path.join(HERE, 'soak.py'), '--host', '127.0.0.1',
                     '--port', str(p.tcp), '--rtu-tcp', f'127.0.0.1:{p.rtu_tcp}', '--duration', str(duration),
                     '--token', '4242', '--log-dir', logs],
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                start = None
                lines = []
                for line in proc.stdout:
                    lines.append(line)
                    if 'token 4242 in holding register 1' in line:
                        start = time.monotonic()
                        break
                self.assertIsNotNone(start, ''.join(lines))
                for when, command in at:
                    time.sleep(max(0.0, start + when - time.monotonic()))
                    self.assertTrue(p.say(command).startswith('ok'), command)
                rest, _ = proc.communicate(timeout=duration + 60)
                return proc.returncode, ''.join(lines) + rest
        finally:
            p.close()

    def test_a_short_soak_passes_over_tcp_and_rtu_at_once(self):
        code, out = self.soak(6, [(1.5, 'press')])
        self.assertEqual(code, 0, out)
        self.assertIn('soak: the trip is RUNNING', out)
        self.assertIn('passed: 6 s within one boot (token 4242 held on both), relay 1 changed once, relay 2 once, '
                      'relay 4 0 times, both maps matched, but shorter than the acceptance test', out)
        # The stand-in answers coil 3 as the board answers coil 0, so relay 4
        # is watched over Modbus.
        self.assertIn('soak: coil 3 (relay 4, O4) answers, so its changes are counted', out)
        self.assertIn('counts: tcp: requests', out)
        self.assertRegex(out, r'counts: tcp: requests \d+, answered \d+, exceptions 0, no answer 0')
        self.assertIn('counts: rtu: requests', out)
        self.assertNotIn('MISMATCH', out)

    def test_a_power_cycle_fails_it_on_the_token(self):
        code, out = self.soak(5, [(2, 'power-cycle')])
        self.assertEqual(code, 1, out)
        self.assertIn('not the token 4242: the program restarted', out)

    def test_a_feedback_stuck_open_fails_it_on_the_trip_leaving_running(self):
        code, out = self.soak(6, [(1.5, 'press'), (3, 'feedback stuck open')])
        self.assertEqual(code, 1, out)
        self.assertIn('the trip left RUNNING for STOPPING', out)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--compiled', required=True, metavar='LIB', help='the library scripts/plc-check.sh builds')
    args, rest = parser.parse_known_args()
    check_standin.LIB = os.path.abspath(args.compiled)
    import logging
    logging.getLogger('pymodbus').setLevel(logging.CRITICAL)
    result = unittest.main(argv=[sys.argv[0], '-v', *rest], exit=False).result
    return 0 if result.wasSuccessful() else 1


if __name__ == '__main__':
    sys.exit(main())
