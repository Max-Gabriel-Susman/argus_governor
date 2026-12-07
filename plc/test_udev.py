#!/usr/bin/env python3
"""Tests for plc/udev/70-governor-opta.rules, the workstation's rules for
the Opta. Nothing here needs udev: each rule is parsed into its keys, and
matched against devices described the way udev sees them (the device, then
its parents), with udev's matching (shell globs, alternatives split on |).
On the workstation, docs/opta.md has the checks against the real device.

    .venv/bin/python -I -m unittest discover -s plc -p 'test_*.py'
"""

import fnmatch
import os
import re
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
RULES = os.path.join(HERE, 'udev', '70-governor-opta.rules')

# The keys and operators these rules may use, from udev(7).
MATCH_KEYS = {'SUBSYSTEM', 'SUBSYSTEMS', 'KERNEL', 'ACTION'}
MATCH_ATTRS = re.compile(r'^(ATTR|ATTRS)\{([A-Za-z_]+)\}$')
ASSIGN_KEYS = {'TAG'}
ASSIGN_ENV = re.compile(r'^ENV\{([A-Z_]+)\}$')
KEY = re.compile(r'\s*([A-Za-z]+(?:\{[A-Za-z_]+\})?)\s*(==|!=|\+=|:=|=)\s*"([^"]*)"\s*(,|$)')

OPTA_RUNNING = ('0064', '0164', '0264')
OPTA_BOOTLOADER = '0364'


def parse(text):
    """The rules as lists of (key, operator, value), one list per rule."""
    rules = []
    for number, line in enumerate(text.splitlines(), 1):
        line = line.strip()
        if not line or line.startswith('#'):
            continue
        keys, at = [], 0
        while at < len(line):
            m = KEY.match(line, at)
            if not m:
                raise ValueError(f'line {number}: can\'t read a key at "{line[at:]}"')
            key, op, value, _ = m.groups()
            if op in ('==', '!='):
                if key not in MATCH_KEYS and not MATCH_ATTRS.match(key):
                    raise ValueError(f'line {number}: {key} isn\'t a match key these rules use')
            elif key not in ASSIGN_KEYS and not ASSIGN_ENV.match(key):
                raise ValueError(f'line {number}: {key} isn\'t an assignment these rules use')
            keys.append((key, op, value))
            at = m.end()
        rules.append(keys)
    return rules


def glob(pattern, value):
    return value is not None and any(fnmatch.fnmatchcase(value, p) for p in pattern.split('|'))


def apply(rules, chain):
    """What the rules give the first device of chain (its parents follow):
    its tags and its environment."""
    device = chain[0]
    tags, env = set(), {}
    for rule in rules:
        ok = True
        for key, op, value in rule:
            if op not in ('==', '!='):
                continue
            m = MATCH_ATTRS.match(key)
            if key == 'SUBSYSTEM':
                hit = glob(value, device.get('subsystem'))
            elif key == 'SUBSYSTEMS':
                hit = any(glob(value, d.get('subsystem')) for d in chain)
            elif key == 'KERNEL':
                hit = glob(value, device.get('kernel'))
            elif key == 'ACTION':
                hit = glob(value, 'add')
            elif m.group(1) == 'ATTR':
                hit = glob(value, device.get('attrs', {}).get(m.group(2)))
            else:
                # ATTRS: every ATTRS key of a rule has to match on one and
                # the same device in the chain.
                hit = None
            if hit is not None and hit != (op == '=='):
                ok = False
        attrs = [(MATCH_ATTRS.match(k).group(2), op, v) for k, op, v in rule if k.startswith('ATTRS{')]
        if ok and attrs:
            ok = any(all(glob(v, d.get('attrs', {}).get(name)) == (op == '==') for name, op, v in attrs) for d in chain)
        if not ok:
            continue
        for key, op, value in rule:
            if key == 'TAG' and op == '+=':
                tags.add(value)
            m = ASSIGN_ENV.match(key)
            if m and op == '=':
                env[m.group(1)] = value
    return tags, env


def usb(vendor, product):
    return {'subsystem': 'usb', 'kernel': '3-2', 'attrs': {'idVendor': vendor, 'idProduct': product}}


def tty(vendor, product):
    """A CDC ACM port: the tty, its USB interface, then the USB device."""
    return [{'subsystem': 'tty', 'kernel': 'ttyACM0'}, {'subsystem': 'usb', 'kernel': '3-2:1.0', 'attrs': {}},
            usb(vendor, product)]


class TheOptaRules(unittest.TestCase):
    def setUp(self):
        with open(RULES, encoding='utf-8') as f:
            self.rules = parse(f.read())

    def test_every_rule_reads_with_known_keys(self):
        self.assertEqual(len(self.rules), 2)

    def test_the_bootloader_is_the_seat_users(self):
        tags, _ = apply(self.rules, [usb('2341', OPTA_BOOTLOADER)])
        self.assertIn('uaccess', tags)

    def test_a_running_opta_is_not_the_seat_users_by_these_rules(self):
        for product in OPTA_RUNNING:
            tags, _ = apply(self.rules, [usb('2341', product)])
            self.assertNotIn('uaccess', tags, product)

    def test_modemmanager_leaves_every_opta_port_alone(self):
        for product in OPTA_RUNNING + (OPTA_BOOTLOADER,):
            _, env = apply(self.rules, tty('2341', product))
            self.assertEqual(env.get('ID_MM_DEVICE_IGNORE'), '1', product)

    def test_other_arduino_boards_and_the_rs485_adapter_are_left_as_they_are(self):
        for vendor, product in (('2341', '0043'), ('2341', '0058'), ('1a86', '55d3'), ('0403', '6001'), ('0483', '0364'), ('0483', '0264')):
            tags, env = apply(self.rules, tty(vendor, product))
            self.assertEqual((tags, env), (set(), {}), f'{vendor}:{product}')
            tags, env = apply(self.rules, [usb(vendor, product)])
            self.assertEqual((tags, env), (set(), {}), f'{vendor}:{product}')

    def test_the_file_sorts_before_the_rules_that_read_what_it_sets(self):
        # uaccess is applied in 73-seat-late.rules, and ModemManager reads
        # its flag in its 77-mm- rules.
        number = int(os.path.basename(RULES).split('-')[0])
        self.assertLess(number, 73)

    def test_the_parser_refuses_what_it_does_not_know(self):
        with self.assertRaises(ValueError):
            parse('SUBSYSTEM=="usb", RUN+="/bin/sh"')
        with self.assertRaises(ValueError):
            parse('SUBSYSTEM=="usb" TAG+="uaccess"')
        with self.assertRaises(ValueError):
            parse('MODE:="0666"')


if __name__ == '__main__':
    unittest.main()
