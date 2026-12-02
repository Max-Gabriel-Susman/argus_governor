#!/usr/bin/env python3
"""Check profiles/sunspec.json, the SunSpec device profile, against SunSpec's
own model definitions, register by register.

make_sunspec.py makes the profile from the same definitions, so this is a
second look written apart from it: it walks the definitions itself and
checks every constant and point the simulator serves for models 1, 701, 704,
713 and 802. For each one: its address (the model's start plus the point's
offset), its type, its size, its scale-factor register, whether it may be
written, the units the simulator serves it in, and the meaning of each value
a gate accepts. Every point a definition marks mandatory must be served or
given a value, since SunSpec's "not implemented" is only for optional
points, and must be writable where the definition says so; a fixed value of
an enumeration must be one the definition lists. It also checks that the
models follow one another from the
"SunS" marker with the lengths their definitions give, that every point of
every model is in the profile once, and that make_sunspec.py, run on the
same definitions, writes the committed file byte for byte.

The definitions are SunSpec's sunspec/models repository (Apache-2.0, cited in
docs/references.md): the JSON files under json/, and, where the repository
has them, the older SMDX files under smdx/ (smdx_00001.xml and
smdx_00802.xml), which give each point's offset outright. With --smdx, those
are checked too, so the JSON walk itself is checked where it can be. None of
it is in this repository.

    python3 profiles/check_sunspec.py --models ~/src/sunspec-models/json \\
        --smdx ~/src/sunspec-models/smdx

It prints what it checked and exits 0 if everything agrees, or prints each
difference and exits 1. It needs nothing beyond the standard library.
"""

import argparse
import importlib.util
import io
import json
import os
import sys
import xml.etree.ElementTree as ET

HERE = os.path.dirname(os.path.abspath(__file__))
MODELS = [1, 701, 704, 713, 802]
BASE = 40000

# Registers per type. A string's size is its own.
SIZES = {
    'int16': 1, 'uint16': 1, 'enum16': 1, 'bitfield16': 1, 'sunssf': 1,
    'pad': 1, 'count': 1,
    'int32': 2, 'uint32': 2, 'enum32': 2, 'bitfield32': 2, 'acc32': 2,
    'float32': 2, 'ipaddr': 2,
    'int64': 4, 'uint64': 4, 'acc64': 4, 'bitfield64': 4, 'float64': 4,
}

# The units the simulator serves each scaled point in (sim/battery/regmap.py,
# POINTS), as SunSpec writes them. The definitions spell some units two
# ways: 713 has "WH" and "Pct" where 802 has "Wh" and "%WHRtg".
UNITS = {
    'w': {'W'},
    'var': {'Var'},
    'soc': {'Pct', '%WHRtg'},
    'wh_rating': {'WH', 'Wh'},
    'wh_avail': {'WH', 'Wh'},
    'w_max': {'W'},
    'wset': {'W'},
    'varset': {'Var'},
    'ah_rating': {'Ah'},
    'v_dc': {'V'},
    'a_dc': {'A'},
}

# What the values the simulator and the gateway use mean, by SunSpec's
# symbol names: the value that opens each gate (sim/battery/device.py,
# GATES, and crates/gateway/src/profile.rs), and the one that closes it.
MEANINGS = {
    'wset_ena': {0: 'DISABLED', 1: 'ENABLED'},
    'wset_mod': {1: 'WATTS'},
    'varset_ena': {0: 'DISABLED', 1: 'ENABLED'},
    'varset_mod': {4: 'VARS'},
    # The simulator's own points in 802: the values they take, and Evt1's
    # one bit (sim/battery/device.py).
    'set_op': {1: 'CONNECT', 2: 'DISCONNECT'},
    'set_inv_state': {1: 'INVERTER_STOPPED', 2: 'INVERTER_STANDBY', 3: 'INVERTER_STARTED'},
    'events': {0: 'COMMUNICATION_ERROR'},
}


def json_points(model):
    """Every point of a JSON definition in register order, groups repeated by
    their count: a list of (name, offset, definition)."""
    out = []

    def walk(group, prefix, offset):
        for p in group.get('points', []):
            out.append((prefix + p['name'], offset, p))
            offset += p['size']
        for g in group.get('groups', []):
            count = g.get('count', 1)
            if not isinstance(count, int) or count < 1:
                raise ValueError(f'group {g["name"]} has a count this check does not handle: {count!r}')
            for i in range(count):
                label = g['name'] if count == 1 else f'{g["name"]}[{i}]'
                offset = walk(g, f'{prefix}{label}.', offset)
        return offset

    walk(model['group'], '', 0)
    return out


def smdx_points(path, mid):
    """The points of one SMDX file's model by name: offset from the first
    register after ID and L, type, size, scale factor, units and access."""
    root = ET.parse(path).getroot()
    model = root.find('model')
    if model is None or int(model.get('id')) != mid:
        raise ValueError(f'{os.path.basename(path)} does not hold model {mid}')
    out = {}
    for block in model.findall('block'):
        if block.get('type', 'fixed') != 'fixed':
            raise ValueError(f'model {mid} has a {block.get("type")} block, which this check does not handle')
        for p in block.findall('point'):
            out[p.get('id')] = {
                'offset': int(p.get('offset')),
                'type': p.get('type'),
                'size': int(p.get('len', '1')),
                'sf': p.get('sf'),
                'units': p.get('units'),
                'rw': p.get('access') == 'rw',
            }
    return int(model.get('len')), out


def load_make_sunspec():
    spec = importlib.util.spec_from_file_location('make_sunspec', os.path.join(HERE, 'make_sunspec.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def check(profile, profile_text, models_dir, smdx_dir=None):
    """Every difference between the profile and the definitions, and a count
    of what was checked."""
    problems = []
    counts = {'points': 0, 'registers': 0, 'smdx': 0}
    entries = {}
    for e in profile['constants'] + profile['points']:
        if e['name'] in entries:
            problems.append(f'{e["name"]} is in the profile twice')
        entries[e['name']] = e

    def value(name):
        e = entries.get(name)
        return None if e is None else e.get('value')

    suns = entries.get('SunS')
    if suns is None or suns['address'] != BASE or suns.get('size') != 2 or suns.get('value') != 'SunS':
        problems.append(f'the "SunS" marker is not two registers at {BASE}')
    start = BASE + 2
    seen = {'SunS'}
    for mid in MODELS:
        with open(os.path.join(models_dir, f'model_{mid}.json'), encoding='utf-8') as f:
            model = json.load(f)
        if model['id'] != mid:
            problems.append(f'model_{mid}.json holds model {model["id"]}')
            continue
        points = json_points(model)
        length = sum(p['size'] for _, _, p in points) - 2
        given = dict((n, p) for n, _, p in points)['L'].get('value')
        if given is not None and given != length:
            problems.append(f'model {mid}: its definition gives L as {given}, and its points add up to {length}')
        if entries.get(f'{mid}.ID', {}).get('address') != start:
            problems.append(f'model {mid} does not start at {start}, where the model before it ends')
        if value(f'{mid}.ID') != mid:
            problems.append(f'{mid}.ID holds {value(f"{mid}.ID")!r}, not {mid}')
        if value(f'{mid}.L') != length:
            problems.append(f'{mid}.L holds {value(f"{mid}.L")!r}, not {length}')
        address_of = {n: start + offset for n, offset, _ in points}
        for name, offset, p in points:
            full = f'{mid}.{name}'
            seen.add(full)
            e = entries.get(full)
            if e is None:
                problems.append(f'{full} is not in the profile')
                continue
            counts['points'] += 1
            counts['registers'] += p['size']
            if e['address'] != start + offset:
                problems.append(f'{full} is at {e["address"]}, and its definition puts it at {start + offset}')
            if e['type'] != p['type']:
                problems.append(f'{full} is {e["type"]}, and its definition says {p["type"]}')
            if p['type'] == 'string':
                if e.get('size') != p['size']:
                    problems.append(f'{full} is {e.get("size")} registers, and its definition says {p["size"]}')
            elif SIZES.get(p['type']) != p['size']:
                problems.append(f'{full}: a {p["type"]} is {SIZES.get(p["type"])} registers here, '
                                f'and its definition says {p["size"]}')
            mandatory = p.get('mandatory') == 'M'
            if mandatory and 'point' not in e and e.get('value') is None:
                problems.append(f'{full} is mandatory, and the profile serves it as not implemented')
            if mandatory and p.get('access') == 'RW' and e.get('access') != 'rw':
                problems.append(f'{full} is mandatory and may be written, says its definition, '
                                f'and the profile serves it read only')
            if 'point' not in e:
                listed = {s['value'] for s in p.get('symbols', [])}
                if p['type'].startswith('enum') and e.get('value') is not None and e['value'] not in listed:
                    problems.append(f'{full} holds {e["value"]}, which its definition does not list')
                continue
            # A point the simulator serves.
            sf = p.get('sf')
            if sf is None:
                if 'sf' in e:
                    problems.append(f'{full} has a scale factor, and its definition gives none')
            else:
                # Scale factors are the model's own points, also for a point
                # in a group (704's PFWInj.PF takes PF_SF).
                want = address_of.get(sf)
                got = e.get('sf', {}).get('address') if isinstance(e.get('sf'), dict) else None
                if want is None:
                    problems.append(f'{full}: its scale factor {sf} is not a point of model {mid}')
                elif got != want:
                    problems.append(f'{full} takes its scale factor from {got}, '
                                    f'and its definition says {sf}, at {want}')
            if e.get('access') == 'rw' and p.get('access') != 'RW':
                problems.append(f'{full} may be written, and its definition says read only')
            units = UNITS.get(e['point'])
            if units is not None and p.get('units') not in units:
                problems.append(f'{full} is served in {"/".join(sorted(units))}, '
                                f'and its definition says {p.get("units")!r}')
            symbols = {s['value']: s['name'] for s in p.get('symbols', [])}
            if 'values' in e and symbols:
                for v in e['values']:
                    if v not in symbols:
                        problems.append(f'{full} accepts {v}, which its definition does not list')
            for v, meaning in MEANINGS.get(e['point'], {}).items():
                if symbols.get(v) != meaning:
                    problems.append(f'{full}: {v} is taken to mean {meaning}, '
                                    f'and its definition says {symbols.get(v)!r}')
        if smdx_dir is not None:
            path = os.path.join(smdx_dir, f'smdx_{mid:05d}.xml')
            if os.path.exists(path):
                smdx_len, smdx = smdx_points(path, mid)
                if smdx_len != length:
                    problems.append(f'model {mid}: the SMDX file gives its length as {smdx_len}, '
                                    f'and the JSON {length}')
                json_names = {n for n, _, _ in points} - {'ID', 'L'}
                if set(smdx) != json_names:
                    problems.append(f'model {mid}: the SMDX file and the JSON name different points: '
                                    f'{sorted(set(smdx) ^ json_names)}')
                defs = {n: p for n, _, p in points}
                for name, s in smdx.items():
                    full = f'{mid}.{name}'
                    e = entries.get(full)
                    counts['smdx'] += 1
                    if e is not None and e['address'] != start + 2 + s['offset']:
                        problems.append(f'{full} is at {e["address"]}, and the SMDX file puts it at '
                                        f'{start + 2 + s["offset"]}')
                    p = defs.get(name)
                    if p is None:
                        continue
                    for field, theirs, ours in (('type', s['type'], p['type']), ('size', s['size'], p['size']),
                                                ('scale factor', s['sf'], p.get('sf')),
                                                ('units', s['units'], p.get('units')),
                                                ('access', s['rw'], p.get('access') == 'RW')):
                        if theirs != ours:
                            problems.append(f'{full}: the SMDX file gives its {field} as {theirs!r}, '
                                            f'and the JSON {ours!r}')
        start += 2 + length
    # After the SunSpec models: the vendor model, then the end marker.
    vendor = [e for e in profile['constants'] if e['name'].endswith('.ID') and e['address'] == start]
    if len(vendor) != 1:
        problems.append(f'no model starts at {start}, after model {MODELS[-1]}')
    else:
        vid = vendor[0]['name'][:-3]
        vlen = value(f'{vid}.L')
        seen.update({f'{vid}.ID', f'{vid}.L'})
        if entries.get(f'{vid}.L', {}).get('address') != start + 1 or not isinstance(vlen, int):
            problems.append(f'model {vid} has no length after its ID')
        else:
            body = sorted(e['address'] for e in profile['points'] if e['name'].startswith(f'{vid}.'))
            if body != list(range(start + 2, start + 2 + vlen)):
                problems.append(f'model {vid}\'s points do not fill its {vlen} registers')
            seen.update(e['name'] for e in profile['points'] if e['name'].startswith(f'{vid}.'))
            start += 2 + vlen
    if value('end.ID') != 0xFFFF or entries.get('end.ID', {}).get('address') != start:
        problems.append(f'the end marker (0xFFFF) is not at {start}')
    if value('end.L') != 0 or entries.get('end.L', {}).get('address') != start + 1:
        problems.append(f'the end marker\'s length (0) is not at {start + 1}')
    seen.update({'end.ID', 'end.L'})
    if profile.get('ranges') != [{'start': BASE, 'count': start + 2 - BASE}]:
        problems.append(f'the profile\'s range is not {BASE} to {start + 1}')
    for name in sorted(set(entries) - seen):
        problems.append(f'{name} is in the profile, and in no definition')
    # The committed file is what the generator writes today.
    make = load_make_sunspec()
    out = io.StringIO()
    try:
        make.write(make.build(models_dir), out)
    except SystemExit as refused:
        problems.append(f'make_sunspec.py refuses these definitions: {refused}')
    else:
        if out.getvalue() != profile_text:
            problems.append('make_sunspec.py writes a different file from these definitions: '
                            'run it, and commit what it writes')
    return problems, counts


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0],
                                epilog=__doc__.split('\n\n', 1)[1],
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--models', required=True,
                   help="the directory holding SunSpec's model_<n>.json files")
    p.add_argument('--smdx', help="the directory holding SunSpec's smdx_<n>.xml files, to check those too")
    p.add_argument('--profile', default=os.path.join(HERE, 'sunspec.json'),
                   help='the profile to check (default profiles/sunspec.json)')
    args = p.parse_args(argv)
    with open(args.profile, encoding='utf-8') as f:
        text = f.read()
    problems, counts = check(json.loads(text), text, args.models, args.smdx)
    for problem in problems:
        print(f'check_sunspec: {problem}', file=sys.stderr)
    if problems:
        print(f'check_sunspec: {len(problems)} differences', file=sys.stderr)
        return 1
    smdx = f', and {counts["smdx"]} of them against the SMDX files' if args.smdx else ''
    print(f'check_sunspec: {counts["points"]} points in {counts["registers"]} registers of models '
          f'{", ".join(map(str, MODELS))} agree with their definitions{smdx}; the chain from "SunS" '
          f'to the end marker and the generator\'s output agree too')
    return 0


if __name__ == '__main__':
    sys.exit(main())
