#!/usr/bin/env python3
"""Make profiles/sunspec.json, the SunSpec device profile, from SunSpec's
own model definitions.

The definitions are the JSON files in the sunspec/models repository
(https://github.com/sunspec/models, Apache-2.0, cited in docs/references.md),
under json/: model_1.json, model_701.json, model_704.json, model_713.json and
model_802.json. They're not in this repository: pass the directory that holds
them. Every point of every model goes into the profile at the offset the
definition gives it, in the order the definitions list them, so the layout
comes from the definitions and nothing is typed in by hand. The simulator
serves the points it implements (BINDINGS below), VALUES gives fixed ones,
and the rest read as SunSpec's "not implemented" value for their type. Every
point a definition marks mandatory is among the first two, since "not
implemented" is only for optional points; check_sunspec.py checks that.

The layout, from address 40000: the "SunS" marker, then models 1, 701, 704,
713 and 802, then the project's vendor model (VENDOR, in the range SunSpec
leaves to vendors), then the end marker (0xFFFF, length 0).

    python3 profiles/make_sunspec.py --models ~/src/sunspec-models/json \\
        --out profiles/sunspec.json

Commit what it writes, after check_sunspec.py beside it passes on the same
definitions. It needs nothing beyond the standard library.
"""

import argparse
import json
import os
import sys

BASE = 40000
UNIT_ID = 1
MODELS = [1, 701, 704, 713, 802]

# The simulator's points, by model and point name: (point, access, values).
BINDINGS = {
    (701, 'W'): ('w', 'r', None),
    (701, 'Var'): ('var', 'r', None),
    (704, 'WSetEna'): ('wset_ena', 'rw', [0, 1]),
    (704, 'WSetMod'): ('wset_mod', 'rw', [0, 1]),
    (704, 'WSet'): ('wset', 'rw', None),
    (704, 'VarSetEna'): ('varset_ena', 'rw', [0, 1]),
    (704, 'VarSetMod'): ('varset_mod', 'rw', [0, 1, 2, 3, 4]),
    (704, 'VarSet'): ('varset', 'rw', None),
    (713, 'WHRtg'): ('wh_rating', 'r', None),
    (713, 'WHAvail'): ('wh_avail', 'r', None),
    (713, 'SoC'): ('soc', 'r', None),
    (802, 'WHRtg'): ('wh_rating', 'r', None),
    (802, 'WChaRteMax'): ('w_max', 'r', None),
    (802, 'WDisChaRteMax'): ('w_max', 'r', None),
    (802, 'SoC'): ('soc', 'r', None),
    (802, 'W'): ('w', 'r', None),
    (802, 'AHRtg'): ('ah_rating', 'r', None),
    (802, 'Evt1'): ('events', 'r', None),
    (802, 'V'): ('v_dc', 'r', None),
    (802, 'A'): ('a_dc', 'r', None),
    (802, 'AlmRst'): ('alarm_reset', 'rw', [0, 1]),
    (802, 'SetOp'): ('set_op', 'rw', [1, 2]),
    (802, 'SetInvState'): ('set_inv_state', 'rw', [1, 2, 3]),
}

# Fixed values: the common model's strings, the scale factors of the points
# above, and the mandatory points that don't change in the simulation.
# Everything else not bound is "not implemented".
VALUES = {
    (1, 'Mn'): 'argus_governor',
    (1, 'Md'): 'Simulated battery',
    (1, 'Opt'): 'simulated',
    (1, 'Vr'): '0.1.0',
    (1, 'SN'): 'SIM-0001',
    (1, 'DA'): UNIT_ID,
    (701, 'ACType'): 0,          # SINGLE_PHASE: no phase B or C points are served
    (701, 'W_SF'): 0,
    (701, 'Var_SF'): 0,
    (704, 'WSet_SF'): 0,
    (704, 'VarSet_SF'): 0,
    (713, 'WH_SF'): 0,
    (713, 'Pct_SF'): -1,
    (802, 'WHRtg_SF'): 0,
    (802, 'WChaDisChaMax_SF'): 0,
    (802, 'SoC_SF'): -1,
    (802, 'W_SF'): 0,
    (802, 'LocRemCtl'): 0,       # REMOTE: the master controls it
    (802, 'Typ'): 4,             # LITHIUM_ION
    (802, 'State'): 3,           # CONNECTED: the simulated bank never disconnects
    (802, 'Evt2'): 0,            # its definition lists no bits
    (802, 'EvtVnd1'): 0,         # no vendor events
    (802, 'EvtVnd2'): 0,
    (802, 'AHRtg_SF'): 0,
    (802, 'V_SF'): 0,
    (802, 'CellV_SF'): 0,        # no cell voltages are served
    (802, 'A_SF'): -1,
    (802, 'AMax_SF'): 0,         # no current ratings are served
}

# The project's own vendor model: the controller's heartbeat and its enable.
# Its ID is in the range SunSpec leaves to vendors (64000 to 64999).
VENDOR_ID = 64100
VENDOR = [
    # name, type, binding
    ('Hb', 'uint16', ('heartbeat', 'rw', None)),
    ('Ena', 'uint16', ('enable', 'rw', [0, 1])),
    ('HbTms', 'uint16', ('heartbeat_timeout_ms', 'r', None)),
    ('St', 'enum16', ('state', 'r', None)),
]


def points_of(group, prefix):
    """A group's points in order, groups repeated by their count, as
    (name, definition)."""
    out = [(prefix + p['name'], p) for p in group.get('points', [])]
    for g in group.get('groups', []):
        count = g.get('count', 1)
        if not isinstance(count, int):
            raise SystemExit(f'group {g["name"]} has a count the generator does not handle: {count!r}')
        for i in range(count):
            label = g['name'] if count == 1 else f'{g["name"]}[{i}]'
            out += points_of(g, f'{prefix}{label}.')
    return out


def model_entries(model, address):
    """The constants and points of one model from `address`, and its end."""
    mid = model['id']
    constants, points, sf_at = [], [], {}
    entries = points_of(model['group'], '')
    start = address
    for name, p in entries:
        sf_at[name] = address
        address += p['size']
    # The length counts the registers after ID and L. Some definitions give
    # it as a value and some don't: work it out, and check it where given.
    length = address - start - 2
    defs = dict(entries)
    if defs['L'].get('value', length) != length:
        raise SystemExit(f'model {mid}: L is {defs["L"]["value"]}, and its points add up to {length}')
    lengths = {'ID': mid, 'L': length}
    for name, p in entries:
        at = sf_at[name]
        binding = BINDINGS.get((mid, name))
        if binding is None:
            entry = {'name': f'{mid}.{name}', 'address': at, 'type': p['type']}
            if p['type'] == 'string':
                entry['size'] = p['size']
            entry['value'] = lengths[name] if name in lengths else VALUES.get((mid, name))
            constants.append(entry)
            continue
        point, access, values = binding
        entry = {'point': point, 'name': f'{mid}.{name}', 'address': at, 'type': p['type']}
        if 'sf' in p:
            entry['sf'] = {'address': sf_at[p['sf']]}
        if access == 'rw':
            entry['access'] = 'rw'
        if values is not None:
            entry['values'] = values
        points.append(entry)
    return constants, points, address


def build(models_dir):
    constants = [{'name': 'SunS', 'address': BASE, 'type': 'string', 'size': 2, 'value': 'SunS'}]
    points = []
    address = BASE + 2
    for mid in MODELS:
        with open(os.path.join(models_dir, f'model_{mid}.json'), encoding='utf-8') as f:
            model = json.load(f)
        if model['id'] != mid:
            raise SystemExit(f'model_{mid}.json holds model {model["id"]}')
        c, p, address = model_entries(model, address)
        constants += c
        points += p
    constants.append({'name': f'{VENDOR_ID}.ID', 'address': address, 'type': 'uint16', 'value': VENDOR_ID})
    constants.append({'name': f'{VENDOR_ID}.L', 'address': address + 1, 'type': 'uint16', 'value': len(VENDOR)})
    address += 2
    for name, kind, (point, access, values) in VENDOR:
        entry = {'point': point, 'name': f'{VENDOR_ID}.{name}', 'address': address, 'type': kind}
        if access == 'rw':
            entry['access'] = 'rw'
        if values is not None:
            entry['values'] = values
        points.append(entry)
        address += 1
    constants.append({'name': 'end.ID', 'address': address, 'type': 'uint16', 'value': 0xFFFF})
    constants.append({'name': 'end.L', 'address': address + 1, 'type': 'uint16', 'value': 0})
    address += 2
    return {
        'name': 'sunspec',
        'description': 'SunSpec Modbus, IEEE 1547-2018 profile: models 1, 701, 704, 713 and 802, '
                       f'the vendor model {VENDOR_ID} for the heartbeat and the enable, from 40000. '
                       'Made by profiles/make_sunspec.py from the SunSpec model definitions.',
        'unit_id': UNIT_ID,
        'word_order': 'high_first',
        'ranges': [{'start': BASE, 'count': address - BASE}],
        'constants': constants,
        'points': points,
    }


def write(profile, out):
    """The profile as JSON, one constant or point to a line, so a diff shows
    exactly which registers changed."""
    head = {k: v for k, v in profile.items() if k not in ('constants', 'points')}
    lines = ['{']
    for k, v in head.items():
        lines.append(f'  {json.dumps(k)}: {json.dumps(v)},')
    for key in ('constants', 'points'):
        lines.append(f'  {json.dumps(key)}: [')
        rows = [f'    {json.dumps(e)}' for e in profile[key]]
        lines.append(',\n'.join(rows))
        lines.append('  ],' if key == 'constants' else '  ]')
    lines.append('}')
    out.write('\n'.join(lines) + '\n')


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0],
                                epilog=__doc__.split('\n\n', 1)[1],
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--models', required=True,
                   help="the directory holding SunSpec's model_<n>.json files")
    p.add_argument('--out', default='-', help='where to write the profile (default stdout)')
    args = p.parse_args(argv)
    profile = build(args.models)
    if args.out == '-':
        write(profile, sys.stdout)
    else:
        with open(args.out, 'w', encoding='utf-8') as f:
            write(profile, f)
    return 0


if __name__ == '__main__':
    sys.exit(main())
