"""Tests for check_sunspec.py, on small made-up definitions shaped like
SunSpec's (the real ones aren't in the repository): the profile
make_sunspec.py writes from them passes, and each kind of difference is
reported.

    python3 -I -m unittest discover -s profiles
"""

import copy
import importlib.util
import io
import json
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))


def load(name):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, f'{name}.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


check_sunspec = load('check_sunspec')
make_sunspec = load('make_sunspec')


def pt(name, kind, size=None, **more):
    p = {'name': name, 'type': kind, 'size': size or check_sunspec.SIZES[kind]}
    p.update(more)
    return p


def head(mid, length=None):
    L = pt('L', 'uint16')
    if length is not None:
        L['value'] = length
    return [pt('ID', 'uint16', value=mid), L]


def enum(name, *symbols):
    return pt(name, 'enum16', access='RW',
              symbols=[{'name': s, 'value': v} for v, s in symbols])


def mandatory(p):
    p['mandatory'] = 'M'
    return p


def definitions():
    """Five models with the points the simulator binds, a few it doesn't, and
    in 704 a group repeated twice. Some points are mandatory, each of them
    served or given a value, as SunSpec asks."""
    return {
        1: {'id': 1, 'group': {'name': 'common', 'points': head(1) + [
            mandatory(pt('Mn', 'string', 16)), pt('Md', 'string', 16), pt('Opt', 'string', 8),
            pt('Vr', 'string', 8), pt('SN', 'string', 16), pt('DA', 'uint16', access='RW'),
            pt('Pad', 'pad')]}},
        701: {'id': 701, 'group': {'name': 'DERMeasureAC', 'points': head(701, 11) + [
            pt('St', 'enum16'), pt('Alrm', 'bitfield32'),
            mandatory(pt('W', 'int16', sf='W_SF', units='W')), pt('Var', 'int16', sf='Var_SF', units='Var'),
            mandatory(pt('W_SF', 'sunssf')), pt('Var_SF', 'sunssf'), pt('TotWhInj', 'uint64', sf='W_SF', units='Wh')]}},
        704: {'id': 704, 'group': {'name': 'DERCtlAC', 'points': head(704) + [
            enum('WSetEna', (0, 'DISABLED'), (1, 'ENABLED')),
            enum('WSetMod', (0, 'W_MAX_PCT'), (1, 'WATTS')),
            mandatory(pt('WSet', 'int32', sf='WSet_SF', units='W', access='RW')),
            enum('VarSetEna', (0, 'DISABLED'), (1, 'ENABLED')),
            enum('VarSetMod', (0, 'W_MAX_PCT'), (1, 'VAR_MAX_PCT'), (2, 'VAR_AVAIL_PCT'),
                 (3, 'VA_MAX_PCT'), (4, 'VARS')),
            pt('VarSet', 'int32', sf='VarSet_SF', units='Var', access='RW'),
            pt('PF_SF', 'sunssf'), pt('WSet_SF', 'sunssf'), pt('VarSet_SF', 'sunssf')],
            'groups': [{'name': 'Crv', 'count': 2, 'points': [
                pt('PF', 'uint16', sf='PF_SF', access='RW'), pt('Ext', 'enum16', access='RW')]}]}},
        713: {'id': 713, 'group': {'name': 'DERStorageCapacity', 'points': head(713, 7) + [
            pt('WHRtg', 'uint16', sf='WH_SF', units='WH'), pt('WHAvail', 'uint16', sf='WH_SF', units='WH'),
            pt('SoC', 'uint16', sf='Pct_SF', units='Pct'), pt('SoH', 'uint16', sf='Pct_SF', units='Pct'),
            pt('Sta', 'enum16'), pt('WH_SF', 'sunssf'), pt('Pct_SF', 'sunssf')]}},
        802: {'id': 802, 'group': {'name': 'battery', 'points': head(802) + [
            pt('AHRtg', 'uint16', sf='AHRtg_SF', units='Ah'), pt('WHRtg', 'uint16', sf='WHRtg_SF', units='Wh'),
            pt('WChaRteMax', 'uint16', sf='WChaDisChaMax_SF', units='W'),
            pt('WDisChaRteMax', 'uint16', sf='WChaDisChaMax_SF', units='W'),
            mandatory(pt('SoC', 'uint16', sf='SoC_SF', units='%WHRtg')), pt('NCyc', 'uint32'),
            pt('CtrlHb', 'uint16', access='RW'), pt('W', 'int16', sf='W_SF', units='W'),
            pt('AHRtg_SF', 'sunssf'), pt('WHRtg_SF', 'sunssf'), pt('WChaDisChaMax_SF', 'sunssf'),
            pt('SoC_SF', 'sunssf'), pt('W_SF', 'sunssf')]}},
    }


def smdx_of(model):
    """An SMDX file for a definition without groups, offsets counted from the
    first register after ID and L, as SunSpec's are."""
    points = model['group']['points'][2:]
    lines, offset = [], 0
    for p in points:
        attrs = f'id="{p["name"]}" offset="{offset}" type="{p["type"]}" len="{p["size"]}"'
        for key, attr in (('sf', 'sf'), ('units', 'units')):
            if key in p:
                attrs += f' {attr}="{p[key]}"'
        if p.get('access') == 'RW':
            attrs += ' access="rw"'
        lines.append(f'      <point {attrs} />')
        offset += p['size']
    return (f'<sunSpecModels v="1">\n  <model id="{model["id"]}" len="{offset}">\n'
            f'    <block len="{offset}" type="fixed">\n' + '\n'.join(lines) +
            '\n    </block>\n  </model>\n</sunSpecModels>\n')


class Defs:
    """Definitions written to a temporary directory, and the profile
    make_sunspec.py writes from them."""

    def __init__(self, test, models=None, smdx=(1, 802)):
        self.tmp = tempfile.TemporaryDirectory()
        test.addCleanup(self.tmp.cleanup)
        self.models = models or definitions()
        self.json_dir = os.path.join(self.tmp.name, 'json')
        self.smdx_dir = os.path.join(self.tmp.name, 'smdx')
        os.mkdir(self.json_dir)
        os.mkdir(self.smdx_dir)
        for mid, model in self.models.items():
            with open(os.path.join(self.json_dir, f'model_{mid}.json'), 'w', encoding='utf-8') as f:
                json.dump(model, f)
        for mid in smdx:
            with open(os.path.join(self.smdx_dir, f'smdx_{mid:05d}.xml'), 'w', encoding='utf-8') as f:
                f.write(smdx_of(self.models[mid]))
        out = io.StringIO()
        make_sunspec.write(make_sunspec.build(self.json_dir), out)
        self.text = out.getvalue()
        self.profile = json.loads(self.text)

    def check(self, profile=None, smdx=True):
        return check_sunspec.check(profile or self.profile, self.text, self.json_dir,
                                   self.smdx_dir if smdx else None)

    def entry(self, profile, name):
        return next(e for e in profile['constants'] + profile['points'] if e['name'] == name)


class Agreement(unittest.TestCase):
    def test_the_profile_the_generator_writes_agrees_with_its_definitions(self):
        d = Defs(self)
        problems, counts = d.check()
        self.assertEqual(problems, [])
        registers = sum(p['size'] for m in d.models.values() for p in m['group']['points']) + 2 * 2  # 704's group, twice
        self.assertEqual(counts['registers'], registers)
        self.assertEqual(counts['smdx'], 7 + 13)

    def test_a_group_repeated_by_its_count_is_walked_once_for_each(self):
        points = check_sunspec.json_points(definitions()[704])
        names = [n for n, _, _ in points]
        self.assertEqual(names[-4:], ['Crv[0].PF', 'Crv[0].Ext', 'Crv[1].PF', 'Crv[1].Ext'])
        offsets = [o for _, o, _ in points]
        self.assertEqual(offsets[-4:], [13, 14, 15, 16])

    def test_offsets_count_each_points_size(self):
        points = check_sunspec.json_points(definitions()[701])
        self.assertEqual([(n, o) for n, o, _ in points][:6],
                         [('ID', 0), ('L', 1), ('St', 2), ('Alrm', 3), ('W', 5), ('Var', 6)])


class Differences(unittest.TestCase):
    def setUp(self):
        self.d = Defs(self)
        self.p = copy.deepcopy(self.d.profile)

    def problems(self, **kw):
        problems, _ = self.d.check(self.p, **kw)
        self.assertTrue(problems, 'expected a difference')
        return '\n'.join(problems)

    def test_a_point_a_register_off_is_reported(self):
        self.d.entry(self.p, '701.W')['address'] += 1
        self.assertIn('701.W is at', self.problems(smdx=False))

    def test_a_point_of_the_wrong_type_is_reported(self):
        self.d.entry(self.p, '704.WSet')['type'] = 'uint32'
        self.assertIn('704.WSet is uint32, and its definition says int32', self.problems())

    def test_a_string_of_the_wrong_size_is_reported(self):
        self.d.entry(self.p, '1.Opt')['size'] = 16
        self.assertIn('1.Opt is 16 registers, and its definition says 8', self.problems())

    def test_a_scale_factor_from_the_wrong_register_is_reported(self):
        e = self.d.entry(self.p, '713.SoC')
        e['sf'] = {'address': self.d.entry(self.p, '713.WH_SF')['address']}
        self.assertIn('713.SoC takes its scale factor from', self.problems())

    def test_a_scale_factor_the_definition_doesnt_give_is_reported(self):
        self.d.entry(self.p, '704.WSetEna')['sf'] = {'address': 40000}
        self.assertIn('704.WSetEna has a scale factor', self.problems())

    def test_a_read_only_point_made_writable_is_reported(self):
        self.d.entry(self.p, '701.Var')['access'] = 'rw'
        self.assertIn('701.Var may be written', self.problems())

    def test_a_value_the_definition_doesnt_list_is_reported(self):
        self.d.entry(self.p, '704.VarSetMod')['values'] = [0, 1, 2, 3, 4, 5]
        self.assertIn('704.VarSetMod accepts 5', self.problems())

    def test_a_missing_point_is_reported(self):
        self.p['constants'] = [e for e in self.p['constants'] if e['name'] != '802.NCyc']
        self.assertIn('802.NCyc is not in the profile', self.problems())

    def test_a_point_in_no_definition_is_reported(self):
        self.p['constants'].append({'name': '802.Extra', 'address': 41000, 'type': 'uint16', 'value': None})
        self.assertIn('802.Extra is in the profile, and in no definition', self.problems())

    def test_a_point_twice_is_reported(self):
        self.p['constants'].append(dict(self.d.entry(self.p, '713.Sta')))
        self.assertIn('713.Sta is in the profile twice', self.problems())

    def test_a_wrong_model_length_is_reported(self):
        self.d.entry(self.p, '704.L')['value'] += 1
        self.assertIn('704.L holds', self.problems())

    def test_a_model_that_doesnt_start_where_the_last_one_ends_is_reported(self):
        for e in self.p['constants'] + self.p['points']:
            if e['name'].startswith('713.'):
                e['address'] += 1
        self.assertIn('model 713 does not start at', self.problems())

    def test_a_misplaced_marker_is_reported(self):
        self.d.entry(self.p, 'SunS')['address'] = 50000
        self.assertIn('"SunS" marker', self.problems())
        self.p = copy.deepcopy(self.d.profile)
        self.d.entry(self.p, 'end.ID')['address'] += 1
        self.assertIn('end marker (0xFFFF)', self.problems())
        self.p = copy.deepcopy(self.d.profile)
        self.d.entry(self.p, 'end.L')['value'] = 1
        self.assertIn("end marker's length", self.problems())

    def test_a_range_that_doesnt_reach_the_end_marker_is_reported(self):
        self.p['ranges'][0]['count'] -= 1
        self.assertIn("the profile's range", self.problems())

    def test_a_vendor_model_with_a_gap_is_reported(self):
        e = next(e for e in self.p['points'] if e['name'].endswith('.Ena'))
        e['address'] += 10
        self.assertIn("points do not fill", self.problems())

    def test_a_file_the_generator_wouldnt_write_is_reported(self):
        problems, _ = check_sunspec.check(self.d.profile, self.d.text.replace('"SIM-0001"', '"SIM-0002"'),
                                          self.d.json_dir, None)
        self.assertEqual(len(problems), 1)
        self.assertIn('make_sunspec.py writes a different file', problems[0])


class Definitions(unittest.TestCase):
    """Differences found by changing the definitions, not the profile."""

    def changed(self, change, smdx=(1, 802)):
        models = definitions()
        change(models)
        return Defs(self, models, smdx)

    def test_units_the_simulator_doesnt_serve_are_reported(self):
        def kw(models):
            models[701]['group']['points'][4]['units'] = 'kW'
        problems, _ = self.changed(kw).check()
        self.assertIn("701.W is served in W, and its definition says 'kW'", '\n'.join(problems))

    def test_a_gate_value_that_means_something_else_is_reported(self):
        def swap(models):
            mod = models[704]['group']['points'][3]
            mod['symbols'] = [{'name': 'WATTS', 'value': 0}, {'name': 'W_MAX_PCT', 'value': 1}]
        problems, _ = self.changed(swap).check()
        self.assertIn("704.WSetMod: 1 is taken to mean WATTS, and its definition says 'W_MAX_PCT'",
                      '\n'.join(problems))

    def test_a_given_length_the_points_dont_add_up_to_is_reported(self):
        d = self.changed(lambda m: None)
        d.models[713]['group']['points'][1]['value'] = 8
        with open(os.path.join(d.json_dir, 'model_713.json'), 'w', encoding='utf-8') as f:
            json.dump(d.models[713], f)
        problems, _ = d.check()
        self.assertIn('model 713: its definition gives L as 8, and its points add up to 7', problems)
        # make_sunspec.py refuses such a definition too, and that's reported.
        self.assertTrue(any('make_sunspec.py refuses' in p for p in problems))

    def test_a_mandatory_point_left_not_implemented_is_reported(self):
        def needed(models):
            mandatory(models[802]['group']['points'][7])   # NCyc, which nothing serves
        problems, _ = self.changed(needed).check()
        self.assertIn('802.NCyc is mandatory, and the profile serves it as not implemented', problems)
        self.assertEqual(len(problems), 1)

    def test_a_mandatory_point_that_may_be_written_but_is_served_read_only_is_reported(self):
        def needed(models):
            mandatory(models[802]['group']['points'][8])   # CtrlHb, RW, which nothing serves
        problems, _ = self.changed(needed).check()
        self.assertIn('802.CtrlHb is mandatory and may be written, says its definition, '
                      'and the profile serves it read only', problems)
        self.assertIn('802.CtrlHb is mandatory, and the profile serves it as not implemented', problems)

    def test_a_mandatory_point_given_a_value_passes(self):
        def needed(models):
            mandatory(models[802]['group']['points'][10])   # AHRtg_SF, which VALUES gives
        d = self.changed(needed)
        self.assertEqual(d.entry(d.profile, '802.AHRtg_SF')['value'], 0)
        problems, _ = d.check()
        self.assertEqual(problems, [])

    def test_a_fixed_value_its_enumeration_doesnt_list_is_reported(self):
        def listed(models):
            models[713]['group']['points'][6]['symbols'] = [{'name': 'OK', 'value': 1}]   # Sta
        d = self.changed(listed)
        profile = copy.deepcopy(d.profile)
        d.entry(profile, '713.Sta')['value'] = 1
        self.assertEqual(d.check(profile)[0], [])
        d.entry(profile, '713.Sta')['value'] = 2
        self.assertIn('713.Sta holds 2, which its definition does not list', d.check(profile)[0])

    def test_a_type_whose_size_isnt_what_the_definition_says_is_reported(self):
        def wide(models):
            models[802]['group']['points'][7]['size'] = 4   # NCyc, a uint32
        problems, _ = self.changed(wide, smdx=()).check(smdx=False)
        self.assertIn('802.NCyc: a uint32 is 2 registers here, and its definition says 4', '\n'.join(problems))


class Smdx(unittest.TestCase):
    def test_an_smdx_offset_that_disagrees_with_the_json_walk_is_reported(self):
        d = Defs(self)
        path = os.path.join(d.smdx_dir, 'smdx_00802.xml')
        with open(path, encoding='utf-8') as f:
            text = f.read()
        with open(path, 'w', encoding='utf-8') as f:
            f.write(text.replace('id="SoC" offset="4"', 'id="SoC" offset="5"'))
        problems, _ = d.check()
        self.assertIn('802.SoC is at 40', '\n'.join(problems))
        self.assertIn('the SMDX file puts it at', '\n'.join(problems))

    def test_an_smdx_field_that_disagrees_with_the_json_is_reported(self):
        d = Defs(self)
        path = os.path.join(d.smdx_dir, 'smdx_00001.xml')
        with open(path, encoding='utf-8') as f:
            text = f.read()
        with open(path, 'w', encoding='utf-8') as f:
            f.write(text.replace('id="DA" offset="64" type="uint16" len="1" access="rw"',
                                 'id="DA" offset="64" type="uint16" len="1"'))
        problems, _ = d.check()
        self.assertIn("1.DA: the SMDX file gives its access as False, and the JSON True", '\n'.join(problems))

    def smdx_changed(self, mid, old, new):
        """The problems found with one change to a model's SMDX file."""
        d = Defs(self)
        path = os.path.join(d.smdx_dir, f'smdx_{mid:05d}.xml')
        with open(path, encoding='utf-8') as f:
            text = f.read()
        self.assertIn(old, text)
        with open(path, 'w', encoding='utf-8') as f:
            f.write(text.replace(old, new))
        problems, _ = d.check()
        return '\n'.join(problems)

    def test_an_smdx_model_length_that_disagrees_with_the_json_is_reported(self):
        problems = self.smdx_changed(802, '<model id="802" len="14">', '<model id="802" len="15">')
        self.assertIn('model 802: the SMDX file gives its length as 15, and the JSON 14', problems)

    def test_an_smdx_point_the_json_names_otherwise_is_reported(self):
        problems = self.smdx_changed(802, 'id="NCyc"', 'id="NCycles"')
        self.assertIn("model 802: the SMDX file and the JSON name different points: ['NCyc', 'NCycles']",
                      problems)

    def test_each_smdx_field_that_disagrees_with_the_json_is_reported(self):
        for field, old, new, said in (
                ('scale factor', 'sf="SoC_SF"', 'sf="W_SF"', "'W_SF', and the JSON 'SoC_SF'"),
                ('units', 'units="%WHRtg"', 'units="Pct"', "'Pct', and the JSON '%WHRtg'"),
                ('type', 'id="SoC" offset="4" type="uint16"', 'id="SoC" offset="4" type="int16"',
                 "'int16', and the JSON 'uint16'"),
                ('size', 'id="SoC" offset="4" type="uint16" len="1"', 'id="SoC" offset="4" type="uint16" len="2"',
                 '2, and the JSON 1')):
            with self.subTest(field=field):
                problems = self.smdx_changed(802, old, new)
                self.assertIn(f'802.SoC: the SMDX file gives its {field} as {said}', problems)

    def test_models_without_an_smdx_file_are_checked_from_the_json_alone(self):
        d = Defs(self, smdx=())
        problems, counts = d.check()
        self.assertEqual(problems, [])
        self.assertEqual(counts['smdx'], 0)


class CommandLine(unittest.TestCase):
    def test_help_says_where_the_definitions_come_from(self):
        out = io.StringIO()
        with self.assertRaises(SystemExit) as raised:
            import contextlib
            with contextlib.redirect_stdout(out):
                check_sunspec.main(['--help'])
        self.assertEqual(raised.exception.code, 0)
        self.assertIn('sunspec/models', out.getvalue())

    def test_it_exits_1_on_a_difference_and_0_without(self):
        import contextlib
        d = Defs(self)
        path = os.path.join(d.tmp.name, 'profile.json')
        with open(path, 'w', encoding='utf-8') as f:
            f.write(d.text)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(check_sunspec.main(['--models', d.json_dir, '--smdx', d.smdx_dir,
                                                 '--profile', path]), 0)
        with open(path, 'w', encoding='utf-8') as f:
            f.write(d.text.replace('"address": 40002', '"address": 40003'))
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(check_sunspec.main(['--models', d.json_dir, '--profile', path]), 1)


if __name__ == '__main__':
    unittest.main()
