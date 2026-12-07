"""Checks for the Ignition project export in scada/export, on Python 3.

    python3 -m unittest discover -s scada/export -v

The export was written by hand for Ignition 8.3 and hasn't been imported
into a gateway yet (docs/ignition.md, "The project export"). These checks
can't say Ignition takes the files; they hold the files to the rest of the
repository: every tag the view binds is in the tag export, every reference
tag points at the site's edge node and a metric the gateway publishes, the
held setpoints are the tags the scripts write, the buttons send the four
step commands, and the alarms are where docs/ignition.md says.
"""

import json
import os
import re
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCADA = os.path.dirname(HERE)
ROOT = os.path.dirname(SCADA)
sys.path.insert(0, os.path.join(SCADA, 'scripts'))
import lease  # noqa: E402
import stepping  # noqa: E402
import steps  # noqa: E402

VIEW = os.path.join(HERE, 'perspective', 'views', 'Governor', 'Site')
PROVIDER = '[default]'


def load(*parts):
    with open(os.path.join(*parts), encoding='utf-8') as f:
        return json.load(f)


def flatten(folder, prefix=''):
    """Every tag under `folder` by its path from the folder's parent."""
    out = {}
    path = prefix + folder['name']
    for tag in folder.get('tags', []):
        if tag['tagType'] == 'Folder':
            out.update(flatten(tag, path + '/'))
        else:
            out[path + '/' + tag['name']] = tag
    return out


def published_metrics():
    """The metric names in the table in docs/sparkplug.md."""
    with open(os.path.join(ROOT, 'docs', 'sparkplug.md'), encoding='utf-8') as f:
        return set(re.findall(r'^\| `([^`]+)` \| \d+ \|', f.read(), re.M))


def components(node):
    yield node
    for child in node.get('children', []):
        yield from components(child)


class TheTags(unittest.TestCase):
    def setUp(self):
        self.tags = flatten(load(HERE, 'tags.json'))

    def test_the_held_setpoints_are_the_memory_tags_the_scripts_write(self):
        for path in (lease.HELD, steps.HELD):
            self.assertEqual(path, PROVIDER + 'Governor/Held')
        held = {p: t for p, t in self.tags.items() if p.startswith('Governor/Held/')}
        self.assertEqual({p: (t['valueSource'], t['dataType'], t['value']) for p, t in held.items()}, {
            'Governor/Held/setpoint_w': ('memory', 'Int4', 0),
            'Governor/Held/setpoint_var': ('memory', 'Int4', 0),
            'Governor/Held/changes': ('memory', 'Int8', 0),
        })
        with open(os.path.join(SCADA, 'scripts', 'steps.py'), encoding='utf-8') as f:
            script = f.read()
        for name in ('setpoint_w', 'setpoint_var', 'changes'):
            self.assertIn(f'"/{name}"', script, f'steps.py should write {name}')

    def test_every_reference_tag_points_at_the_site_and_a_published_metric(self):
        metrics = published_metrics()
        self.assertIn('Site Health/plc_state', metrics, 'the metric table was read')
        refs = [t for t in self.tags.values() if t['valueSource'] == 'reference']
        self.assertGreaterEqual(len(refs), 8)
        for tag in refs:
            source = tag['sourceTagPath']
            if source == lease.SITE_ONLINE:
                continue
            self.assertTrue(source.startswith(lease.SITE_NODE + '/'), source)
            self.assertIn(source[len(lease.SITE_NODE) + 1:], metrics, source)

    def test_only_memory_and_reference_tags(self):
        self.assertEqual({t['valueSource'] for t in self.tags.values()}, {'memory', 'reference'})

    def alarms(self, path):
        return {a['name']: a for a in self.tags[path].get('alarms', [])}

    def test_the_state_of_charge_alarms_are_the_placeholders_in_the_docs(self):
        a = self.alarms('Governor/Site/soc_permille')
        self.assertEqual((a['State of charge low']['mode'], a['State of charge low']['setpointA']), ('BelowValue', 100))
        self.assertEqual((a['State of charge high']['mode'], a['State of charge high']['setpointA']),
                         ('AboveValue', 900))

    def test_the_lease_alarm_is_on_the_sites_lapsed_state(self):
        a = self.alarms('Governor/Site/lease_state')
        self.assertEqual(list(a), ['Lease lapsed'])
        self.assertEqual((a['Lease lapsed']['mode'], a['Lease lapsed']['setpointA']), ('Equality', 2))

    def test_the_trip_alarm_is_on_tripped_and_nothing_else(self):
        a = self.alarms('Governor/Site/plc_state')
        self.assertEqual(list(a), ['PLC tripped'])
        self.assertEqual((a['PLC tripped']['mode'], a['PLC tripped']['setpointA']), ('Equality', 0))

    def test_no_other_tag_alarms(self):
        with_alarms = sorted(p for p, t in self.tags.items() if t.get('alarms'))
        self.assertEqual(with_alarms, ['Governor/Site/lease_state', 'Governor/Site/plc_state',
                                       'Governor/Site/soc_permille'])


class TheView(unittest.TestCase):
    def setUp(self):
        self.view = load(VIEW, 'view.json')
        self.tags = flatten(load(HERE, 'tags.json'))

    def test_every_tag_binding_names_a_tag_in_the_export(self):
        bindings = {k: v['binding'] for k, v in self.view['propConfig'].items()}
        self.assertTrue(bindings)
        for prop, b in bindings.items():
            self.assertEqual(b['type'], 'tag', prop)
            path = b['config']['tagPath']
            self.assertTrue(path.startswith(PROVIDER), path)
            self.assertIn(path[len(PROVIDER):], self.tags, prop)
            self.assertIn(prop.split('.', 1)[1], self.view['custom'], prop)

    def test_every_expression_reads_a_bound_property(self):
        bound = {k.split('.', 1)[1] for k in self.view['propConfig']}
        for c in components(self.view['root']):
            for prop, conf in c.get('propConfig', {}).items():
                b = conf['binding']
                if b['type'] == 'expr':
                    used = set(re.findall(r'\{view\.custom\.(\w+)\}', b['config']['expression']))
                    self.assertTrue(used, (c['meta']['name'], prop))
                    self.assertLessEqual(used, bound, c['meta']['name'])
                    expression = b['config']['expression']
                    self.assertEqual(expression.count('('), expression.count(')'), c['meta']['name'])
                    self.assertEqual(expression.count('"') % 2, 0, c['meta']['name'])

    def test_the_four_buttons_send_the_four_step_commands(self):
        sent = []
        for c in components(self.view['root']):
            if c['type'] == 'ia.input.button':
                script = c['events']['component']['onActionPerformed']['config']['script']
                m = re.fullmatch(r'\tself\.view\.custom\.reply = governor\.steps\.on_button\("([a-z-]+)"\)', script)
                self.assertIsNotNone(m, script)
                sent.append(m.group(1))
        self.assertEqual(sorted(sent), sorted(stepping.COMMANDS))
        self.assertIn('reply', self.view['custom'])

    def test_it_shows_the_lease_state_and_no_lease_for_a_null(self):
        names = {c['meta']['name']: c for c in components(self.view['root'])}
        self.assertIn('"never held", 1, "valid", 2, "lapsed"',
                      names['LeaseState']['propConfig']['props.text']['binding']['config']['expression'])
        self.assertIn('if(isNull({view.custom.lease_w}), "no lease"',
                      names['Lease']['propConfig']['props.text']['binding']['config']['expression'])

    def test_the_resource_lists_the_view(self):
        self.assertEqual(load(VIEW, 'resource.json')['files'], ['view.json'])


class TheFiles(unittest.TestCase):
    def test_no_em_dashes_and_simulated_is_said(self):
        for dirpath, _, files in os.walk(HERE):
            for name in files:
                if name.endswith('.json'):
                    with open(os.path.join(dirpath, name), encoding='utf-8') as f:
                        self.assertNotIn(chr(0x2014), f.read(), name)
        self.assertIn('simulated', json.dumps(load(VIEW, 'view.json')))


if __name__ == '__main__':
    unittest.main()
