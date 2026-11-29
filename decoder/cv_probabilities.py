#!/usr/bin/env python3
"""Cross-validated class probabilities for the Argus decoder, offline.

For every usable bin of the indy_20161005_06 session, this writes the
decoder's four class probabilities from a model that never saw that bin,
beside the bin's true label, its fold and the fold's priors. The sweep feeds
these through the filter, so its numbers measure the filter on held-out
output, not on the data the decoder was fitted to.

The bins, the labels, the cached features and the classifier all come from
argus_sim's tools/decode_test.py, imported from its path and never changed:
the same bin edges, warm-up and behavioural window, labels_for, model_features
(which reads the features decode_test cached beside the .bin) and make_pipe
(StandardScaler, then LDA). The defaults are the settings argus_sim's README
gives for the saved model: the 374 s replay file, crossings at 3.5 sigma plus
spike-band power (192 features), and LDA with shrinkage. Power goes in as
mean-square per sample, as decode_test's --save-model fits it.

The folds are contiguous and unshuffled, so a held-out stretch of the session
is never surrounded by training bins a few milliseconds away from it. Each
fold's model is fitted on the other folds alone.

Output: one CSV file, one row per usable bin, in session order:

  bin       the bin's index in the .bin file, counting bins of about
            50 ms (1221 samples at 24414.0625 Hz) from its start
  t_s       the bin's centre on the session clock, in seconds
  fold      the fold the bin was held out in, from 0
  label     the true class, from decode_test's labels_for
  p0..p3    the held-out model's probability for each class
  prior0..prior3
            that fold's model's priors (LDA's priors_: the class
            frequencies in its training bins)

The classes are the decoder's: 0 right, 1 up, 2 left, 3 down.

The dataset: session indy_20161005_06 from O'Doherty, Cardoso, Makin and
Sabes, "Nonhuman Primate Reaching with Multichannel Sensorimotor Cortex
Electrophysiology" (Zenodo, doi:10.5281/zenodo.583331, CC-BY-4.0), with its
broadband recording (doi:10.5281/zenodo.1419774). The data stays where
argus_sim keeps it, and neither it nor this script's output belongs in the
repository.
"""

import argparse
import csv
import importlib.util
import math
import os
import sys
import warnings

import numpy as np

DATA = os.path.expanduser('~/argus_data')
DEFAULT_DECODE_TEST = os.path.expanduser(
    '~/Documents/argus_ws/src/argus_sim/tools/decode_test.py')
DEFAULT_BIN = os.path.join(DATA, 'indy_20161005_06_s10_374s_24k.bin')
DEFAULT_MAT = os.path.join(DATA, 'indy_20161005_06.mat')
CLASSES = (0, 1, 2, 3)


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        description=__doc__.split('\n\n')[0],
        epilog=__doc__.split('\n\n', 1)[1],
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--out', required=True,
                   help='the CSV file to write (keep it outside the repository)')
    p.add_argument('--folds', type=int, default=5,
                   help='number of contiguous folds (default 5)')
    p.add_argument('--decode-test', default=DEFAULT_DECODE_TEST,
                   help=f'path to argus_sim\'s decode_test.py (default {DEFAULT_DECODE_TEST})')
    p.add_argument('--bin', default=DEFAULT_BIN,
                   help=f'the broadband .bin at its native rate (default {DEFAULT_BIN})')
    p.add_argument('--mat', default=DEFAULT_MAT,
                   help=f'the session\'s .mat, for the labels (default {DEFAULT_MAT})')
    p.add_argument('--start', type=float, default=10.0,
                   help='seconds into the broadband the .bin starts (default 10)')
    p.add_argument('--t0', type=float, default=1278.0,
                   help="the broadband's first timestamp (default 1278.0)")
    p.add_argument('--fs', type=float, default=24414.0625,
                   help="the .bin's sample rate (default 24414.0625)")
    p.add_argument('--mult', type=float, default=3.5,
                   help='the crossing threshold in sigma (default 3.5)')
    p.add_argument('--features', choices=('counts', 'power', 'both'), default='both',
                   help='the feature set (default both: crossings, then power)')
    p.add_argument('--no-shrinkage', dest='shrinkage', action='store_false',
                   help="LDA's default svd solver instead of lsqr with shrinkage")
    args = p.parse_args(argv)
    if args.folds < 2:
        p.error('--folds must be at least 2')
    return args


def load_decode_test(path):
    """Import decode_test.py from its path, as a module, without running it."""
    spec = importlib.util.spec_from_file_location('decode_test', path)
    if spec is None or spec.loader is None:
        sys.exit(f'{path}: not a Python file')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def decode_test_args(dt, args):
    """decode_test's own options for these settings, with its own defaults.

    Going through its parser keeps every model parameter (and so the name of
    the cached features) exactly what decode_test would use.
    """
    argv = [args.bin, args.mat, '--start', str(args.start), '--t0', str(args.t0),
            '--fs', str(args.fs), '--mult', str(args.mult), '--features', args.features]
    if args.shrinkage:
        argv.append('--shrinkage')
    saved = sys.argv
    sys.argv = ['decode_test.py'] + argv
    try:
        return dt.parse_args()
    finally:
        sys.argv = saved


def usable_bins(dt, dt_args):
    """Features, labels, bin indices and bin centres, as decode_test's main makes them."""
    raw = np.memmap(dt_args.bin, dtype='<u2', mode='r')
    if raw.size % dt.CHANNELS != 0:
        sys.exit(f'{dt_args.bin}: {raw.size} words is not a multiple of {dt.CHANNELS}')
    codes = raw.reshape(-1, dt.CHANNELS)
    bin_len = int(round(dt_args.bin_s * dt_args.fs))
    n_bins = codes.shape[0] // bin_len

    counts, powers, warmup = dt.model_features(dt_args, codes, bin_len)

    w0 = dt_args.t0 + dt_args.start
    edges = w0 + np.arange(n_bins + 1) * (bin_len / dt_args.fs)
    centres = edges[:-1] + 0.5 * bin_len / dt_args.fs

    t, cursor, target = dt.load_mat_behaviour(dt_args.mat)
    skip = int(math.ceil(warmup / bin_len))
    keep = np.zeros(n_bins, dtype=bool)
    keep[skip:] = True
    keep &= (centres >= t[0]) & (centres <= t[-1])
    y = dt.labels_for(centres[keep], t, cursor, target)

    # The layout --save-model fits: crossings, then power as mean-square.
    names = {'counts': ['counts'], 'power': ['power'], 'both': ['counts', 'power']}
    parts = {'counts': counts[keep].astype(np.float32),
             'power': (powers[keep] / float(bin_len)).astype(np.float32)}
    X = np.hstack([parts[n] for n in names[dt_args.features]])
    return X, y, np.flatnonzero(keep), centres[keep]


def contiguous_folds(n, folds):
    """The held-out indices of each fold: contiguous, in order, covering 0..n-1 once."""
    if not 2 <= folds <= n:
        raise ValueError(f'{folds} folds of {n} bins')
    return np.array_split(np.arange(n), folds)


def cross_validate(X, y, folds, make_pipe):
    """Fit one model per fold on the other folds, and keep its held-out output.

    Returns (fold, proba, priors): per bin, the fold it was held out in, the
    held-out model's class probabilities (n by 4) and that model's priors
    (n by 4). Refuses a training set that lacks any of the four classes, since
    its probabilities would have fewer than four columns.
    """
    n = X.shape[0]
    fold = np.full(n, -1, dtype=np.int64)
    proba = np.full((n, len(CLASSES)), np.nan)
    priors = np.full((n, len(CLASSES)), np.nan)
    for k, test in enumerate(contiguous_folds(n, folds)):
        train = np.ones(n, dtype=bool)
        train[test] = False
        with warnings.catch_warnings():
            warnings.simplefilter('ignore')   # collinear dead channels, as decode_test
            pipe = make_pipe().fit(X[train], y[train])
            p = pipe.predict_proba(X[test])
        classes = tuple(int(c) for c in pipe.classes_)
        if classes != CLASSES:
            raise ValueError(f'fold {k}: the training bins have classes {classes}, '
                             f'not {CLASSES}')
        fold[test] = k
        proba[test] = p
        priors[test] = pipe.steps[-1][1].priors_
    return fold, proba, priors


def write_csv(path, bins, centres, fold, y, proba, priors):
    with open(path, 'w', newline='') as f:
        w = csv.writer(f)
        w.writerow(['bin', 't_s', 'fold', 'label']
                   + [f'p{c}' for c in CLASSES] + [f'prior{c}' for c in CLASSES])
        for i in range(len(y)):
            w.writerow([int(bins[i]), f'{centres[i]:.6f}', int(fold[i]), int(y[i])]
                       + [repr(float(v)) for v in proba[i]]
                       + [repr(float(v)) for v in priors[i]])


def summary(fold, y, proba, priors):
    """The lines printed at the end: bins, classes, and accuracy per fold."""
    lines = [f'{len(y)} bins in {fold.max() + 1} contiguous folds']
    counts = np.bincount(y, minlength=len(CLASSES))
    lines.append('labels: ' + ', '.join(f'{c}:{k}' for c, k in zip(CLASSES, counts))
                 + f' (majority class {100 * counts.max() / counts.sum():.1f}%)')
    correct = proba.argmax(axis=1) == y
    for k in range(fold.max() + 1):
        held = fold == k
        lines.append(f'fold {k}: {held.sum()} bins, accuracy {100 * correct[held].mean():.1f}%, '
                     'priors ' + ' '.join(f'{v:.3f}' for v in priors[held][0]))
    lines.append(f'all folds: accuracy {100 * correct.mean():.1f}%')
    return lines


REPO = os.path.realpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..'))


def inside(path, root):
    """Whether path, once resolved, is root or somewhere under it."""
    path = os.path.realpath(path)
    return os.path.commonpath([path, os.path.realpath(root)]) == os.path.realpath(root)


def main(argv=None):
    args = parse_args(argv)
    if inside(args.out, REPO):
        sys.exit(f'{args.out}: inside the repository; outputs are never kept there')
    dt = load_decode_test(args.decode_test)
    dt_args = decode_test_args(dt, args)
    X, y, bins, centres = usable_bins(dt, dt_args)
    print(f'{X.shape[0]} usable bins, {X.shape[1]} features ({args.features})')

    fold, proba, priors = cross_validate(X, y, args.folds,
                                         lambda: dt.make_pipe(dt_args.shrinkage))
    write_csv(args.out, bins, centres, fold, y, proba, priors)
    for line in summary(fold, y, proba, priors):
        print(line)
    print(f'wrote {args.out}')


if __name__ == '__main__':
    main()
