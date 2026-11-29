#!/usr/bin/env python3
"""Tests for cv_probabilities.py, on small synthetic data: no dataset needed.

    python3 -m unittest discover -s decoder -v

Run with --help for this text.
"""

import csv
import os
import sys
import tempfile
import types
import unittest

import numpy as np
from sklearn.discriminant_analysis import LinearDiscriminantAnalysis
from sklearn.pipeline import make_pipeline
from sklearn.preprocessing import StandardScaler

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import cv_probabilities as cvp  # noqa: E402


def pipe():
    return make_pipeline(StandardScaler(), LinearDiscriminantAnalysis())


def synthetic(n=240, features=6, spread=1.0, seed=3, weights=(0.4, 0.3, 0.2, 0.1)):
    """Four classes, each a Gaussian around its own centre, in random order."""
    rng = np.random.default_rng(seed)
    y = rng.choice(4, size=n, p=weights)
    centres = rng.normal(0.0, 3.0, size=(4, features))
    X = centres[y] + rng.normal(0.0, spread, size=(n, features))
    return X, y


class Spy:
    """A pipeline that remembers the rows it was fitted on (column 0 holds each row's index)."""

    def __init__(self, fits):
        self.fits = fits
        self.inner = pipe()

    def fit(self, X, y):
        self.fits.append(sorted(int(v) for v in X[:, 0]))
        self.inner.fit(X, y)
        self.classes_ = self.inner.classes_
        self.steps = self.inner.steps
        return self

    def predict_proba(self, X):
        return self.inner.predict_proba(X)


class Folds(unittest.TestCase):
    def test_the_folds_are_contiguous_in_order_and_cover_every_bin_once(self):
        for n, k in ((103, 5), (10, 2), (7, 7), (7451, 5)):
            folds = cvp.contiguous_folds(n, k)
            self.assertEqual(len(folds), k)
            self.assertEqual(np.concatenate(folds).tolist(), list(range(n)))
            for f in folds:
                self.assertTrue(np.all(np.diff(f) == 1))
            sizes = [len(f) for f in folds]
            self.assertLessEqual(max(sizes) - min(sizes), 1)

    def test_fewer_than_2_folds_or_more_folds_than_bins_are_refused(self):
        for n, k in ((10, 1), (10, 0), (5, 6)):
            with self.assertRaises(ValueError):
                cvp.contiguous_folds(n, k)

    def test_folds_below_2_are_refused_on_the_command_line(self):
        with self.assertRaises(SystemExit):
            cvp.parse_args(['--out', '/tmp/x.csv', '--folds', '1'])


class CrossValidate(unittest.TestCase):
    def test_each_fold_is_fitted_on_every_other_bin_and_never_its_own(self):
        X, y = synthetic()
        X[:, 0] = np.arange(len(y))
        fits = []
        cvp.cross_validate(X, y, 5, lambda: Spy(fits))
        self.assertEqual(len(fits), 5)
        for train, test in zip(fits, cvp.contiguous_folds(len(y), 5)):
            self.assertEqual(sorted(set(train) | set(test.tolist())), list(range(len(y))))
            self.assertFalse(set(train) & set(test.tolist()))

    def test_every_bin_gets_the_probabilities_of_the_model_that_held_it_out(self):
        X, y = synthetic()
        fold, proba, priors = cvp.cross_validate(X, y, 4, pipe)
        self.assertFalse(np.isnan(proba).any())
        np.testing.assert_allclose(proba.sum(axis=1), 1.0, atol=1e-9)
        for k, test in enumerate(cvp.contiguous_folds(len(y), 4)):
            self.assertTrue(np.all(fold[test] == k))
            train = np.setdiff1d(np.arange(len(y)), test)
            alone = pipe().fit(X[train], y[train]).predict_proba(X[test])
            np.testing.assert_array_equal(proba[test], alone)

    def test_each_bins_priors_are_its_folds_training_class_frequencies(self):
        X, y = synthetic()
        fold, _, priors = cvp.cross_validate(X, y, 5, pipe)
        for k, test in enumerate(cvp.contiguous_folds(len(y), 5)):
            train = np.setdiff1d(np.arange(len(y)), test)
            expected = np.bincount(y[train], minlength=4) / len(train)
            for row in priors[test]:
                np.testing.assert_allclose(row, expected, atol=1e-12)
        # Unequal classes, so the folds' priors aren't all the same.
        self.assertGreater(np.ptp(priors[:, 0]), 0.0)

    def test_a_training_set_missing_a_class_is_refused(self):
        X, y = synthetic(n=200)
        y = np.where(y == 3, 0, y)
        y[-10:] = 3   # class 3 only in the last fold: its training set has none
        with self.assertRaisesRegex(ValueError, 'fold 4'):
            cvp.cross_validate(X, y, 5, pipe)

    def test_well_separated_classes_are_decoded_in_every_fold(self):
        X, y = synthetic(spread=0.05)
        fold, proba, priors = cvp.cross_validate(X, y, 5, pipe)
        self.assertTrue(np.all(proba.argmax(axis=1) == y))
        lines = cvp.summary(fold, y, proba, priors)
        self.assertEqual(lines[0], f'{len(y)} bins in 5 contiguous folds')
        self.assertEqual(lines[-1], 'all folds: accuracy 100.0%')

    def test_the_summary_counts_each_class_and_scores_each_fold(self):
        y = np.array([0, 1, 1, 2, 3, 3, 3, 0])
        fold = np.array([0, 0, 0, 0, 1, 1, 1, 1])
        proba = np.eye(4)[[0, 1, 2, 2, 3, 0, 0, 0]]   # 3 of 4, then 2 of 4
        priors = np.array([[0.1, 0.2, 0.3, 0.4]] * 4 + [[0.4, 0.3, 0.2, 0.1]] * 4)
        lines = cvp.summary(fold, y, proba, priors)
        self.assertEqual(lines[1], 'labels: 0:2, 1:2, 2:1, 3:3 (majority class 37.5%)')
        self.assertEqual(lines[2], 'fold 0: 4 bins, accuracy 75.0%, priors 0.100 0.200 0.300 0.400')
        self.assertEqual(lines[3], 'fold 1: 4 bins, accuracy 50.0%, priors 0.400 0.300 0.200 0.100')
        self.assertEqual(lines[4], 'all folds: accuracy 62.5%')


class Output(unittest.TestCase):
    def test_the_csv_holds_every_bin_in_order_and_reads_back_exactly(self):
        X, y = synthetic(n=60)
        fold, proba, priors = cvp.cross_validate(X, y, 3, pipe)
        bins = np.arange(len(y)) + 6
        centres = 1288.0 + 0.05 * bins
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, 'out.csv')
            cvp.write_csv(path, bins, centres, fold, y, proba, priors)
            with open(path, newline='') as f:
                rows = list(csv.reader(f))
        self.assertEqual(rows[0], ['bin', 't_s', 'fold', 'label', 'p0', 'p1', 'p2', 'p3',
                                   'prior0', 'prior1', 'prior2', 'prior3'])
        self.assertEqual(len(rows), len(y) + 1)
        for i, row in enumerate(rows[1:]):
            self.assertEqual(int(row[0]), bins[i])
            self.assertAlmostEqual(float(row[1]), centres[i], places=6)
            self.assertEqual(int(row[2]), fold[i])
            self.assertEqual(int(row[3]), y[i])
            self.assertEqual([float(v) for v in row[4:8]], proba[i].tolist())
            self.assertEqual([float(v) for v in row[8:12]], priors[i].tolist())

    def test_an_output_inside_the_repository_is_refused_before_anything_runs(self):
        for out in (os.path.join(cvp.REPO, 'cv.csv'),
                    os.path.join(cvp.REPO, 'decoder', 'cv.csv')):
            with self.assertRaises(SystemExit) as e:
                cvp.main(['--out', out, '--decode-test', '/nonexistent/decode_test.py'])
            self.assertIn('inside the repository', str(e.exception))

    def test_a_directory_whose_name_only_starts_like_the_repositorys_is_outside_it(self):
        with tempfile.TemporaryDirectory() as d:
            root = os.path.join(d, 'repo')
            os.mkdir(root)
            self.assertTrue(cvp.inside(os.path.join(root, 'a.csv'), root))
            self.assertTrue(cvp.inside(root, root))
            self.assertFalse(cvp.inside(os.path.join(d, 'repo2', 'a.csv'), root))
            self.assertFalse(cvp.inside(os.path.join(d, 'a.csv'), root))


class DecodeTestOptions(unittest.TestCase):
    def fake(self):
        return types.SimpleNamespace(parse_args=lambda: list(sys.argv))

    def test_the_settings_reach_decode_tests_own_parser(self):
        args = cvp.parse_args(['--out', '/tmp/x.csv'])
        argv = cvp.decode_test_args(self.fake(), args)
        self.assertEqual(argv, ['decode_test.py', cvp.DEFAULT_BIN, cvp.DEFAULT_MAT,
                                '--start', '10.0', '--t0', '1278.0', '--fs', '24414.0625',
                                '--mult', '3.5', '--features', 'both', '--shrinkage'])

    def test_without_shrinkage_decode_test_isnt_asked_for_it(self):
        args = cvp.parse_args(['--out', '/tmp/x.csv', '--no-shrinkage', '--features', 'counts'])
        argv = cvp.decode_test_args(self.fake(), args)
        self.assertNotIn('--shrinkage', argv)
        self.assertEqual(argv[-2:], ['--features', 'counts'])

    def test_the_command_line_is_put_back_afterwards(self):
        before = list(sys.argv)
        cvp.decode_test_args(self.fake(), cvp.parse_args(['--out', '/tmp/x.csv']))
        self.assertEqual(sys.argv, before)


if __name__ == '__main__':
    if '--help' in sys.argv[1:] or '-h' in sys.argv[1:]:
        print(__doc__)
        sys.exit(0)
    unittest.main()
