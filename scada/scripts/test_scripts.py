"""Tests for the plain-Python parts of Ignition's scripts.

Run from the repository's root with Python 3:

    python3 -m unittest discover -s scada/scripts -v

They check stepping.py against step-cases.txt and against a plain model,
Steps in steps.py against the cases of crates/sparkplug/src/input.rs's unit
tests, and next_lease in lease.py. Nothing here needs Ignition. They run on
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
