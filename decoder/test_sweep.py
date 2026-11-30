#!/usr/bin/env python3
"""Tests for sweep.py, on small synthetic data: no dataset needed.

    python3 -m unittest discover -s decoder -v

The tests that run the real adapter need it built first
(`cargo build --release -p governor_input`), and are skipped without it.
The rest use a stand-in for it. Run with --help for this text.
"""

import csv
import os
import stat
import sys
import tempfile
import textwrap
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sweep  # noqa: E402

BUILT = os.access(sweep.DEFAULT_ADAPTER, os.X_OK)
PRIORS = ('0.1', '0.4', '0.3', '0.2')


def write_csv(path, rows):
    """rows: (bin, t_s, fold, label, probabilities, priors)."""
    with open(path, 'w', newline='') as f:
        w = csv.writer(f)
        w.writerow(['bin', 't_s', 'fold', 'label', 'p0', 'p1', 'p2', 'p3',
                    'prior0', 'prior1', 'prior2', 'prior3'])
        for b, t, fold, label, p, priors in rows:
            w.writerow([b, t, fold, label] + list(p) + list(priors))


def leaning(cls, p='0.85'):
    """Probabilities as text, with p on cls and the rest shared."""
    rest = f'{(1 - float(p)) / 3!r}'
    return tuple(p if c == cls else rest for c in sweep.CLASSES)


def entry(label, cls=None):
    return (label, leaning(label if cls is None else cls))


def fold(stream, number=0, priors=PRIORS):
    return sweep.Fold(number, priors, list(stream))


class Csv(unittest.TestCase):
    def read(self, rows):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, 'p.csv')
            write_csv(path, rows)
            return sweep.read_folds(path)

    def test_the_csv_becomes_one_stream_per_fold_with_its_priors(self):
        other = ('0.2', '0.3', '0.3', '0.2')
        folds, bin_s = self.read(
            [(30 + i, 10.0 + 0.05 * i, 0 if i < 3 else 1, i % 4, leaning(i % 4),
              PRIORS if i < 3 else other) for i in range(5)])
        self.assertEqual([f.number for f in folds], [0, 1])
        self.assertEqual([f.priors for f in folds], [PRIORS, other])
        self.assertEqual(folds[0].stream, [(0, leaning(0)), (1, leaning(1)), (2, leaning(2))])
        self.assertEqual(folds[1].stream, [(3, leaning(3)), (0, leaning(0))])
        self.assertAlmostEqual(bin_s, 0.05)

    def test_the_numbers_reach_the_adapter_exactly_as_written(self):
        p = ('0.10000000000000003', '0.7', '1e-05', '0.19999')
        folds, _ = self.read([(0, 0.0, 0, 1, p, PRIORS), (1, 0.05, 0, 1, p, PRIORS)])
        self.assertEqual(sweep.lines(folds[0].priors, folds[0].stream),
                         'priors 0.1 0.4 0.3 0.2\n'
                         'frame 0.10000000000000003 0.7 1e-05 0.19999\n'
                         'frame 0.10000000000000003 0.7 1e-05 0.19999\n')

    def test_a_gap_in_the_bins_becomes_missed_bins(self):
        folds, bin_s = self.read([(5, 1.0, 0, 1, leaning(1), PRIORS),
                                  (8, 1.15, 0, 2, leaning(2), PRIORS),
                                  (9, 1.2, 0, 2, leaning(2), PRIORS)])
        self.assertEqual(folds[0].stream, [(1, leaning(1)), None, None, (2, leaning(2)),
                                           (2, leaning(2))])
        self.assertAlmostEqual(bin_s, 0.05)
        self.assertEqual(sweep.lines(PRIORS, folds[0].stream).splitlines()[1:],
                         ['frame ' + ' '.join(leaning(1)), 'missed', 'missed',
                          'frame ' + ' '.join(leaning(2)), 'frame ' + ' '.join(leaning(2))])

    def test_bins_out_of_order_are_refused(self):
        for rows in ([(5, 1.0, 0, 1, leaning(1), PRIORS), (5, 1.0, 0, 1, leaning(1), PRIORS)],
                     [(5, 1.0, 0, 1, leaning(1), PRIORS), (4, 0.95, 0, 1, leaning(1), PRIORS)],
                     [(5, 1.0, 1, 1, leaning(1), PRIORS), (6, 1.05, 0, 1, leaning(1), PRIORS)],
                     [(5, 1.0, 0, 1, leaning(1), PRIORS), (3, 0.9, 1, 1, leaning(1), PRIORS)]):
            with self.assertRaises(ValueError, msg=rows):
                self.read(rows)

    def test_an_empty_csv_or_a_single_bin_is_refused(self):
        with self.assertRaises(ValueError):
            self.read([])
        with self.assertRaises(ValueError):
            self.read([(5, 1.0, 0, 1, leaning(1), PRIORS)])


class Judging(unittest.TestCase):
    def test_the_window_majority_is_taken_over_the_filters_window(self):
        # Labels 2 2 2 then 1 1: a window of 4 ending at bin 4 is 2 2 1 1.
        stream = [entry(2), entry(2), entry(2), entry(1), entry(1)]
        self.assertEqual(sweep.majority(stream, 4, 3), 1)
        self.assertEqual(sweep.majority(stream, 4, 4), None, 'a tie')
        self.assertEqual(sweep.majority(stream, 4, 5), 2)
        self.assertEqual(sweep.majority(stream, 3, 2), None, 'bins 2 and 3 tie')
        self.assertEqual(sweep.majority(stream, 2, 20), 2, 'clipped at the start')
        self.assertEqual(sweep.majority(stream, 0, 1), 2, 'the bin it fired on counts')

    def test_missed_bins_have_no_label(self):
        stream = [entry(3), None, None, entry(0)]
        self.assertEqual(sweep.majority(stream, 2, 2), None)
        self.assertEqual(sweep.majority(stream, 3, 3), 0)
        self.assertEqual(sweep.majority(stream, 3, 4), None, 'one each')

    def test_each_command_is_judged_against_the_windows_majority(self):
        for truth, verdicts in ((0, ('match', 'side', 'wrong', 'side')),
                                (1, ('side', 'match', 'side', 'wrong')),
                                (2, ('wrong', 'side', 'match', 'side')),
                                (3, ('side', 'wrong', 'side', 'match'))):
            stream = [entry(truth)] * 3
            self.assertEqual(tuple(sweep.judge(stream, 2, 3, c) for c in sweep.CLASSES),
                             verdicts, f'truth {truth}')
        tie = [entry(0), entry(1)]
        self.assertEqual(sweep.judge(tie, 1, 2, 0), 'none')


class Scoring(unittest.TestCase):
    def test_rates_are_commands_a_minute_by_kind_over_every_bin(self):
        # Two folds of 600 bins of 0.05 s, missed ones included: 1 minute.
        a = fold([entry(1)] * 500 + [None] * 100, 0)
        b = fold([entry(3)] * 600, 1)
        fired = [[(100, 1, 15, 0.9), (200, 1, 15, 0.9), (300, 0, 15, 0.9)],
                 [(100, 3, 15, 0.9)]]
        row = sweep.score([a, b], fired, 20, 0.05)
        self.assertEqual(row['commands'], 4)
        self.assertAlmostEqual(row['per_min'], 4.0)
        self.assertAlmostEqual(row['real-up_per_min'], 2.0)
        self.assertAlmostEqual(row['real-down_per_min'], 1.0)
        self.assertAlmostEqual(row['reactive-up_per_min'], 1.0)
        self.assertAlmostEqual(row['reactive-down_per_min'], 0.0)
        row = sweep.score([a, b], fired, 20, 0.1)
        self.assertAlmostEqual(row['per_min'], 2.0, msg='the bin length counts')

    def test_shares_are_taken_over_every_command_against_its_own_fold(self):
        # Fold 0 is all up and fold 1 all left, so the same class judged in
        # each fold gets a different verdict.
        a = fold([entry(1)] * 40, 0)
        b = fold([entry(2)] * 20 + [entry(0), entry(1)] * 10, 1)
        fired = [[(20, 1, 15, 0.9), (30, 3, 15, 0.9), (39, 0, 15, 0.9)],
                 [(19, 0, 15, 0.9), (39, 1, 15, 0.9)]]
        row = sweep.score([a, b], fired, 20, 0.05)
        self.assertEqual(row['commands'], 5)
        self.assertAlmostEqual(row['match'], 1 / 5)
        self.assertAlmostEqual(row['wrong'], 2 / 5)
        self.assertAlmostEqual(row['side'], 1 / 5)
        self.assertAlmostEqual(row['none'], 1 / 5)
        self.assertEqual([row[f'cmd_share{c}'] for c in sweep.CLASSES],
                         [2 / 5, 2 / 5, 0.0, 1 / 5])

    def test_without_commands_there_are_no_shares(self):
        row = sweep.score([fold([entry(1)] * 40)], [[]], 20, 0.05)
        self.assertEqual(row['commands'], 0)
        self.assertEqual(row['per_min'], 0.0)
        self.assertIsNone(row['match'])
        self.assertIsNone(row['cmd_share1'])

    def test_label_shares_leave_out_missed_bins(self):
        folds = [fold([entry(1), entry(1), None, entry(3)]), fold([entry(0), None], 1)]
        self.assertEqual(sweep.label_shares(folds), [0.25, 0.5, 0.0, 0.25])


def row(priors='default', agree=15, threshold=0.5, wait=60, per_min=3.0, wrong=0.1,
        match=0.8):
    return {'priors': priors, 'agree': agree, 'threshold': threshold, 'wait': wait,
            'per_min': per_min, 'wrong': wrong, 'match': match}


class Pick(unittest.TestCase):
    def test_the_pick_is_the_lowest_wrong_way_share_at_the_rate(self):
        rows = [row(agree=11, wrong=0.2), row(agree=13, wrong=0.05),
                row(agree=17, wrong=0.0, per_min=1.9),
                row(agree=19, wrong=0.0, priors='equal')]
        self.assertEqual(sweep.pick(rows, 2.0)['agree'], 13)
        self.assertEqual(sweep.pick(rows, 1.9)['agree'], 17, 'the rate is a floor')
        self.assertEqual(sweep.pick(rows, 2.0, 'equal')['agree'], 19)

    def test_ties_go_to_the_best_match_then_the_rate_then_the_larger_settings(self):
        self.assertEqual(sweep.pick([row(agree=13, match=0.7), row(agree=15, match=0.9),
                                     row(agree=17, match=0.8)], 2.0)['agree'], 15)
        self.assertEqual(sweep.pick([row(agree=13, per_min=4.0), row(agree=15, per_min=5.0),
                                     row(agree=17, per_min=3.0)], 2.0)['agree'], 15)
        self.assertEqual(sweep.pick([row(agree=13), row(agree=15)], 2.0)['agree'], 15)
        self.assertEqual(sweep.pick([row(threshold=0.6), row(threshold=0.4)],
                                    2.0)['threshold'], 0.6)
        self.assertEqual(sweep.pick([row(wait=40), row(wait=100), row(wait=60)],
                                    2.0)['wait'], 100)

    def test_nothing_at_the_rate_is_no_pick(self):
        self.assertIsNone(sweep.pick([row(per_min=1.0)], 2.0))
        self.assertIsNone(sweep.pick([row(priors='equal')], 2.0))
        self.assertIsNone(sweep.pick([], 2.0))


def stand_in(directory, stdout, stderr, status=0):
    """An executable that prints what it's given and records its arguments
    and input beside itself."""
    path = os.path.join(directory, 'governor_input')
    with open(path, 'w') as f:
        f.write(textwrap.dedent(f'''\
            #!{sys.executable}
            import sys
            here = {directory!r}
            open(here + '/argv', 'w').write(' '.join(sys.argv[1:]))
            open(here + '/stdin', 'w').write(sys.stdin.read())
            sys.stdout.write({stdout!r})
            sys.stderr.write({stderr!r})
            sys.exit({status})
            '''))
    os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)
    return path


SUMMARY_3 = 'governor_input: 3 bins (3 frames, 0 missed, 0 bad lines), {} commands\n'


class Adapter(unittest.TestCase):
    def test_the_adapter_runs_offline_with_the_settings_and_its_commands_are_read(self):
        with tempfile.TemporaryDirectory() as d:
            adapter = stand_in(d, 'bin 1 real-up votes 15 confidence 0.5\n'
                                  'bin 2 reactive-down votes 16 confidence 0.75\n',
                               SUMMARY_3.format(2))
            fired = sweep.run_adapter(adapter, 'priors 1 1 1 1\n', 3, 13, 20, 0.45, 80)
            self.assertEqual(fired, [(1, 1, 15, 0.5), (2, 2, 16, 0.75)])
            with open(os.path.join(d, 'argv')) as f:
                self.assertEqual(f.read(), '--offline --agree 13 --window 20 '
                                           '--threshold 0.45 --wait 80')
            with open(os.path.join(d, 'stdin')) as f:
                self.assertEqual(f.read(), 'priors 1 1 1 1\n')

    def test_each_command_name_stands_for_its_class(self):
        out = ''.join(f'bin {b} {name} votes 15 confidence 0.5\n'
                      for b, name in enumerate(('reactive-up', 'real-up', 'reactive-down',
                                                'real-down')))
        with tempfile.TemporaryDirectory() as d:
            adapter = stand_in(d, out, SUMMARY_3.format(4))
            fired = sweep.run_adapter(adapter, '', 3, 15, 20, 0.5, 60)
        self.assertEqual([c for _, c, _, _ in fired], [0, 1, 2, 3])

    def test_a_run_that_isnt_clean_is_refused(self):
        cases = {
            'a failed run': ('', SUMMARY_3.format(0), 2),
            'no summary': ('', '', 0),
            'a different count of bins':
                ('', 'governor_input: 4 bins (4 frames, 0 missed, 0 bad lines), 0 commands\n', 0),
            'a bad line': ('', 'governor_input: 3 bins (2 frames, 0 missed, 1 bad lines), '
                               '0 commands\n', 0),
            'an unknown command': ('bin 1 real-sideways votes 15 confidence 0.5\n',
                                   SUMMARY_3.format(1), 0),
            'a stray line': ('hello\n', SUMMARY_3.format(1), 0),
            'fewer lines than commands': ('', SUMMARY_3.format(1), 0),
        }
        for name, (out, err, status) in cases.items():
            with tempfile.TemporaryDirectory() as d:
                adapter = stand_in(d, out, err, status)
                with self.assertRaises(RuntimeError, msg=name):
                    sweep.run_adapter(adapter, '', 3, 15, 20, 0.5, 60)


@unittest.skipUnless(BUILT, f'{sweep.DEFAULT_ADAPTER} not built')
class RealAdapter(unittest.TestCase):
    def test_every_setting_and_both_priors_go_through_the_real_adapter(self):
        # 200 bins leaning up at 0.85, labelled up, in each of two folds. Up
        # is the common class in the fold's priors, so dividing them out
        # takes it down to about 0.70, still the most probable.
        stream = [entry(1)] * 200
        folds = [fold(stream, 0), fold(stream, 1)]
        rows = sweep.sweep(sweep.DEFAULT_ADAPTER, folds, 0.05, [15, 20], [0.5, 0.9],
                           [60, 100], 20)
        self.assertEqual(len(rows), 16)
        got = {(r['priors'], r['agree'], r['threshold'], r['wait']): r['commands']
               for r in rows}
        # Fired at 19, 79, 139 and 199 with a wait of 60, and at 19 and 119
        # with 100, in each fold.
        for agree in (15, 20):
            self.assertEqual(got[('equal', agree, 0.5, 60)], 8)
            self.assertEqual(got[('equal', agree, 0.5, 100)], 4)
            self.assertEqual(got[('default', agree, 0.5, 100)], 4)
        # 0.85 with equal priors and about 0.70 with the fold's: both under 0.9.
        self.assertEqual(got[('equal', 15, 0.9, 60)], 0)
        self.assertEqual(got[('default', 15, 0.9, 60)], 0)
        up = [r for r in rows if r['commands']]
        self.assertTrue(all(r['match'] == 1.0 and r['cmd_share1'] == 1.0 for r in up))

    def test_the_folds_priors_reach_the_adapter_and_equal_ones_dont(self):
        # Leaning to right at 0.4, with up at 0.3: the most probable as given,
        # but the fold's priors (right common) hand every bin to up.
        p = ('0.4', '0.3', '0.15', '0.15')
        stream = [(1, p)] * 40
        folds = [fold(stream, 0, ('0.7', '0.1', '0.1', '0.1'))]
        rows = sweep.sweep(sweep.DEFAULT_ADAPTER, folds, 0.05, [15], [0.3], [60], 20)
        by = {r['priors']: r for r in rows}
        self.assertEqual(by['equal']['cmd_share0'], 1.0)
        self.assertEqual(by['default']['cmd_share1'], 1.0)


class CommandLine(unittest.TestCase):
    def test_the_grid_is_given_as_lists(self):
        args = sweep.parse_args(['--probabilities', 'p.csv', '--agree', '13,15',
                                 '--threshold', '0.4,0.6', '--wait', '40'])
        self.assertEqual((args.agree, args.threshold, args.wait), ([13, 15], [0.4, 0.6], [40]))
        defaults = sweep.parse_args(['--probabilities', 'p.csv'])
        self.assertEqual(defaults.agree, list(range(11, 21)))
        self.assertEqual(defaults.wait, [20, 40, 60, 80, 100])
        self.assertEqual(defaults.window, 20)
        self.assertEqual(defaults.min_rate, 2.0)

    def test_a_list_that_isnt_numbers_is_refused(self):
        for bad in (['--agree', 'x'], ['--threshold', ''], ['--wait', '1.5']):
            with self.assertRaises(SystemExit), open(os.devnull, 'w') as null:
                saved, sys.stderr = sys.stderr, null
                try:
                    sweep.parse_args(['--probabilities', 'p.csv'] + bad)
                finally:
                    sys.stderr = saved

    def test_an_output_inside_the_repository_is_refused_before_anything_runs(self):
        with self.assertRaises(SystemExit) as stop:
            sweep.main(['--probabilities', '/nonexistent.csv',
                        '--out', os.path.join(sweep.REPO, 'decoder', 'rows.csv')])
        self.assertIn('inside the repository', str(stop.exception))


if __name__ == '__main__':
    if '--help' in sys.argv[1:] or '-h' in sys.argv[1:]:
        print(__doc__)
        sys.exit(0)
    unittest.main()
