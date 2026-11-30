#!/usr/bin/env python3
"""The sweep: the decoder input's filter over a grid of its parameters.

This feeds cv_probabilities.py's held-out probabilities through
governor_input's offline mode, the program a live run uses, once per fold and
per setting of the grid: k (the bins of the window one class must win), the
threshold and the waiting period, each with equal priors and with the priors
of the model that held the fold out. There's no second copy of the filter
here: every command counted is one governor_input printed.

Each fold goes through its own run of governor_input, so the filter starts
empty at each fold, as it would for a new model, and divides out that fold's
priors. A gap in the bin numbers inside a fold goes in as missed bins.

Per setting it reports, over all the folds:

  cmds          the commands fired
  /min          commands a minute, and the same by kind: P+ real-up,
                P- real-down, Q+ reactive-up and Q- reactive-down
  match         the share of commands in the window's majority true
                direction: the label most frequent over the filter's window
                (the n bins up to and including the one it fired on)
  wrong         the share in the opposite direction (up against down,
                right against left)
  side          the share at right angles to it
  none          the share fired where the window has no single majority
                label (a tie)
  cmd% R U L D  the share of commands by class, against the share of
                labels by class over every bin, printed once above the table

It prints, for each k and each set of priors, the setting the rule below
picks among them, or with --all every row; --out writes every row to a CSV.

The defaults are picked by a stated rule: among the settings with the
model's priors (what the front end passes) and at least --min-rate commands
a minute, the lowest wrong-way share; on a tie, the highest match share,
then the most commands a minute, then the larger k, threshold and wait.

The classes are the decoder's: 0 right, 1 up, 2 left, 3 down. The session is
indy_20161005_06 from O'Doherty, Cardoso, Makin and Sabes (Zenodo,
doi:10.5281/zenodo.583331, CC-BY-4.0), and has no rest state, so the sweep
can't measure commands fired at rest. Build the adapter first with
`cargo build --release -p governor_input`.
"""

import argparse
import csv
import os
import re
import subprocess
import sys
from collections import Counter

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cv_probabilities import REPO, inside  # noqa: E402

DEFAULT_ADAPTER = os.path.join(REPO, 'target', 'release', 'governor_input')
CLASSES = (0, 1, 2, 3)
LETTERS = ('R', 'U', 'L', 'D')
# The command each class stands for, as governor_intent's Intent::command.
COMMAND_CLASS = {'reactive-up': 0, 'real-up': 1, 'reactive-down': 2, 'real-down': 3}
KINDS = ('real-up', 'real-down', 'reactive-up', 'reactive-down')
OPPOSITE = {0: 2, 1: 3, 2: 0, 3: 1}
EQUAL_PRIORS = ('0.25', '0.25', '0.25', '0.25')
PRIORS = ('default', 'equal')
OUTCOMES = ('match', 'wrong', 'side', 'none')

FIRED = re.compile(r'bin (\d+) (\S+) votes (\d+) confidence (\S+)')
SUMMARY = re.compile(r'governor_input: (\d+) bins \((\d+) frames, (\d+) missed, '
                     r'(\d+) bad lines\), (\d+) commands')


def numbers(kind):
    """An argparse type for a comma-separated list of numbers."""
    def parse(text):
        try:
            values = [kind(v) for v in text.split(',') if v.strip()]
        except ValueError:
            raise argparse.ArgumentTypeError(f'{text!r} is not a list of numbers')
        if not values:
            raise argparse.ArgumentTypeError('an empty list')
        return values
    return parse


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        description=__doc__.split('\n\n')[0],
        epilog=__doc__.split('\n\n', 1)[1],
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--probabilities', required=True,
                   help="cv_probabilities.py's CSV")
    p.add_argument('--governor-input', default=DEFAULT_ADAPTER,
                   help=f'the adapter to run (default {DEFAULT_ADAPTER})')
    p.add_argument('--agree', type=numbers(int), default=list(range(11, 21)),
                   help='the values of k to try, comma-separated (default 11 to 20)')
    p.add_argument('--threshold', type=numbers(float),
                   default=[0.3, 0.35, 0.4, 0.45, 0.5, 0.55, 0.6, 0.65, 0.7],
                   help='the thresholds to try (default 0.3 to 0.7 by 0.05)')
    p.add_argument('--wait', type=numbers(int), default=[20, 40, 60, 80, 100],
                   help='the waiting periods to try, in bins (default 20 to 100 by 20)')
    p.add_argument('--window', type=int, default=20,
                   help="n, the filter's window in bins, for every setting (default 20)")
    p.add_argument('--min-rate', type=float, default=2.0,
                   help='the fewest commands a minute a pick may have (default 2)')
    p.add_argument('--all', action='store_true',
                   help="print every setting's row, not only the best for each k")
    p.add_argument('--out', help='also write every row to this CSV (outside the repository)')
    return p.parse_args(argv)


class Fold:
    """One fold's bins in order: (label, the four probabilities as written)
    per bin, or None for a missed bin, and the priors of its model."""

    def __init__(self, number, priors, stream):
        self.number = number
        self.priors = priors
        self.stream = stream


def read_folds(path):
    """cv_probabilities.py's CSV as one Fold per fold, and the bin length in
    seconds. The probabilities and priors are kept as the text written, so
    the adapter reads exactly the numbers in the file."""
    folds = []
    first = last = None
    with open(path, newline='') as f:
        for row in csv.DictReader(f):
            number, b, t = int(row['fold']), int(row['bin']), float(row['t_s'])
            entry = (int(row['label']), tuple(row[f'p{c}'] for c in CLASSES))
            if folds and folds[-1].number == number:
                gap = b - last[0]
                if gap < 1:
                    raise ValueError(f'bin {b} comes after bin {last[0]}')
                folds[-1].stream.extend([None] * (gap - 1))
                folds[-1].stream.append(entry)
            else:
                if folds and (number < folds[-1].number or b <= last[0]):
                    raise ValueError(f'fold {number} at bin {b} is out of order')
                priors = tuple(row[f'prior{c}'] for c in CLASSES)
                folds.append(Fold(number, priors, [entry]))
            if first is None:
                first = (b, t)
            last = (b, t)
    if not folds:
        raise ValueError(f'{path}: no bins')
    if last[0] == first[0]:
        raise ValueError(f'{path}: one bin is too few to tell the bin length')
    bin_s = (last[1] - first[1]) / (last[0] - first[0])
    return folds, bin_s


def lines(priors, stream):
    """The adapter's input: the priors, then one line per bin."""
    out = ['priors ' + ' '.join(priors)]
    for entry in stream:
        out.append('missed' if entry is None else 'frame ' + ' '.join(entry[1]))
    return '\n'.join(out) + '\n'


def run_adapter(adapter, text, bins, agree, window, threshold, wait):
    """Runs governor_input --offline on the text, and returns what it fired:
    (bin, class, votes, confidence) per command. Refuses a run that fails,
    reads a different count of bins, finds a bad line, or prints a line it
    can't parse."""
    argv = [adapter, '--offline', '--agree', str(agree), '--window', str(window),
            '--threshold', repr(float(threshold)), '--wait', str(wait)]
    done = subprocess.run(argv, input=text, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f'{" ".join(argv)} exited {done.returncode}: {done.stderr.strip()}')
    summary = None
    for line in done.stderr.splitlines():
        summary = SUMMARY.fullmatch(line) or summary
    if summary is None:
        raise RuntimeError(f'no summary from the adapter: {done.stderr.strip()}')
    read, _, _, bad, commands = (int(v) for v in summary.groups())
    if read != bins or bad != 0:
        raise RuntimeError(f'the adapter read {read} bins with {bad} bad lines, '
                           f'for {bins} bins')
    fired = []
    for line in done.stdout.splitlines():
        m = FIRED.fullmatch(line)
        if m is None or m.group(2) not in COMMAND_CLASS:
            raise RuntimeError(f'not a command line: {line!r}')
        fired.append((int(m.group(1)), COMMAND_CLASS[m.group(2)], int(m.group(3)),
                      float(m.group(4))))
    if len(fired) != commands:
        raise RuntimeError(f'{len(fired)} command lines, but the summary says {commands}')
    return fired


def majority(stream, b, window):
    """The label most frequent over the window of bins ending at bin b
    (missed bins have none), or None if two or more tie or there are none."""
    labels = [e[0] for e in stream[max(0, b - window + 1):b + 1] if e is not None]
    ranked = Counter(labels).most_common(2)
    if not ranked or (len(ranked) == 2 and ranked[0][1] == ranked[1][1]):
        return None
    return ranked[0][0]


def judge(stream, b, window, cls):
    """A command of class cls fired at bin b, against the window's majority."""
    truth = majority(stream, b, window)
    if truth is None:
        return 'none'
    if cls == truth:
        return 'match'
    if cls == OPPOSITE[truth]:
        return 'wrong'
    return 'side'


def score(folds, fired, window, bin_s):
    """The measures for one setting, from each fold's commands (fired[i] is
    what fold i's run printed)."""
    by_class = Counter()
    outcomes = Counter()
    for fold, commands in zip(folds, fired):
        for b, cls, _, _ in commands:
            by_class[cls] += 1
            outcomes[judge(fold.stream, b, window, cls)] += 1
    total = sum(by_class.values())
    minutes = sum(len(fold.stream) for fold in folds) * bin_s / 60.0
    row = {'commands': total, 'per_min': total / minutes}
    for kind in KINDS:
        row[f'{kind}_per_min'] = by_class[COMMAND_CLASS[kind]] / minutes
    for outcome in OUTCOMES:
        row[outcome] = outcomes[outcome] / total if total else None
    for c in CLASSES:
        row[f'cmd_share{c}'] = by_class[c] / total if total else None
    return row


def label_shares(folds):
    """The share of the bins with each label, missed bins left out."""
    counts = Counter(e[0] for fold in folds for e in fold.stream if e is not None)
    total = sum(counts.values())
    return [counts[c] / total for c in CLASSES]


def sweep(adapter, folds, bin_s, agrees, thresholds, waits, window):
    """One row per setting, in grid order."""
    texts = {(kind, fold.number): lines(EQUAL_PRIORS if kind == 'equal' else fold.priors,
                                        fold.stream)
             for kind in PRIORS for fold in folds}
    rows = []
    for kind in PRIORS:
        for agree in agrees:
            for threshold in thresholds:
                for wait in waits:
                    fired = [run_adapter(adapter, texts[(kind, fold.number)],
                                         len(fold.stream), agree, window, threshold, wait)
                             for fold in folds]
                    row = {'priors': kind, 'agree': agree, 'window': window,
                           'threshold': threshold, 'wait': wait}
                    row.update(score(folds, fired, window, bin_s))
                    rows.append(row)
    return rows


def pick(rows, min_rate, priors='default'):
    """The rule: with these priors and at least min_rate commands a minute,
    the lowest wrong-way share; then the highest match share, the most
    commands a minute, and the larger k, threshold and wait. None if no
    setting qualifies."""
    candidates = [r for r in rows if r['priors'] == priors and r['per_min'] >= min_rate]
    if not candidates:
        return None
    return min(candidates, key=lambda r: (r['wrong'], -r['match'], -r['per_min'],
                                          -r['agree'], -r['threshold'], -r['wait']))


def percent(share):
    return '   -' if share is None else f'{100 * share:4.0f}'


HEADER = ('priors   k  thr  wait  cmds  /min    P+   P-   Q+   Q-  match wrong side none'
          '  cmd%    R    U    L    D')


def table_line(r):
    kinds = ' '.join(f'{r[f"{k}_per_min"]:4.1f}' for k in KINDS)
    shares = ' '.join(percent(r[f'cmd_share{c}']) for c in CLASSES)
    return (f'{r["priors"]:7s} {r["agree"]:2d} {r["threshold"]:4.2f} {r["wait"]:5d}'
            f' {r["commands"]:5d} {r["per_min"]:5.1f}  {kinds}  {percent(r["match"])} '
            f' {percent(r["wrong"])} {percent(r["side"])} {percent(r["none"])}'
            f'      {shares}')


def write_rows(path, rows):
    with open(path, 'w', newline='') as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0]))
        w.writeheader()
        w.writerows(rows)


def main(argv=None):
    args = parse_args(argv)
    if args.out and inside(args.out, REPO):
        sys.exit(f'{args.out}: inside the repository; outputs are never kept there')
    if not os.access(args.governor_input, os.X_OK):
        sys.exit(f'{args.governor_input}: not there; build it with '
                 '`cargo build --release -p governor_input`')
    folds, bin_s = read_folds(args.probabilities)
    bins = sum(len(fold.stream) for fold in folds)
    print(f'{bins} bins of {1000 * bin_s:.2f} ms ({bins * bin_s / 60:.2f} min) in '
          f'{len(folds)} folds; window {args.window} bins')
    print('labels:   ' + '  '.join(f'{LETTERS[c]} {100 * s:.1f}%'
                                   for c, s in zip(CLASSES, label_shares(folds))))
    rows = sweep(args.governor_input, folds, bin_s, args.agree, args.threshold,
                 args.wait, args.window)
    if args.all:
        print(HEADER)
        for r in rows:
            print(table_line(r))
    else:
        print(f'for each k and each set of priors, the setting the rule picks '
              f'(--all for every row):')
        print(HEADER)
        for kind in PRIORS:
            for agree in args.agree:
                best = pick([r for r in rows if r['agree'] == agree], args.min_rate, kind)
                if best is not None:
                    print(table_line(best))
    if args.out:
        write_rows(args.out, rows)
        print(f'wrote {args.out}')
    best = pick(rows, args.min_rate)
    if best is None:
        print(f'pick: no setting with the model\'s priors fires {args.min_rate:g} '
              'commands a minute')
    else:
        print(f'pick (the model\'s priors, at least {args.min_rate:g} a minute, lowest '
              'wrong-way share):')
        print(HEADER)
        print(table_line(best))


if __name__ == '__main__':
    main()
