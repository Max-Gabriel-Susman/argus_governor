#!/usr/bin/env python3
"""Tests for the simulated battery, on a fake clock: every call takes the
time, so nothing here sleeps.

    .venv/bin/python -m unittest discover -s sim/battery -v
"""

import os
import random
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import battery  # noqa: E402
from battery import Battery, Config  # noqa: E402

KW = 1_000_000  # in milliwatts


def running(config=Config(), now=0, w_mw=0, var_mvar=0):
    """A battery enabled, beating at `now`, with both setpoints applied."""
    b = Battery(config, now)
    b.set('enable', 1, now)
    b.set('wset_ena', 1, now)
    b.set('varset_ena', 1, now)
    b.set('wset_mw', w_mw, now)
    b.set('varset_mvar', var_mvar, now)
    b.beat(1, now)
    return b


def keep_beating(b, until, every=500):
    t = b.now_ms
    while t < until:
        t = min(until, t + every)
        b.beat(b.heartbeat + 1, t)


class Ramp(unittest.TestCase):
    def test_the_output_ramps_to_its_setpoint_at_the_ramp_rate(self):
        b = running(w_mw=3 * KW)
        keep_beating(b, 1000)
        self.assertEqual(b.output_mw, 2 * KW)
        keep_beating(b, 1500)
        self.assertEqual(b.output_mw, 3 * KW)
        keep_beating(b, 5000)
        self.assertEqual(b.output_mw, 3 * KW)

    def test_reactive_output_ramps_the_same_way(self):
        b = running(var_mvar=-1_500_000)
        keep_beating(b, 500)
        self.assertEqual(b.output_mvar, -1_000_000)
        keep_beating(b, 1000)
        self.assertEqual(b.output_mvar, -1_500_000)

    def test_setpoints_are_held_to_the_ratings(self):
        b = running(w_mw=-9 * KW, var_mvar=9 * KW)
        keep_beating(b, 10_000)
        self.assertEqual(b.output_mw, -5 * KW)
        self.assertEqual(b.output_mvar, 2_200_000)



class ThePlcsSide(unittest.TestCase):
    """Linked to the PLC: relay 2 as the enable wire, the contactor's
    feedback as whether the bank is isolated."""

    def test_without_a_link_the_enable_register_alone_counts(self):
        b = running(w_mw=2 * KW)
        keep_beating(b, 2000)
        self.assertIsNone(b.plc_enable)
        self.assertEqual(b.output_mw, 2 * KW)

    def test_the_wire_off_holds_the_output_at_zero_and_reads_stopped(self):
        b = running(w_mw=2 * KW)
        b.plc(False, False, 0)
        keep_beating(b, 2000)
        self.assertEqual(b.output_mw, 0)
        self.assertEqual(b.state(), battery.STOPPED)

    def test_the_wire_dropping_ramps_the_output_down_at_the_ramp_rate(self):
        b = running(w_mw=3 * KW)
        b.plc(True, False, 0)
        keep_beating(b, 2000)
        self.assertEqual(b.output_mw, 3 * KW)
        b.plc(False, False, 2000)
        keep_beating(b, 2500)
        self.assertEqual(b.output_mw, 2 * KW)
        keep_beating(b, 3500)
        self.assertEqual(b.output_mw, 0)

    def test_an_open_contactor_stops_the_current_at_once(self):
        b = running(w_mw=3 * KW)
        b.plc(True, False, 0)
        keep_beating(b, 2000)
        b.plc(True, True, 2000)
        keep_beating(b, 2001)
        self.assertEqual(b.output_mw, 0)
        self.assertEqual(b.output_mvar, 0)

    def test_closing_the_contactor_again_ramps_up_from_zero(self):
        b = running(w_mw=3 * KW)
        b.plc(True, True, 0)
        keep_beating(b, 1000)
        self.assertEqual(b.output_mw, 0)
        b.plc(True, False, 1000)
        keep_beating(b, 1500)
        self.assertEqual(b.output_mw, 1 * KW)

class Gates(unittest.TestCase):
    def test_without_the_enable_the_output_stays_at_zero(self):
        b = running(w_mw=3 * KW)
        b.set('enable', 0, 0)
        keep_beating(b, 3000)
        self.assertEqual((b.output_mw, b.output_mvar), (0, 0))
        self.assertEqual(b.state(), battery.STOPPED)

    def test_before_the_first_beat_the_output_stays_at_zero(self):
        b = Battery(Config(), 0)
        for name, value in (('enable', 1), ('wset_ena', 1), ('wset_mw', 3 * KW)):
            b.set(name, value, 0)
        b.advance(5000)
        self.assertEqual(b.output_mw, 0)
        self.assertEqual(b.state(), battery.HEARTBEAT_LOST)

    def test_writing_the_same_heartbeat_again_is_no_beat(self):
        b = running(w_mw=3 * KW)
        for t in range(500, 4000, 500):
            b.beat(1, t)
        self.assertEqual(b.output_mw, 0)

    def test_a_disabled_setpoint_counts_as_zero(self):
        b = running(w_mw=3 * KW, var_mvar=KW)
        b.set('wset_ena', 0, 0)
        keep_beating(b, 3000)
        self.assertEqual((b.output_mw, b.output_mvar), (0, KW))

    def test_a_setpoint_in_a_percentage_mode_counts_as_zero(self):
        b = running(w_mw=3 * KW, var_mvar=KW)
        b.set('wset_mod', 0, 0)
        b.set('varset_mod', 3, 0)
        keep_beating(b, 3000)
        self.assertEqual((b.output_mw, b.output_mvar), (0, 0))


class Heartbeat(unittest.TestCase):
    def test_when_the_heartbeat_stops_the_output_ramps_to_zero_by_itself(self):
        b = running(w_mw=4 * KW, var_mvar=2 * KW)
        keep_beating(b, 3000)
        self.assertEqual(b.output_mw, 4 * KW)
        last = b.last_beat_ms
        # Held until the timeout, then down at the ramp rate.
        b.advance(last + 2000)
        self.assertEqual(b.output_mw, 4 * KW)
        self.assertEqual(b.state(), battery.HEARTBEAT_LOST)
        b.advance(last + 2000 + 1000)
        self.assertEqual((b.output_mw, b.output_mvar), (2 * KW, 0))
        b.advance(last + 2000 + 2000)
        self.assertEqual(b.output_mw, 0)

    def test_a_lost_heartbeat_clears_the_setpoints(self):
        b = running(w_mw=4 * KW, var_mvar=KW)
        b.advance(2000)
        self.assertEqual((b.wset_mw, b.varset_mvar), (0, 0))
        # The master comes back: it starts from 0 W, not the old setpoint.
        keep_beating(b, 6000)
        self.assertEqual((b.output_mw, b.output_mvar), (0, 0))

    def test_a_setpoint_written_while_lost_waits_for_the_beat_that_revives(self):
        b = running(w_mw=4 * KW)
        keep_beating(b, 2000)
        b.advance(6000)  # lost at 4000, and down to 0 by 6000
        self.assertEqual((b.output_mw, b.wset_mw), (0, 0))
        # Written while lost: kept, but the battery stays at 0 meanwhile.
        b.set('wset_mw', 2 * KW, 6000)
        b.advance(6500)
        self.assertEqual((b.output_mw, b.wset_mw), (0, 2 * KW))
        b.set('wset_mw', 3 * KW, 6999)
        self.assertEqual((b.output_mw, b.wset_mw), (0, 3 * KW))
        # The beat 1 ms later revives it on that setpoint.
        b.beat(b.heartbeat + 1, 7000)
        self.assertEqual(b.wset_mw, 3 * KW)
        b.advance(7500)
        self.assertEqual(b.output_mw, KW)
        keep_beating(b, 9000)
        self.assertEqual(b.output_mw, 3 * KW)

    def test_the_ramp_turns_at_the_expiry_even_inside_one_step(self):
        # The expiry, at 1050 ms, falls inside the step from 1000 to 1100:
        # up at 2 kW a second until 1050, then down.
        b = running(Config(heartbeat_timeout_ms=1050), w_mw=4 * KW)
        b.advance(1100)
        self.assertEqual(b.output_mw, 2 * KW)

    def test_a_heartbeat_inside_the_timeout_keeps_the_output(self):
        b = running(w_mw=KW)
        keep_beating(b, 60_000, every=1999)
        self.assertEqual(b.output_mw, KW)
        self.assertEqual(b.state(), battery.RUNNING)

    def test_the_timeout_counts_from_the_last_change_whatever_the_reads(self):
        b = running(w_mw=KW)
        keep_beating(b, 1000)
        # Lots of advancing (reads), no beats: still lost at last + timeout.
        for t in range(1000, 2999, 7):
            b.advance(t)
        self.assertEqual(b.state(), battery.RUNNING)
        b.advance(3000)
        self.assertEqual(b.state(), battery.HEARTBEAT_LOST)

    def test_the_heartbeat_age_at_which_each_output_reached_zero_is_recorded(self):
        b = running(w_mw=3 * KW, var_mvar=1_500_000)
        keep_beating(b, 2000)
        last = b.last_beat_ms
        self.assertEqual((b.zero_w_age_ms, b.zero_var_age_ms), (None, None))
        # Lost at 2 s; at 2 kW a second, 1500 var is gone 0.75 s later and
        # 3000 W 1.5 s later, read in steps that don't land on either.
        for t in range(last, last + 6000, 333):
            b.advance(t)
        self.assertEqual((b.zero_w_age_ms, b.zero_var_age_ms), (3500, 2750))

    def test_a_charging_output_is_timed_the_same_way(self):
        b = running(w_mw=-3 * KW)
        keep_beating(b, 2000)
        b.advance(b.last_beat_ms + 6000)
        self.assertEqual(b.zero_w_age_ms, 3500)

    def test_a_zero_age_is_rounded_up_to_the_millisecond_the_output_was_first_zero(self):
        # 3001 W takes 1500.5 ms to ramp out: first 0 in the 1501st.
        b = running(w_mw=3_001_000)
        keep_beating(b, 2000)
        b.advance(b.last_beat_ms + 6000)
        self.assertEqual(b.zero_w_age_ms, 3501)

    def test_an_output_already_zero_when_the_heartbeat_is_lost_counts_from_the_timeout(self):
        b = running(w_mw=3 * KW)
        keep_beating(b, 2000)
        b.advance(b.last_beat_ms + 6000)
        self.assertEqual(b.zero_var_age_ms, 2000)

    def test_no_zero_age_is_recorded_while_the_heartbeat_is_alive(self):
        b = running(w_mw=3 * KW)
        b.set('wset_mw', 0, 0)
        keep_beating(b, 6000)
        self.assertEqual((b.output_mw, b.zero_w_age_ms), (0, None))

    def test_a_beat_that_revives_the_battery_clears_the_zero_ages(self):
        b = running(w_mw=3 * KW, var_mvar=KW)
        keep_beating(b, 2000)
        b.advance(b.last_beat_ms + 6000)
        self.assertIsNotNone(b.zero_w_age_ms)
        b.beat(b.heartbeat + 1, b.now_ms)
        self.assertEqual((b.zero_w_age_ms, b.zero_var_age_ms), (None, None))


class Energy(unittest.TestCase):
    def test_discharging_for_an_hour_takes_its_energy(self):
        b = running(w_mw=KW, config=Config(ramp_w_per_s=1_000_000))
        keep_beating(b, 3_600_000)
        # 1 kW for an hour less the first millisecond's ramp: 10% of 10 kWh.
        self.assertEqual(b.soc_milli_pct() // 100, 400)

    def test_charging_raises_the_state_of_charge(self):
        b = running(w_mw=-2 * KW, config=Config(ramp_w_per_s=1_000_000))
        keep_beating(b, 3_600_000)
        self.assertEqual(b.soc_milli_pct() // 100, 699)

    def test_an_empty_battery_stops_discharging(self):
        b = running(w_mw=5 * KW, config=Config(capacity_wh=1, start_soc_permille=100))
        keep_beating(b, 60_000)
        self.assertEqual(b.energy_uj, 0)
        self.assertEqual(b.output_mw, 0)

    def test_a_full_battery_stops_charging(self):
        b = running(w_mw=-5 * KW, config=Config(capacity_wh=1, start_soc_permille=900))
        keep_beating(b, 60_000)
        self.assertEqual(b.soc_milli_pct(), 100_000)
        self.assertEqual(b.output_mw, 0)


class Properties(unittest.TestCase):
    """Random runs against the promise the heartbeat makes, beside a plain
    model of it: once the timeout has passed since the last change, the
    output's magnitude never rises, and it reaches 0 within the timeout plus
    its magnitude at that moment over the ramp rate, at the zero age the
    battery records."""

    def run_one(self, rng):
        config = Config(ramp_w_per_s=rng.choice([500, 2000, 7000]),
                        heartbeat_timeout_ms=rng.choice([100, 1000, 2000]))
        b = running(config)
        t = 0
        # A busy master: setpoints, enables and beats at random times.
        for _ in range(rng.randrange(1, 60)):
            t += rng.randrange(1, 400)
            action = rng.randrange(5)
            if action == 0:
                b.set('wset_mw', rng.randrange(-8 * KW, 8 * KW), t)
            elif action == 1:
                b.set('varset_mvar', rng.randrange(-3 * KW, 3 * KW), t)
            elif action == 2:
                b.set('enable', rng.choice([0, 1, 1, 1]), t)
            else:
                b.beat(b.heartbeat + 1, t)
        # Then the beats stop, and the master keeps writing setpoints, at
        # random times that may land on either side of the expiry.
        ramp = config.ramp_w_per_s
        expiry = b.last_beat_ms + config.heartbeat_timeout_ms
        b.advance(t)
        if b.now_ms >= expiry:
            return  # the busy part ran past the expiry
        prev = None
        while True:
            if b.now_ms <= expiry:
                # The model: the most each magnitude can be at the expiry,
                # from the last look before it and the ramp rate.
                env_w = abs(b.output_mw) + ramp * (expiry - b.now_ms)
                env_var = abs(b.output_mvar) + ramp * (expiry - b.now_ms)
                bound = expiry + max(env_w, env_var) // ramp + 1
            else:
                fall = ramp * (b.now_ms - expiry)
                self.assertLessEqual(abs(b.output_mw), max(0, env_w - fall))
                self.assertLessEqual(abs(b.output_mvar), max(0, env_var - fall))
                if prev is not None:
                    self.assertLessEqual(abs(b.output_mw), prev[0])
                    self.assertLessEqual(abs(b.output_mvar), prev[1])
                prev = (abs(b.output_mw), abs(b.output_mvar))
                # The zero ages agree with what a reader sees: none while an
                # output is above 0, and once it's 0, no later than now and
                # no later than the model's bound.
                age = b.now_ms - b.last_beat_ms
                for output, zero in ((b.output_mw, b.zero_w_age_ms),
                                     (b.output_mvar, b.zero_var_age_ms)):
                    if output != 0:
                        self.assertIsNone(zero)
                    else:
                        self.assertIsNotNone(zero)
                        self.assertLessEqual(zero, age)
                        self.assertGreaterEqual(zero, config.heartbeat_timeout_ms)
                        self.assertLessEqual(b.last_beat_ms + zero, bound)
                if b.now_ms >= bound:
                    self.assertEqual((b.output_mw, b.output_mvar), (0, 0))
                if b.now_ms > bound + 1000:
                    return
            t = b.now_ms + rng.randrange(1, 300)
            if rng.random() < 0.3:
                b.set('wset_mw', rng.randrange(-8 * KW, 8 * KW), t)
            elif rng.random() < 0.3:
                b.set('enable', 1, t)
            else:
                b.advance(t)

    def test_after_the_heartbeat_stops_the_output_only_falls_and_reaches_zero_in_time(self):
        rng = random.Random(20261130)
        for _ in range(400):
            self.run_one(rng)

    def test_the_output_never_moves_faster_than_the_ramp_or_past_the_ratings(self):
        rng = random.Random(7)
        for _ in range(200):
            config = Config(ramp_w_per_s=rng.choice([500, 2000]))
            b = running(config)
            for _ in range(100):
                before = (b.output_mw, b.output_mvar, b.now_ms)
                t = b.now_ms + rng.randrange(0, 250)
                choice = rng.randrange(3)
                if choice == 0:
                    b.set('wset_mw', rng.randrange(-9 * KW, 9 * KW), t)
                elif choice == 1:
                    b.set('varset_mvar', rng.randrange(-4 * KW, 4 * KW), t)
                else:
                    b.beat(b.heartbeat + 1, t)
                dt = b.now_ms - before[2]
                self.assertLessEqual(abs(b.output_mw - before[0]), config.ramp_w_per_s * dt)
                self.assertLessEqual(abs(b.output_mvar - before[1]), config.ramp_w_per_s * dt)
                self.assertLessEqual(abs(b.output_mw), config.w_max * 1000)
                self.assertLessEqual(abs(b.output_mvar), config.var_max * 1000)
                self.assertTrue(0 <= b.energy_uj <= b.capacity_uj)

    def test_time_going_backwards_changes_nothing(self):
        b = running(w_mw=KW)
        keep_beating(b, 1000)
        before = (b.now_ms, b.output_mw, b.energy_uj)
        b.advance(500)
        self.assertEqual((b.now_ms, b.output_mw, b.energy_uj), before)


if __name__ == '__main__':
    unittest.main()
