#!/usr/bin/env python3
"""Tests for the simulated device: both profiles, read and written the way a
Modbus master would, on a fake clock.

    .venv/bin/python -m unittest discover -s sim/battery -v
"""

import json
import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import regmap  # noqa: E402
from battery import Config  # noqa: E402
from device import Device  # noqa: E402
from regmap import ILLEGAL_ADDRESS, ILLEGAL_VALUE  # noqa: E402

PROFILES = os.path.join(HERE, '..', '..', 'profiles')
with open(os.path.join(PROFILES, 'sunspec.json'), encoding='utf-8') as f:
    PROFILE = json.load(f)


def device(name, now=0, **config):
    return Device(regmap.load(os.path.join(PROFILES, name)), Config(**config), now)


def address(dev, point):
    return dev.profile.point(point).address


def words(dev, kind, raw):
    return regmap.encode_raw(kind, raw, dev.profile.word_order)


def read_value(dev, point, now):
    """A point's engineering value, read and scaled the way a master would."""
    p = dev.profile.point(point)
    regs = dev.read(p.address, p.size, now)
    raw = regmap.decode_raw(p.kind, regs, dev.profile.word_order)
    sf = dev.profile.scale(p)
    if isinstance(p.sf, tuple):
        # Read the scale factor register too, as a SunSpec master does.
        sf = regmap.to_signed(dev.read(p.sf[1], 1, now)[0], 16)
    return raw * 10 ** sf


def beat(dev, now):
    a = address(dev, 'heartbeat')
    value = dev.read(a, 1, now)[0]
    assert dev.write(a, [(value + 1) & 0xFFFF], now) is None


class SunSpec(unittest.TestCase):
    def start(self, w=3000, var=1000):
        dev = device('sunspec.json')
        for point, raw in (('enable', 1), ('wset_ena', 1), ('varset_ena', 1)):
            self.assertIsNone(dev.write(address(dev, point), [raw], 0))
        self.assertIsNone(dev.write(address(dev, 'wset'), words(dev, 'int32', w), 0))
        self.assertIsNone(dev.write(address(dev, 'varset'), words(dev, 'int32', var), 0))
        beat(dev, 0)
        return dev

    def test_a_master_that_enables_beats_and_sets_gets_its_output(self):
        dev = self.start()
        for t in range(500, 3001, 500):
            beat(dev, t)
        self.assertEqual(read_value(dev, 'w', 3000), 3000)
        self.assertEqual(read_value(dev, 'var', 3000), 1000)
        self.assertEqual(read_value(dev, 'state', 3000), 1)
        # Both W points, 701's and 802's, read the same.
        self.assertEqual(dev.read(40348, 1, 3000), dev.read(40080, 1, 3000))

    def test_the_state_of_charge_reads_in_tenths_of_a_percent_with_its_scale_factor(self):
        dev = device('sunspec.json', start_soc_permille=437)
        self.assertEqual(dev.read(address(dev, 'soc'), 1, 0), [437])
        self.assertEqual(regmap.to_signed(dev.read(40300, 1, 0)[0], 16), -1)
        self.assertAlmostEqual(read_value(dev, 'soc', 0), 43.7)
        # 802's SoC reads the same, with its own scale factor.
        self.assertEqual(dev.read(40312, 1, 0), [437])

    def test_the_whole_map_reads_in_one_request(self):
        dev = device('sunspec.json')
        start, count = dev.profile.ranges[0]
        regs = dev.read(start, count, 0)
        self.assertEqual(len(regs), count)
        self.assertEqual(regs[:2], [0x5375, 0x6E53])
        self.assertEqual(regs[-2:], [0xFFFF, 0])

    def test_reading_past_the_end_marker_is_an_illegal_address(self):
        dev = device('sunspec.json')
        start, count = dev.profile.ranges[0]
        self.assertEqual(dev.read(start + count - 1, 2, 0), ILLEGAL_ADDRESS)
        self.assertEqual(dev.read(39999, 1, 0), ILLEGAL_ADDRESS)

    def test_writing_a_read_only_register_is_an_illegal_address(self):
        dev = device('sunspec.json')
        self.assertEqual(dev.write(address(dev, 'w'), [1], 0), ILLEGAL_ADDRESS)
        self.assertEqual(dev.write(40000, [1], 0), ILLEGAL_ADDRESS)

    def test_a_32_bit_setpoint_written_in_half_is_refused(self):
        dev = device('sunspec.json')
        self.assertEqual(dev.write(address(dev, 'wset'), [0], 0), ILLEGAL_VALUE)
        self.assertEqual(dev.write(address(dev, 'wset') + 1, [0], 0), ILLEGAL_VALUE)

    def test_an_enum_value_the_point_does_not_have_is_refused(self):
        dev = device('sunspec.json')
        self.assertEqual(dev.write(address(dev, 'wset_ena'), [2], 0), ILLEGAL_VALUE)
        self.assertEqual(dev.write(address(dev, 'enable'), [7], 0), ILLEGAL_VALUE)

    def test_a_refused_write_changes_nothing_even_in_part(self):
        dev = device('sunspec.json')
        ena = address(dev, 'wset_ena')
        # WSetEna then WSetMod with a bad mode: neither is applied.
        self.assertEqual(dev.write(ena, [1, 5], 0), ILLEGAL_VALUE)
        self.assertEqual(dev.read(ena, 2, 0), [0, 1])

    def test_negative_setpoints_charge(self):
        dev = self.start(w=-2000, var=-500)
        for t in range(500, 3001, 500):
            beat(dev, t)
        self.assertEqual(read_value(dev, 'w', 3000), -2000)
        self.assertEqual(read_value(dev, 'var', 3000), -500)

    def test_when_the_master_stops_beating_the_output_reaches_zero_and_the_setpoint_reads_zero(self):
        dev = self.start()
        for t in range(500, 3001, 500):
            beat(dev, t)
        self.assertEqual(read_value(dev, 'w', 4999), 3000)
        # The last beat was at 3000, the timeout is 2 s, and 3 kW takes 1.5 s.
        self.assertEqual(read_value(dev, 'state', 5000), 2)
        self.assertEqual(read_value(dev, 'w', 6500), 0)
        self.assertEqual(read_value(dev, 'wset', 6500), 0)
        self.assertEqual(read_value(dev, 'varset', 6500), 0)

    def test_the_vendor_model_reports_the_heartbeat_timeout(self):
        dev = device('sunspec.json', heartbeat_timeout_ms=750)
        self.assertEqual(read_value(dev, 'heartbeat_timeout_ms', 0), 750)

    def test_the_ratings_read_from_the_battery_model(self):
        dev = device('sunspec.json', capacity_wh=12_000, w_max=4000)
        self.assertEqual(read_value(dev, 'wh_rating', 0), 12_000)
        self.assertEqual(read_value(dev, 'w_max', 0), 4000)
        self.assertEqual(read_value(dev, 'wh_avail', 0), 6000)

    def test_the_battery_banks_mandatory_points_read_as_sunspec_defines_them(self):
        dev = device('sunspec.json', capacity_wh=12_000)

        def at(name):
            entry = next(c for c in PROFILE['constants'] + PROFILE['points'] if c['name'] == name)
            return entry['address']

        # Fixed: single phase, remote control, lithium ion, connected, and
        # no events in Evt2 or the vendor's bitfields.
        for name, raw in (('701.ACType', 0), ('802.LocRemCtl', 0), ('802.Typ', 4), ('802.State', 3)):
            self.assertEqual(dev.read(at(name), 1, 0), [raw], msg=name)
        for name in ('802.Evt2', '802.EvtVnd1', '802.EvtVnd2'):
            self.assertEqual(dev.read(at(name), 2, 0), [0, 0], msg=name)
        # The bank's voltage, and the charge rating at it: 12 kWh at 400 V.
        self.assertEqual(read_value(dev, 'v_dc', 0), 400)
        self.assertEqual(read_value(dev, 'ah_rating', 0), 30)
        # Every scale factor reads as a number, none as "not implemented".
        for name in ('AHRtg_SF', 'V_SF', 'CellV_SF', 'A_SF', 'AMax_SF'):
            self.assertNotEqual(dev.read(at(f'802.{name}'), 1, 0), [0x8000], msg=name)

    def test_the_dc_current_is_the_output_over_the_banks_voltage_in_tenths_of_an_amp(self):
        dev = self.start(w=3000)
        for t in range(500, 3001, 500):
            beat(dev, t)
        self.assertEqual(dev.read(address(dev, 'a_dc'), 1, 3000), [75])
        self.assertAlmostEqual(read_value(dev, 'a_dc', 3000), 7.5)
        dev = self.start(w=-1000)
        for t in range(500, 3001, 500):
            beat(dev, t)
        self.assertAlmostEqual(read_value(dev, 'a_dc', 3000), -2.5)

    def test_evt1_shows_a_communication_error_while_the_heartbeat_is_lost(self):
        dev = self.start()
        evt1 = address(dev, 'events')
        beat(dev, 1000)
        self.assertEqual(dev.read(evt1, 2, 2999), [0, 0])
        self.assertEqual(dev.read(evt1, 2, 3000), [0, 1])
        beat(dev, 3500)
        self.assertEqual(dev.read(evt1, 2, 3500), [0, 0])

    def test_an_alarm_reset_is_taken_and_reads_0_as_it_is_done_at_once(self):
        dev = device('sunspec.json')
        reset = address(dev, 'alarm_reset')
        self.assertIsNone(dev.write(reset, [1], 0))
        self.assertEqual(dev.read(reset, 1, 0), [0])
        self.assertEqual(dev.write(reset, [2], 0), ILLEGAL_VALUE)

    def test_set_op_and_set_inv_state_take_their_listed_values_and_change_nothing_else(self):
        dev = self.start()
        for t in range(500, 3001, 500):
            beat(dev, t)
        op, inv = address(dev, 'set_op'), address(dev, 'set_inv_state')
        self.assertEqual(dev.read(op, 1, 3000), [1])
        self.assertEqual(dev.read(inv, 1, 3000), [1])
        self.assertIsNone(dev.write(op, [2], 3000))
        self.assertIsNone(dev.write(inv, [3], 3000))
        self.assertEqual(dev.read(op, 1, 3000), [2])
        self.assertEqual(dev.read(inv, 1, 3000), [3])
        self.assertEqual(dev.write(op, [3], 3000), ILLEGAL_VALUE)
        self.assertEqual(dev.write(inv, [0], 3000), ILLEGAL_VALUE)
        beat(dev, 3400)
        self.assertEqual(read_value(dev, 'w', 3400), 3000)
        self.assertEqual(read_value(dev, 'state', 3400), 1)


class Awkward(unittest.TestCase):
    def test_a_setpoint_write_is_refused_until_the_write_enable_holds_its_value(self):
        dev = device('vendor-awkward.json')
        wset = address(dev, 'wset')
        unlock = address(dev, 'write_enable')
        self.assertEqual(dev.write(wset, words(dev, 'int32', 300), 0), ILLEGAL_VALUE)
        self.assertIsNone(dev.write(unlock, [1], 0))
        self.assertEqual(dev.write(wset, words(dev, 'int32', 300), 0), ILLEGAL_VALUE)
        self.assertIsNone(dev.write(unlock, [0x55AA], 0))
        self.assertIsNone(dev.write(wset, words(dev, 'int32', 300), 0))
        self.assertEqual(read_value(dev, 'wset', 0), 3000)
        # Locked again, and the setpoint stays as it was.
        self.assertIsNone(dev.write(unlock, [0], 0))
        self.assertEqual(dev.write(address(dev, 'varset'), words(dev, 'int32', 10), 0), ILLEGAL_VALUE)
        self.assertEqual(read_value(dev, 'wset', 0), 3000)

    def test_a_write_enable_rule_may_name_another_writable_point(self):
        with open(os.path.join(PROFILES, 'vendor-awkward.json'), encoding='utf-8') as f:
            data = json.load(f)
        data['write_enable'] = {'point': 'enable', 'value': 1, 'guards': ['wset', 'varset']}
        dev = Device(regmap.Profile(data), Config(), 0)
        wset = address(dev, 'wset')
        self.assertEqual(dev.write(wset, words(dev, 'int32', 300), 0), ILLEGAL_VALUE)
        self.assertIsNone(dev.write(address(dev, 'enable'), [1], 0))
        self.assertIsNone(dev.write(wset, words(dev, 'int32', 300), 0))
        self.assertEqual(read_value(dev, 'wset', 0), 3000)
        self.assertIsNone(dev.write(address(dev, 'enable'), [0], 0))
        self.assertEqual(dev.write(wset, words(dev, 'int32', 100), 0), ILLEGAL_VALUE)

    def test_the_heartbeat_and_enable_are_not_guarded(self):
        dev = device('vendor-awkward.json')
        self.assertIsNone(dev.write(address(dev, 'enable'), [1], 0))
        beat(dev, 0)

    def test_its_32_bit_values_go_low_word_first_in_tens_of_watts(self):
        dev = device('vendor-awkward.json')
        self.assertIsNone(dev.write(address(dev, 'enable'), [1], 0))
        self.assertIsNone(dev.write(address(dev, 'write_enable'), [0x55AA], 0))
        # -250 tens of watts, low word first: 0xFF06, then 0xFFFF.
        self.assertIsNone(dev.write(address(dev, 'wset'), [0xFF06, 0xFFFF], 0))
        for t in range(0, 3001, 500):
            beat(dev, t)
        self.assertEqual(dev.read(address(dev, 'w'), 2, 3000), [0xFF06, 0xFFFF])
        self.assertEqual(read_value(dev, 'w', 3000), -2500)

    def test_its_state_of_charge_reads_in_hundredths_of_a_percent(self):
        dev = device('vendor-awkward.json', start_soc_permille=437)
        self.assertEqual(dev.read(address(dev, 'soc'), 1, 0), [4370])

    def test_the_gap_between_its_blocks_is_an_illegal_address(self):
        dev = device('vendor-awkward.json')
        self.assertEqual(dev.read(1000, 18, 0), ILLEGAL_ADDRESS)
        self.assertEqual(dev.read(1008, 1, 0), ILLEGAL_ADDRESS)
        self.assertEqual(len(dev.read(1000, 8, 0)), 8)

    def test_the_unlock_and_the_setpoint_cannot_go_in_one_write(self):
        dev = device('vendor-awkward.json')
        # 1013 sits between them and belongs to nothing.
        self.assertEqual(dev.write(1012, [0x55AA, 0, 300, 0], 0), ILLEGAL_ADDRESS)

    def test_with_no_gate_registers_the_setpoint_applies_once_enabled_and_beating(self):
        dev = device('vendor-awkward.json')
        self.assertIsNone(dev.write(address(dev, 'write_enable'), [0x55AA], 0))
        self.assertIsNone(dev.write(address(dev, 'wset'), words(dev, 'int32', 100), 0))
        self.assertIsNone(dev.write(address(dev, 'varset'), words(dev, 'int32', -50), 0))
        self.assertIsNone(dev.write(address(dev, 'enable'), [1], 0))
        for t in range(0, 3001, 500):
            beat(dev, t)
        self.assertEqual(read_value(dev, 'w', 3000), 1000)
        self.assertEqual(read_value(dev, 'var', 3000), -500)


class Status(unittest.TestCase):
    def test_the_status_line_shows_the_output_in_whole_watts(self):
        dev = device('sunspec.json')
        line = dev.status(0)
        self.assertTrue(line.startswith('battery t_ms=0 output_w=0 output_var=0 soc_permille=500'))
        self.assertIn('state=stopped w_zero_age_ms=none var_zero_age_ms=none heartbeat_age_ms=none',
                      line)

    def test_the_status_line_carries_the_ages_at_which_the_outputs_reached_zero(self):
        dev = device('sunspec.json')
        for point, raw in (('enable', 1), ('wset_ena', 1), ('varset_ena', 1)):
            self.assertIsNone(dev.write(address(dev, point), [raw], 0))
        self.assertIsNone(dev.write(address(dev, 'wset'), words(dev, 'int32', 3000), 0))
        self.assertIsNone(dev.write(address(dev, 'varset'), words(dev, 'int32', 1500), 0))
        for t in range(0, 2001, 500):
            beat(dev, t)
        # The last beat at 2 s: lost at 4 s, both outputs gone by 5.5 s.
        line = dev.status(8000)
        self.assertIn('state=heartbeat_lost w_zero_age_ms=3500 var_zero_age_ms=2750 '
                      'heartbeat_age_ms=6000', line)


if __name__ == '__main__':
    unittest.main()
