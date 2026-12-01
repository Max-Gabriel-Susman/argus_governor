"""Tests for the plain-Python parts of Ignition's scripts.

Run from the repository's root with Python 3:

    python3 -m unittest discover -s scada/scripts -v

They check stepping.py against step-cases.txt and against a plain model,
Steps in steps.py against the cases of crates/sparkplug/src/input.rs's unit
tests, steps.py's functions for Ignition against a stand-in for its system
module (the write check and the locks), and next_lease in lease.py. Nothing
here needs Ignition. They run on
Python 3; Ignition runs the scripts on Jython 2.7, which these tests can't
reach.
"""

import math
import os
import random
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import lease  # noqa: E402
import stepping  # noqa: E402
import steps  # noqa: E402

COMMANDS = stepping.COMMANDS


def read_cases():
    with open(os.path.join(HERE, "step-cases.txt")) as f:
        return f.read()


def model_room(setpoint_w):
    left = 5000.0**2 - float(setpoint_w) ** 2
    return min(int(math.floor(math.sqrt(max(left, 0.0)))), 2200)


def model_step(setpoint_w, setpoint_var, command):
    """The setpoints after a command, or None if it changes nothing: the
    model in setpoints.rs's property test, in Python."""
    w, var = setpoint_w, setpoint_var
    if command in ("real-up", "real-down"):
        w = min(w + 500, 5000) if command == "real-up" else max(w - 500, -5000)
        room = model_room(w)
        sign = (var > 0) - (var < 0)
        var = sign * min(abs(var), room)
    elif command == "reactive-up":
        var = min(var + 550, model_room(w))
    else:
        var = max(var - 550, -model_room(w))
    if (w, var) == (setpoint_w, setpoint_var):
        return None
    return w, var


class Stepping(unittest.TestCase):
    def test_every_case_in_the_table_agrees(self):
        self.assertEqual(stepping.check_cases(read_cases()), [])
        self.assertGreaterEqual(len(stepping.parse_cases(read_cases())), 40)

    def test_a_case_that_disagrees_is_reported_with_its_line(self):
        text = "# a comment\n\n0;0;real-up;500;0;\n0;0;real-up;1000;0;\n"
        wrong = stepping.check_cases(text)
        self.assertEqual(len(wrong), 1)
        self.assertTrue(wrong[0].startswith("line 4: real-up from 0 W, 0 var"), wrong[0])

    def test_a_line_without_six_fields_is_an_error(self):
        with self.assertRaises(ValueError):
            stepping.parse_cases("0;0;real-up;500;0\n")

    def test_an_unknown_command_is_an_error_never_a_step(self):
        for command in ("Real-Up", "real-up ", "", "up"):
            with self.assertRaises(ValueError):
                stepping.step(0, 0, command)

    def test_the_room_is_the_rating_rounded_down_within_the_range(self):
        for setpoint_w in range(-5000, 5001):
            self.assertEqual(stepping.reactive_room_var(setpoint_w), model_room(setpoint_w))
        self.assertEqual(stepping.reactive_room_var(4500), 2179)
        self.assertEqual(stepping.reactive_room_var(10**9), 0)

    def test_the_integer_square_root_rounds_down(self):
        for n in list(range(0, 2000)) + [24999999, 25000000, 25000001, 2**62 + 7]:
            root = stepping.isqrt(n)
            self.assertLessEqual(root * root, n)
            self.assertGreater((root + 1) * (root + 1), n)

    def test_held_setpoints_outside_the_ranges_or_the_rating_are_refused(self):
        for w, var in [(5000, 0), (-5000, 0), (0, 2200), (0, -2200), (4500, 2179)]:
            self.assertIsNone(stepping.check_held(w, var), (w, var))
        for w, var in [(5001, 0), (-5001, 0), (0, 2201), (0, -2201), (4500, 2180), (4500, -2180)]:
            self.assertIsNotNone(stepping.check_held(w, var), (w, var))
        self.assertEqual(
            stepping.check_held(4500, 2180),
            "4500 W and 2180 var exceed the 5000 VA rating, which leaves 2179 var beside 4500 W",
        )

    def test_random_walks_agree_with_the_model_and_stay_in_bounds(self):
        rng = random.Random(20261130)
        for _ in range(2000):
            w = rng.randint(-5000, 5000)
            room = stepping.reactive_room_var(w)
            var = rng.randint(-room, room)
            for _ in range(rng.randint(0, 100)):
                command = rng.choice(COMMANDS)
                next_w, next_var, refused = stepping.step(w, var, command)
                expected = model_step(w, var, command)
                if expected is None:
                    self.assertIsNotNone(refused)
                    self.assertEqual((next_w, next_var), (w, var))
                else:
                    self.assertIsNone(refused)
                    self.assertEqual((next_w, next_var), expected, (w, var, command))
                self.assertIsNone(stepping.check_held(next_w, next_var))
                w, var = next_w, next_var


RUN = 0x0123456789ABCDEF


def born(run_nonce=RUN, last=None, bd_seq=0):
    s = steps.Steps()
    s.birth(bd_seq, run_nonce, last)
    return s


class StepsCheck(unittest.TestCase):
    def test_a_step_is_taken_once_and_a_repeated_sequence_changes_nothing(self):
        s = born()
        self.assertEqual(s.take(RUN, 1), steps.TAKEN)
        self.assertEqual(s.take(RUN, 1), steps.NOT_NEW)
        self.assertEqual(s.take(RUN, 2), steps.TAKEN)

    def test_an_older_sequence_changes_nothing_and_gaps_are_fine(self):
        s = born()
        self.assertEqual(s.take(RUN, 5), steps.TAKEN)
        self.assertEqual(s.take(RUN, 3), steps.NOT_NEW)
        self.assertEqual(s.take(RUN, 9), steps.TAKEN)

    def test_a_first_step_of_0_is_taken(self):
        self.assertEqual(born().take(RUN, 0), steps.TAKEN)

    def test_nothing_is_taken_before_the_birth_or_after_the_death(self):
        s = steps.Steps()
        self.assertEqual(s.take(RUN, 1), steps.NOT_BORN)
        s.birth(3, RUN, None)
        self.assertTrue(s.death(3))
        self.assertFalse(s.is_born())
        self.assertEqual(s.take(RUN, 1), steps.NOT_BORN)

    def test_a_death_from_an_older_connection_doesnt_end_the_birth(self):
        s = born(bd_seq=4)
        self.assertFalse(s.death(3))
        self.assertTrue(s.is_born())
        self.assertEqual(s.take(RUN, 1), steps.TAKEN)
        self.assertTrue(s.death(4))
        self.assertFalse(s.death(4), "a second death ends nothing")

    def test_a_step_from_another_run_changes_nothing(self):
        s = born()
        self.assertEqual(s.take(RUN + 1, 1), steps.OTHER_RUN)
        self.assertEqual(s.take(RUN, 1), steps.TAKEN, "it didn't use up the sequence")

    def test_a_rebirth_of_the_same_run_keeps_the_last_sequence(self):
        s = born()
        s.take(RUN, 7)
        s.birth(1, RUN, 5)
        self.assertEqual(s.take(RUN, 7), steps.NOT_NEW)
        self.assertEqual(s.take(RUN, 8), steps.TAKEN)

    def test_the_birth_says_which_steps_are_already_old(self):
        s = born()
        s.take(RUN, 2)
        s.birth(1, RUN, 6)
        self.assertEqual(s.take(RUN, 6), steps.NOT_NEW)
        self.assertEqual(s.take(RUN, 7), steps.TAKEN)
        self.assertEqual(born(last=4).take(RUN, 4), steps.NOT_NEW)

    def test_a_new_run_starts_its_sequence_afresh(self):
        s = born()
        s.take(RUN, 9)
        s.birth(1, RUN + 1, None)
        self.assertEqual(s.take(RUN + 1, 1), steps.TAKEN)
        self.assertEqual(s.take(RUN, 10), steps.OTHER_RUN)


class Good(object):
    """A tag's quality, or a write's result: both answer isGood()."""

    def __init__(self, good):
        self.good = good

    def isGood(self):
        return self.good

    def __repr__(self):
        return "Good" if self.good else "Bad"


class Value(object):
    def __init__(self, value, good):
        self.value = value
        self.quality = Good(good)


class Tags(object):
    """system.tag, as far as steps.py uses it: tags in a dict, reads and
    writes that can be made to fail per tag, and a hook called on each."""

    def __init__(self):
        self.values = {}
        self.bad_reads = set()
        self.bad_writes = set()
        self.writes = []
        self.on_call = None

    def readBlocking(self, paths):
        if self.on_call is not None:
            self.on_call("read", paths)
        return [Value(self.values.get(p), p in self.values and p not in self.bad_reads) for p in paths]

    def writeBlocking(self, paths, values):
        if self.on_call is not None:
            self.on_call("write", paths)
        self.writes.append(list(zip(paths, values)))
        results = []
        for path, value in zip(paths, values):
            if path in self.bad_writes:
                results.append(Good(False))
            else:
                self.values[path] = value
                results.append(Good(True))
        return results


class Logger(object):
    def __init__(self):
        self.lines = []

    def _log(self, line):
        self.lines.append(line)

    warn = info = debug = _log


class Util(object):
    def __init__(self):
        self.logger = Logger()

    def getLogger(self, name):
        return self.logger


class System(object):
    def __init__(self):
        self.tag = Tags()
        self.util = Util()


W = steps.HELD + "/setpoint_w"
VAR = steps.HELD + "/setpoint_var"
CHANGES = steps.HELD + "/changes"
BD_SEQ = steps.INPUT_NODE + "/bdSeq"
RUN_NONCE = steps.INPUT_NODE + "/Input/run_nonce"
SEQUENCE = steps.INPUT_NODE + "/Input/sequence"
REBIRTH = steps.INPUT_NODE + "/Node Control/Rebirth"


class LockedSteps(steps.Steps):
    """Steps that records whether the check's lock was held at each call."""

    def __init__(self, held):
        steps.Steps.__init__(self)
        self.held = held

    def birth(self, *args):
        self.held.append(("birth", steps._steps_lock.locked()))
        return steps.Steps.birth(self, *args)

    def death(self, *args):
        self.held.append(("death", steps._steps_lock.locked()))
        return steps.Steps.death(self, *args)

    def take(self, *args):
        self.held.append(("take", steps._steps_lock.locked()))
        return steps.Steps.take(self, *args)


class StepHandler(unittest.TestCase):
    """steps.py's functions for Ignition, with a stand-in for system."""

    def setUp(self):
        self.system = System()
        self.tags = self.system.tag
        self.tags.values.update({W: 3000, VAR: 1500, CHANGES: 4})
        steps.system = self.system
        saved = steps._steps
        steps._steps = steps.Steps()

        def restore():
            del steps.system
            steps._steps = saved

        self.addCleanup(restore)

    def tearDown(self):
        self.assertFalse(steps._held_lock.locked(), "the held setpoints' lock was left held")
        self.assertFalse(steps._steps_lock.locked(), "the check's lock was left held")

    def held(self):
        return self.tags.values[W], self.tags.values[VAR], self.tags.values[CHANGES]

    def birth(self, bd_seq=0, run_nonce=RUN, sequence=None):
        self.tags.values.update({BD_SEQ: bd_seq, RUN_NONCE: run_nonce})
        if sequence is None:
            self.tags.values.pop(SEQUENCE, None)
        else:
            self.tags.values[SEQUENCE] = sequence
        steps.on_input_birth()

    def test_a_step_writes_the_new_held_setpoints_and_counts_the_change(self):
        self.assertEqual(steps.on_button("real-up"), "held 3500 W, 1500 var")
        self.assertEqual(self.held(), (3500, 1500, 5))
        self.assertEqual(self.tags.writes, [[(W, 3500), (VAR, 1500), (CHANGES, 5)]])

    def test_a_refused_step_writes_nothing(self):
        self.tags.values.update({W: 5000, VAR: 0})
        self.assertEqual(
            steps.on_button("real-up"), "refused: real power is at its limit, 5000 W; held 5000 W, 0 var"
        )
        self.assertEqual(steps.on_button("jump"), "refused: no such command")
        self.assertEqual(self.tags.writes, [])

    def test_held_setpoints_that_cant_be_read_are_refused_and_nothing_written(self):
        self.tags.bad_reads.add(CHANGES)
        self.assertEqual(steps.on_button("real-up"), "refused: the held setpoints can't be read")
        self.assertEqual(self.tags.writes, [])

    def test_held_setpoints_outside_the_rating_are_refused_and_nothing_written(self):
        self.tags.values.update({W: 4500, VAR: 2180})
        self.assertTrue(steps.on_button("reactive-down").startswith("refused: 4500 W and 2180 var exceed"))
        self.assertEqual(self.tags.writes, [])

    def test_a_failed_write_is_reported_and_never_as_held(self):
        self.tags.bad_writes.update([W, VAR, CHANGES])
        reply = steps.on_button("real-up")
        self.assertEqual(reply, "failed: the held setpoints weren't all written; check them")
        self.assertEqual(self.held(), (3000, 1500, 4))
        self.assertTrue(any("real-up failed" in line for line in self.system.util.logger.lines))

    def test_a_write_that_fails_for_one_tag_alone_is_reported_too(self):
        for path in (W, VAR, CHANGES):
            self.tags.bad_writes = set([path])
            reply = steps.on_button("reactive-down")
            self.assertTrue(reply.startswith("failed: "), (path, reply))

    def test_the_held_setpoints_are_read_and_written_under_their_lock(self):
        calls = []
        self.tags.on_call = lambda kind, paths: calls.append((kind, steps._held_lock.locked()))
        steps.on_button("real-up")
        self.assertEqual(calls, [("read", True), ("write", True)])

    def test_the_adapters_births_deaths_and_steps_are_checked_under_the_checks_lock(self):
        held = []
        steps._steps = LockedSteps(held)
        reads = []

        def on_call(kind, paths):
            reads.append((kind, paths[0], steps._steps_lock.locked(), steps._held_lock.locked()))

        self.tags.on_call = on_call
        self.birth(bd_seq=2)
        steps.on_input_step(RUN, 1, "real-up")
        steps.on_input_death(2)
        self.assertEqual(held, [("birth", True), ("take", True), ("death", True)])
        self.assertEqual(
            reads,
            [
                ("read", BD_SEQ, True, False),
                ("read", W, True, True),
                ("write", W, True, True),
            ],
            "the birth is read under the check's lock, and a step taken is applied under both",
        )

    def test_a_step_from_the_adapter_is_applied_once(self):
        self.birth()
        self.assertEqual(steps.on_input_step(RUN, 1, "real-up"), "held 3500 W, 1500 var")
        self.assertEqual(steps.on_input_step(RUN, 1, "real-up"), steps.NOT_NEW)
        self.assertEqual(steps.on_input_step(RUN, 2, "real-down"), "held 3000 W, 1500 var")
        self.assertEqual(self.held(), (3000, 1500, 6))

    def test_the_birth_takes_the_last_sequence_from_its_tags(self):
        self.birth(sequence=6)
        self.assertEqual(steps.on_input_step(RUN, 6, "real-up"), steps.NOT_NEW)
        self.assertEqual(steps.on_input_step(RUN, 7, "real-up"), "held 3500 W, 1500 var")

    def test_a_step_from_an_adapter_that_isnt_born_asks_for_a_rebirth(self):
        self.assertEqual(steps.on_input_step(RUN, 1, "real-up"), steps.NOT_BORN)
        self.assertEqual(self.tags.writes, [[(REBIRTH, True)]])
        self.birth(bd_seq=3)
        steps.on_input_death(3)
        self.assertEqual(steps.on_input_step(RUN, 1, "real-up"), steps.NOT_BORN)
        self.assertEqual(self.held(), (3000, 1500, 4))

    def test_steps_from_many_threads_at_once_are_each_applied(self):
        # Eight threads, each stepping real power up and back down 25 times.
        # Every step is carried out, since none can reach a limit, so with
        # no step lost the count is 400 and real power is back at 0 W.
        import threading

        self.tags.values.update({W: 0, VAR: 0, CHANGES: 0})
        replies = []
        old = sys.getswitchinterval()
        sys.setswitchinterval(1e-6)
        self.addCleanup(sys.setswitchinterval, old)

        def press():
            for _ in range(25):
                replies.append(steps.on_button("real-up"))
                replies.append(steps.on_button("real-down"))

        threads = [threading.Thread(target=press) for _ in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertTrue(all(r.startswith("held ") for r in replies))
        self.assertEqual(self.held(), (0, 0, 400))


SITE = (77, None)
HELD = (3000, 1500, 0)


class Lease(unittest.TestCase):
    def test_no_lease_while_the_site_isnt_online(self):
        self.assertEqual(lease.next_lease(0, None, HELD, None), (None, None))

    def test_the_first_lease_quotes_the_birth_and_carries_the_held_setpoints(self):
        sent_lease, sent = lease.next_lease(1000, SITE, HELD, None)
        self.assertEqual(
            sent_lease,
            {
                "Lease/issuer": 1,
                "Lease/boot_nonce": 77,
                "Lease/sequence": 1,
                "Lease/setpoint_w": 3000,
                "Lease/setpoint_var": 1500,
                "Lease/duration_ms": 6000,
            },
        )
        self.assertEqual(sent, (77, 1, 1000, 0))

    def test_the_sequence_starts_above_the_last_one_the_site_accepted(self):
        sent_lease, _ = lease.next_lease(0, (77, 4), HELD, None)
        self.assertEqual(sent_lease["Lease/sequence"], 5)

    def test_leases_are_renewed_every_third_of_the_duration(self):
        sent_lease, sent = lease.next_lease(0, SITE, HELD, None)
        times = []
        for now_ms in range(0, 10001, 100):
            sent_lease, sent = lease.next_lease(now_ms, SITE, HELD, sent)
            if sent_lease is not None:
                times.append((now_ms, sent_lease["Lease/sequence"]))
        self.assertEqual(times, [(2000, 2), (4000, 3), (6000, 4), (8000, 5), (10000, 6)])

    def test_a_change_to_the_held_setpoints_sends_a_fresh_lease_at_once(self):
        _, sent = lease.next_lease(0, SITE, HELD, None)
        self.assertEqual(lease.next_lease(500, SITE, HELD, sent)[0], None)
        sent_lease, sent = lease.next_lease(500, SITE, (3500, 1500, 1), sent)
        self.assertEqual(sent_lease["Lease/sequence"], 2)
        self.assertEqual(sent_lease["Lease/setpoint_w"], 3500)
        self.assertEqual(lease.next_lease(2499, SITE, (3500, 1500, 1), sent)[0], None)
        self.assertEqual(lease.next_lease(2500, SITE, (3500, 1500, 1), sent)[0]["Lease/sequence"], 3)

    def test_a_new_boot_nonce_starts_the_leases_over(self):
        _, sent = lease.next_lease(0, SITE, HELD, None)
        _, sent = lease.next_lease(2000, SITE, HELD, sent)
        sent_lease, sent = lease.next_lease(2100, (78, None), HELD, sent)
        self.assertEqual(sent_lease["Lease/boot_nonce"], 78)
        self.assertEqual(sent_lease["Lease/sequence"], 1)

    def test_a_rebirth_with_a_higher_last_lease_raises_the_sequence(self):
        _, sent = lease.next_lease(0, SITE, HELD, None)
        sent_lease, _ = lease.next_lease(2000, (77, 40), HELD, sent)
        self.assertEqual(sent_lease["Lease/sequence"], 41)

    def test_held_setpoints_outside_the_rating_send_no_lease(self):
        self.assertEqual(lease.next_lease(0, SITE, (4500, 2180, 0), None), (None, None))
        self.assertEqual(lease.next_lease(0, SITE, (5001, 0, 0), None), (None, None))

    def test_a_clock_that_goes_back_sends_a_lease_rather_than_waiting(self):
        _, sent = lease.next_lease(10000, SITE, HELD, None)
        self.assertIsNotNone(lease.next_lease(9000, SITE, HELD, sent)[0])

    def test_no_lease_once_the_sequence_numbers_run_out(self):
        last = lease.LAST_SEQUENCE
        self.assertEqual(lease.next_lease(0, (77, last), HELD, None), (None, None))
        sent_lease, _ = lease.next_lease(0, (77, last - 1), HELD, None)
        self.assertEqual(sent_lease["Lease/sequence"], last)


if __name__ == "__main__":
    unittest.main()
