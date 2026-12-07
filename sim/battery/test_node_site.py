#!/usr/bin/env python3
"""Tests for the simulated site: the core's controller, through its Python
bindings, in front of the simulated battery, on a fake clock.

They need governor_core, built by scripts/core-py.sh. scripts/ci.sh builds it
and sets GOVERNOR_CORE_PY, and then a module that won't load fails the
tests. Run by hand without GOVERNOR_CORE_PY and without a build, they skip.

    scripts/core-py.sh
    .venv/bin/python -m unittest discover -s sim/battery -v
"""

import os
import random
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import battery  # noqa: E402
import node_site  # noqa: E402
from battery import Battery, Config  # noqa: E402

try:
    core = node_site.load_core()
except ImportError as e:
    if os.environ.get('GOVERNOR_CORE_PY'):
        raise
    core = None
    WHY = str(e)

NONCE = 0x5EED


def site(config=Config(), now=0):
    return node_site.Site(core, Battery(config, now), boot_nonce=NONCE, now_ms=now)


@unittest.skipIf(core is None, 'governor_core is not built' if core is None else '')
class Bindings(unittest.TestCase):
    def test_the_site_limits_are_the_nodes(self):
        # The constants come from governor_node::site, which the node is built
        # with; this only checks they cross intact.
        limits = core.site_limits()
        self.assertEqual(
            (limits.max_discharge, limits.max_charge, limits.soc_floor, limits.soc_ceiling,
             limits.max_inject, limits.max_absorb, limits.max_apparent, limits.max_ramp,
             limits.max_step_interval_ms),
            (5000, 5000, 100, 900, 2200, 2200, 5000, 1000, 200))
        self.assertEqual((core.SITE_ISSUER, core.MAX_LEASE_MS, core.PERIOD_MS), (1, 10_000, 100))
        self.assertEqual(limits, core.site_limits())

    def test_limits_are_checked_when_made(self):
        good = dict(max_discharge=1, max_charge=1, soc_floor=100, soc_ceiling=900, max_inject=1,
                    max_absorb=1, max_apparent=1, max_ramp=1, max_step_interval_ms=1)
        made = core.Limits(**dict(good, soc_floor=150, soc_ceiling=850, max_ramp=7))
        self.assertEqual({name: getattr(made, name) for name in good},
                         dict(good, soc_floor=150, soc_ceiling=850, max_ramp=7))
        # Made from the node's numbers, they're the node's limits.
        site_limits = core.site_limits()
        self.assertEqual(core.Limits(**{name: getattr(site_limits, name) for name in good}),
                         site_limits)
        with self.assertRaises(ValueError):
            core.Limits(**dict(good, soc_floor=901))
        with self.assertRaises(ValueError):
            core.Limits(**dict(good, soc_ceiling=1001))
        with self.assertRaises(OverflowError):
            core.Limits(**dict(good, max_discharge=-1))
        with self.assertRaises(TypeError):
            core.Limits(1, 1, 100, 900, 1, 1, 1, 1, 1)

    def test_a_boot_nonce_past_2_to_the_53_is_refused(self):
        with self.assertRaises(ValueError):
            core.Controller(core.site_limits(), issuer=1, max_lease_ms=1, boot_nonce=2**53, now_ms=0)

    def test_each_refusal_names_its_reason(self):
        s = site()
        self.assertEqual(s.offer(5, 3000, 0, 6000, 0), 6000)
        cases = [
            (dict(issuer=2), 'wrong_issuer'),
            (dict(boot_nonce=NONCE + 1), 'wrong_boot_nonce'),
            (dict(sequence=5), 'stale_sequence'),
            (dict(duration_ms=0), 'zero_duration'),
        ]
        for change, reason in cases:
            lease = dict(sequence=6, setpoint_w=-3000, reactive_var=0, duration_ms=6000, now_ms=0)
            lease.update(change)
            with self.subTest(reason), self.assertRaises(core.LeaseRejected) as caught:
                s.offer(**lease)
            self.assertEqual(caught.exception.args, (reason,))
        # None of them changed what's held.
        self.assertEqual(s.controller.lease_status(0), ('valid', 3000, 0, 6000))
        self.assertEqual(s.controller.last_lease_sequence, 5)

    def test_a_lease_is_held_to_the_longest_the_site_takes(self):
        s = site()
        self.assertEqual(s.offer(1, 1000, 0, 60_000, 0), core.MAX_LEASE_MS)


@unittest.skipIf(core is None, 'governor_core is not built')
class Site(unittest.TestCase):
    def test_the_battery_follows_a_lease_at_the_cores_ramp(self):
        s = site()
        s.offer(1, 3000, 0, 6000, 0)
        s.run(1000)
        # 1000 W a second is the core's ramp; the battery's own is 2000.
        self.assertEqual(s.controller.output_w, 1000)
        self.assertEqual(s.battery.output_mw, 900_000)  # one step behind
        s.run(3500)
        self.assertEqual((s.controller.output_w, s.battery.output_mw), (3000, 3_000_000))

    def test_when_the_lease_lapses_the_battery_ramps_to_zero_and_stays(self):
        s = site()
        s.offer(1, -2000, 1000, 4000, 0)
        s.run(4000)
        self.assertEqual(s.controller.lease_status(4000), ('lapsed', 0))
        # The controller has started down at its ramp; the battery is a step
        # behind, still at the lease's setpoint.
        self.assertEqual(s.controller.output_w, -1900)
        self.assertEqual(s.battery.output_mw, -2_000_000)
        s.run(7000)
        self.assertEqual((s.battery.output_mw, s.battery.output_mvar), (0, 0))
        # The node is still stepping, so the battery's own heartbeat is alive:
        # it's the core that took the output to 0.
        self.assertEqual(s.battery.state(), battery.RUNNING)

    def test_the_sites_limits_hold_whatever_the_battery_is_rated_for(self):
        # A battery rated well above the site: the 5000 W and 2200 var it
        # gets are the core's limits, not the battery's.
        s = site(Config(w_max=20_000, var_max=10_000, ramp_w_per_s=50_000))
        s.offer(1, 9000, 0, 10_000, 0)
        s.run(9000)
        self.assertEqual(s.battery.output_mw, 5_000_000)
        s.offer(2, 0, 9000, 10_000, 9000)
        s.run(18_000)
        self.assertEqual((s.battery.output_mw, s.battery.output_mvar), (0, 2_200_000))

    def test_reactive_power_gives_way_to_real_within_the_rating(self):
        s = site()
        s.offer(1, 4500, 2200, 10_000, 0)
        s.run(8000)
        # sqrt(5000^2 - 4500^2) is 2179.4: the room the rating leaves.
        self.assertEqual(s.controller.output_w, 4500)
        self.assertEqual(s.controller.reactive_var, 2179)
        self.assertEqual(s.battery.output_mvar // 1000, 2179)

    def _stops_at_the_bound(self, start_soc, setpoint, at_bound):
        # 300 Wh: 5000 W moves it a permille in about 0.2 s. The core takes
        # the output to 0 at its ramp, not at once, so the state of charge
        # goes past the bound by what that ramp-down lets through, and the
        # battery's step behind it: never more, and never further once the
        # output is 0.
        capacity_wh = 300
        s = site(Config(capacity_wh=capacity_wh, start_soc_permille=start_soc,
                        ramp_w_per_s=50_000))
        s.offer(1, setpoint, 0, 10_000, 0)
        at = None
        socs = []
        for t in range(100, 10_001, 100):
            before = s.controller.output_w
            s.step(t)
            socs.append(s.soc_permille())
            if at is None and at_bound(socs[-1]):
                at = before
            elif at is not None:
                self.assertLessEqual(abs(s.controller.output_w), abs(before))
        self.assertIsNotNone(at)
        self.assertEqual(s.controller.output_w, 0)
        joules = at * at / (2 * s.core.site_limits().max_ramp) + abs(at) * 0.2
        past = int(joules // (capacity_wh * 3.6)) + 1
        self.assertEqual(socs[-1], socs[-11])  # still for the last second
        return socs, past

    def test_discharging_stops_at_the_floor(self):
        socs, past = self._stops_at_the_bound(103, 5000, lambda soc: soc <= 100)
        self.assertGreaterEqual(min(socs), 100 - past)
        self.assertLess(100 - past, 99)  # the bound means something

    def test_charging_stops_at_the_ceiling(self):
        socs, past = self._stops_at_the_bound(897, -5000, lambda soc: soc >= 900)
        self.assertLessEqual(max(socs), 900 + past)

    def test_if_the_node_stops_the_batterys_own_timeout_still_brings_it_to_zero(self):
        s = site()
        s.offer(1, 3000, 0, 10_000, 0)
        s.run(4000)
        self.assertEqual(s.battery.output_mw, 3_000_000)
        # No more control steps: the lease is still valid, but nothing beats.
        s.battery.advance(4000 + 2000 + 1500)
        self.assertEqual(s.battery.state(), battery.HEARTBEAT_LOST)
        self.assertEqual(s.battery.output_mw, 0)

    def test_without_a_valid_lease_the_output_only_moves_toward_zero(self):
        # The core's first promise, over the simulated battery: random
        # leases from the host and from others, late, twice and from another
        # boot, at random times, and between control steps of random length.
        rng = random.Random(0x5EED)
        for trial in range(200):
            s = site(Config(start_soc_permille=rng.randrange(0, 1001)))
            now, sequence = 0, 0
            for _ in range(rng.randrange(1, 60)):
                now += rng.choice((50, 100, 100, 100, 250, 900, 3000))
                if rng.random() < 0.3:
                    sequence = max(0, sequence + rng.choice((-1, 0, 1, 1, 1)))
                    try:
                        s.offer(sequence, rng.randrange(-7000, 7001), rng.randrange(-3000, 3001),
                                rng.choice((0, 300, 2000, 6000, 30_000)), now,
                                issuer=rng.choice((1, 1, 1, 2)),
                                boot_nonce=rng.choice((NONCE, NONCE, NONCE, 7)))
                    except core.LeaseRejected:
                        pass
                before = (s.controller.output_mw, s.controller.output_mvar)
                valid = s.controller.lease_status(now)[0] == 'valid'
                s.step(now)
                after = (s.controller.output_mw, s.controller.output_mvar)
                if not valid:
                    for b, a in zip(before, after):
                        with self.subTest(trial=trial, now=now):
                            self.assertLessEqual(abs(a), abs(b))
                            self.assertTrue(a == 0 or (a > 0) == (b > 0))


if __name__ == '__main__':
    unittest.main()
