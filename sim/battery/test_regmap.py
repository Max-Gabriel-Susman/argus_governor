#!/usr/bin/env python3
"""Tests for the profiles: the register encodings, the scaling, the checks
a profile must pass, and the two profiles in profiles/.

    .venv/bin/python -m unittest discover -s sim/battery -v
"""

import copy
import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import regmap  # noqa: E402
from regmap import MILLI, Profile, ProfileError  # noqa: E402

PROFILES = os.path.join(HERE, '..', '..', 'profiles')

MINIMAL = {
    'name': 'minimal',
    'unit_id': 1,
    'word_order': 'high_first',
    'ranges': [{'start': 0, 'count': 10}],
    'constants': [{'name': 'W_SF', 'address': 9, 'type': 'sunssf', 'value': -2}],
    'points': [
        {'point': 'w', 'address': 0, 'type': 'int16', 'sf': {'address': 9}},
        {'point': 'wset', 'address': 2, 'type': 'int32', 'sf': 1, 'access': 'rw'},
        {'point': 'enable', 'address': 4, 'type': 'uint16', 'access': 'rw', 'values': [0, 1]},
    ],
}


def minimal(**changes):
    data = copy.deepcopy(MINIMAL)
    data.update(changes)
    return data


class Encoding(unittest.TestCase):
    def test_a_32_bit_value_goes_high_word_first_or_low_word_first(self):
        self.assertEqual(regmap.encode_raw('int32', 0x12345678, 'high_first'), [0x1234, 0x5678])
        self.assertEqual(regmap.encode_raw('int32', 0x12345678, 'low_first'), [0x5678, 0x1234])

    def test_negative_values_are_twos_complement_and_decode_back(self):
        for kind, value in (('int16', -1), ('int16', -32768), ('int32', -5000), ('int64', -2)):
            for order in ('high_first', 'low_first'):
                words = regmap.encode_raw(kind, value, order)
                self.assertEqual(regmap.decode_raw(kind, words, order), value, (kind, order))
        self.assertEqual(regmap.encode_raw('int32', -2, 'high_first'), [0xFFFF, 0xFFFE])

    def test_unsigned_values_decode_unsigned(self):
        self.assertEqual(regmap.decode_raw('uint16', [0xFFFF], 'high_first'), 0xFFFF)
        self.assertEqual(regmap.decode_raw('uint32', [0x0001, 0x8000], 'low_first'), 0x80000001)

    def test_a_value_outside_its_type_is_refused(self):
        with self.assertRaises(ProfileError):
            regmap.encode_raw('int16', 0x8000, 'high_first')
        with self.assertRaises(ProfileError):
            regmap.encode_raw('uint16', -1, 'high_first')

    def test_strings_are_two_ascii_characters_to_a_register_padded_with_nul(self):
        regs = regmap.constant_registers({'type': 'string', 'size': 2, 'value': 'SunS'}, 'low_first')
        self.assertEqual(regs, [0x5375, 0x6E53])
        regs = regmap.constant_registers({'type': 'string', 'size': 3, 'value': 'abc'}, 'high_first')
        self.assertEqual(regs, [0x6162, 0x6300, 0x0000])

    def test_not_implemented_is_sunspecs_pattern_for_the_type(self):
        def ni(kind, size=None):
            c = {'type': kind, 'value': None}
            if size:
                c['size'] = size
            return regmap.constant_registers(c, 'high_first')
        self.assertEqual(ni('int16'), [0x8000])
        self.assertEqual(ni('uint16'), [0xFFFF])
        self.assertEqual(ni('sunssf'), [0x8000])
        self.assertEqual(ni('int32'), [0x8000, 0])
        self.assertEqual(ni('uint64'), [0xFFFF] * 4)
        self.assertEqual(ni('string', 3), [0, 0, 0])

    def test_readings_off_the_end_of_a_type_stop_short_of_not_implemented(self):
        self.assertEqual(regmap.clamp_raw('int16', -40000), -32767)
        self.assertEqual(regmap.clamp_raw('int16', 40000), 32767)
        self.assertEqual(regmap.clamp_raw('uint16', 70000), 0xFFFE)
        self.assertEqual(regmap.clamp_raw('uint16', -3), 0)


class Scaling(unittest.TestCase):
    def test_a_scale_factor_is_a_power_of_ten_on_the_raw_value(self):
        # 1234.5 W at sf -1 is 12345; at sf 1 it's 123 (tens of watts).
        self.assertEqual(regmap.to_raw(1_234_500, -1, MILLI), 12345)
        self.assertEqual(regmap.to_raw(1_234_500, 1, MILLI), 123)
        self.assertEqual(regmap.from_raw(123, 1, MILLI), 1_230_000)
        self.assertEqual(regmap.from_raw(-5, 0, MILLI), -5000)
        self.assertEqual(regmap.from_raw(5, -3, MILLI), 5)

    def test_readings_round_to_the_nearest_step_halves_away_from_zero(self):
        self.assertEqual(regmap.to_raw(1_499, 0, MILLI), 1)
        self.assertEqual(regmap.to_raw(1_500, 0, MILLI), 2)
        self.assertEqual(regmap.to_raw(-1_500, 0, MILLI), -2)
        self.assertEqual(regmap.to_raw(-1_499, 0, MILLI), -1)
        self.assertEqual(regmap.to_raw(14_999, 1, MILLI), 1)
        self.assertEqual(regmap.to_raw(15_000, 1, MILLI), 2)

    def test_round_trips_are_exact_on_the_points_own_steps(self):
        for sf in range(-3, 5):
            for raw in (-32767, -1, 0, 1, 7, 32767):
                self.assertEqual(regmap.to_raw(regmap.from_raw(raw, sf, MILLI), sf, MILLI), raw)


class Checks(unittest.TestCase):
    def test_a_good_profile_loads(self):
        p = Profile(minimal())
        self.assertEqual(p.scale(p.point('w')), -2)
        self.assertEqual(p.scale(p.point('wset')), 1)

    def test_overlapping_registers_are_refused(self):
        data = minimal()
        data['points'][2]['address'] = 3  # into wset's second register
        with self.assertRaisesRegex(ProfileError, 'overlaps'):
            Profile(data)

    def test_a_point_outside_every_range_is_refused(self):
        data = minimal()
        data['points'][2]['address'] = 10
        with self.assertRaisesRegex(ProfileError, 'outside every range'):
            Profile(data)

    def test_a_scale_factor_register_that_is_not_there_is_refused(self):
        data = minimal()
        data['points'][0]['sf'] = {'address': 8}
        with self.assertRaisesRegex(ProfileError, 'scale factor'):
            Profile(data)

    def test_a_read_only_point_cannot_be_made_writable(self):
        data = minimal()
        data['points'][0]['access'] = 'rw'
        with self.assertRaisesRegex(ProfileError, 'read only'):
            Profile(data)

    def test_a_plain_point_takes_no_scale_factor(self):
        data = minimal()
        data['points'][2]['sf'] = 1
        with self.assertRaisesRegex(ProfileError, 'no scale factor'):
            Profile(data)

    def test_unknown_points_and_word_orders_are_refused(self):
        data = minimal()
        data['points'][0]['point'] = 'watts'
        with self.assertRaises(ProfileError):
            Profile(data)
        with self.assertRaises(ProfileError):
            Profile(minimal(word_order='middle'))

    def test_a_writable_point_at_two_addresses_is_refused(self):
        data = minimal()
        data['points'].append({'point': 'enable', 'address': 5, 'type': 'uint16', 'access': 'rw'})
        with self.assertRaisesRegex(ProfileError, 'more than one address'):
            Profile(data)

    def test_a_missing_field_is_a_profile_error(self):
        data = minimal()
        del data['ranges']
        with self.assertRaises(ProfileError):
            Profile(data)


class TheProfiles(unittest.TestCase):
    def test_the_sunspec_profile_is_a_chain_of_models_from_40000_to_the_end_marker(self):
        p = regmap.load(os.path.join(PROFILES, 'sunspec.json'))
        regs = p.constants
        self.assertEqual([regs[40000], regs[40001]], [0x5375, 0x6E53])  # "SunS"
        address, found = 40002, []
        while regs[address] != 0xFFFF:
            model, length = regs[address], regs[address + 1]
            found.append(model)
            address += 2 + length
        self.assertEqual(found, [1, 701, 704, 713, 802, 64100])
        self.assertEqual(regs[address + 1], 0)
        start, count = p.ranges[0]
        self.assertEqual(address + 2, start + count)

    def test_the_sunspec_profile_serves_every_point_the_simulator_needs(self):
        p = regmap.load(os.path.join(PROFILES, 'sunspec.json'))
        for name in ('w', 'var', 'soc', 'wset', 'wset_ena', 'wset_mod', 'varset', 'varset_ena',
                     'varset_mod', 'heartbeat', 'enable', 'state', 'ah_rating', 'v_dc', 'a_dc',
                     'events', 'alarm_reset', 'set_op', 'set_inv_state'):
            self.assertTrue(p.has(name), name)
        self.assertEqual(p.word_order, 'high_first')
        self.assertIsNone(p.write_enable)

    def test_the_awkward_profile_is_awkward(self):
        p = regmap.load(os.path.join(PROFILES, 'vendor-awkward.json'))
        self.assertEqual(p.word_order, 'low_first')
        self.assertEqual(p.scale(p.point('wset')), 1)
        self.assertEqual(p.scale(p.point('soc')), -2)
        self.assertEqual(p.write_enable, ('write_enable', 0x55AA, {'wset', 'varset'}))
        self.assertFalse(p.defined(1008))
        for gate in ('wset_ena', 'wset_mod', 'varset_ena', 'varset_mod'):
            self.assertFalse(p.has(gate))


if __name__ == '__main__':
    unittest.main()
