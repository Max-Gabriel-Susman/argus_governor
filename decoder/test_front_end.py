#!/usr/bin/env python3
"""Tests for front_end.py, with small models made here: no ROS, no pickle on disk.

    python3 -m unittest discover -s decoder -v

The test that runs the real adapter needs it built first
(`cargo build --release -p governor_input`), and the one that fits a model
with decode_test's own save_model needs argus_sim's tools/decode_test.py.
Each is skipped without what it needs.
"""

import argparse
import contextlib
import io
import os
import pickle
import subprocess
import sys
import tempfile
import unittest
import warnings

import numpy as np
from sklearn.discriminant_analysis import LinearDiscriminantAnalysis
from sklearn.pipeline import make_pipeline
from sklearn.preprocessing import StandardScaler

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import cv_probabilities  # noqa: E402
import front_end  # noqa: E402
import sweep  # noqa: E402

BUILT = os.access(sweep.DEFAULT_ADAPTER, os.X_OK)
HAVE_DECODE_TEST = os.path.exists(cv_probabilities.DEFAULT_DECODE_TEST)
LAYOUT = {'features': ['counts', 'power'], 'channels': 96}


def fitted(width=192, classes=(0, 1, 2, 3), n=240, shrinkage=False):
    """A StandardScaler and LDA pipeline whose class c is feature c running high."""
    rng = np.random.default_rng(0)
    X = rng.normal(size=(n, width))
    y = np.array([classes[i % len(classes)] for i in range(n)])
    for i in range(n):
        X[i, list(classes).index(y[i])] += 5.0
    lda = (LinearDiscriminantAnalysis(solver='lsqr', shrinkage='auto') if shrinkage
           else LinearDiscriminantAnalysis())
    with warnings.catch_warnings():
        warnings.simplefilter('ignore')
        return make_pipeline(StandardScaler(), lda).fit(X, y)


def bundle(pipeline=None, **layout):
    return {'pipeline': fitted() if pipeline is None else pipeline,
            'layout': dict(LAYOUT, **layout)}


def leaning(cls):
    """A frame's channels and power that the fitted() model reads as cls."""
    channels = [0] * 96
    channels[cls] = 40
    return channels, [0] * 96


def front(pipeline=None, bin_samples=1500, max_gap_bins=1200, names=None):
    """A front end on a 1500-sample grid, unless told otherwise.

    Most grid tests use 1500, the --bin-samples for a source that carries
    the board's sample index, since a step above 1 can be left off the grid.
    The default step of 1 has tests of its own, in Default.
    """
    pipeline = fitted() if pipeline is None else pipeline
    _, checked_names, priors = front_end.check_model(bundle(pipeline))
    return front_end.FrontEnd(pipeline, names or checked_names, priors,
                              front_end.Bins(bin_samples, max_gap_bins))


def kinds(lines):
    return [line.split()[0] for line in lines]


class Model(unittest.TestCase):
    def refused(self, b, words):
        with self.assertRaises(front_end.ModelError) as e:
            front_end.check_model(b)
        self.assertIn(words, str(e.exception))

    def test_a_model_with_four_classes_and_192_inputs_is_taken_with_its_priors(self):
        pipeline = fitted()
        got, names, priors = front_end.check_model(bundle(pipeline))
        self.assertIs(got, pipeline)
        self.assertEqual(names, ['counts', 'power'])
        np.testing.assert_array_equal(priors, pipeline.steps[-1][1].priors_)
        self.assertEqual(len(priors), 4)

    def test_classes_other_than_exactly_0_to_3_are_refused(self):
        self.refused(bundle(fitted(classes=(0, 1, 2))), 'not exactly [0, 1, 2, 3]')
        self.refused(bundle(fitted(classes=(1, 2, 3, 4))), 'not exactly [0, 1, 2, 3]')
        self.refused(bundle(fitted(classes=(0, 1, 2, 3, 4))), 'not exactly [0, 1, 2, 3]')
        self.refused(bundle(fitted(classes=('0', '1', '2', '3'))), 'not exactly')
        self.refused(bundle(fitted(classes=(0.0, 1.0, 2.0, 3.0))), 'not exactly')

    def test_an_input_other_than_192_wide_is_refused(self):
        self.refused(bundle(fitted(width=96), features=['counts']), '96 wide, not 192')
        self.refused(bundle(fitted(width=193)), '193 wide, not 192')

    def test_a_model_that_doesnt_say_how_wide_its_input_is_is_refused(self):
        class Unsized:
            classes_ = np.array([0, 1, 2, 3])
            priors_ = np.array([0.25, 0.25, 0.25, 0.25])

            def predict_proba(self, x):
                return np.full((len(x), 4), 0.25)

        self.refused(bundle(Unsized()), 'None wide, not 192')

    def test_a_layout_that_doesnt_fit_the_frame_is_refused(self):
        self.refused(bundle(features=['counts', 'lfp']), "['counts', 'lfp']")
        self.refused(bundle(features=['counts', 'counts']), 'not distinct')
        self.refused(bundle(features=['counts'], channels=192), '192 channels')
        self.refused(bundle(features=['counts']), 'describes 96 features')
        self.refused(bundle(channels='many'), 'no usable features')
        self.refused({'pipeline': fitted(), 'layout': {'channels': 96}}, 'no usable features')

    def test_something_other_than_decode_tests_bundle_is_refused(self):
        self.refused(fitted(), "a dict with 'pipeline' and 'layout'")
        self.refused({'pipeline': fitted()}, "a dict with 'pipeline' and 'layout'")
        self.refused(bundle(object()), 'no predict_proba')

    def test_a_model_without_usable_priors_is_refused(self):
        pipeline = fitted()
        lda = pipeline.steps[-1][1]
        for bad in ([0.25, 0.25, 0.5], [0.0, 0.3, 0.3, 0.4], [-0.1, 0.5, 0.3, 0.3],
                    [np.nan, 0.3, 0.3, 0.4], [np.inf, 0.3, 0.3, 0.4]):
            lda.priors_ = np.array(bad)
            self.refused(bundle(pipeline), 'priors')
        del lda.priors_
        self.refused(bundle(pipeline), 'priors are []')

    def test_a_model_is_loaded_from_its_pickle_and_checked(self):
        with tempfile.TemporaryDirectory() as d:
            good, bad = os.path.join(d, 'good.pkl'), os.path.join(d, 'bad.pkl')
            with open(good, 'wb') as f:
                pickle.dump(bundle(), f)
            with open(bad, 'wb') as f:
                pickle.dump(bundle(fitted(classes=(0, 1, 2))), f)
            _, names, _ = front_end.load_model(good)
            self.assertEqual(names, ['counts', 'power'])
            with self.assertRaises(front_end.ModelError):
                front_end.load_model(bad)


class Features(unittest.TestCase):
    def test_the_vector_is_the_crossings_then_the_power_in_channel_order(self):
        channels = [i % 7 for i in range(96)]
        power = [1000 + 13 * i for i in range(96)]
        x = front_end.features(['counts', 'power'], channels, power)
        self.assertEqual(x.shape, (1, 192))
        self.assertEqual(x.dtype, np.float32)
        self.assertEqual(list(x[0, :96]), channels)
        self.assertEqual(list(x[0, 96:]), power)

    def test_the_layouts_order_is_followed(self):
        channels = [i % 7 for i in range(96)]
        power = [1000 + 13 * i for i in range(96)]
        x = front_end.features(['power', 'counts'], channels, power)
        self.assertEqual(list(x[0, :96]), power)
        self.assertEqual(list(x[0, 96:]), channels)

    def test_power_goes_in_as_32_bit_floats_like_the_training_bins(self):
        power = [16777217 + i for i in range(96)]   # above 2^24: float32 rounds these
        x = front_end.features(['counts', 'power'], [0] * 96, power)
        np.testing.assert_array_equal(x[0, 96:], np.array(power, dtype=np.float32))

    @unittest.skipUnless(HAVE_DECODE_TEST, "argus_sim's decode_test.py isn't there")
    def test_a_frame_gets_what_decode_tests_saved_model_gives_its_training_bin(self):
        dt = cv_probabilities.load_decode_test(cv_probabilities.DEFAULT_DECODE_TEST)
        rng = np.random.default_rng(3)
        n, bin_len = 400, 1221
        y = np.arange(n) % 4
        counts = rng.poisson(2.0, size=(n, 96))
        counts[np.arange(n), y] += 6
        squares = rng.integers(500, 5000, size=(n, 96))
        squares[np.arange(n), 96 - 1 - y] += 4000
        powers = squares * bin_len    # per-bin sums, so the mean-square is whole
        args = argparse.Namespace(features='both', shrinkage=True, mult=3.5,
                                  fs=24414.0625, bin_s=0.05)
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, 'model.pkl')
            with contextlib.redirect_stdout(io.StringIO()):
                dt.save_model(path, args, counts, powers, y, bin_len)
            pipeline, names, priors = front_end.load_model(path)
        f = front_end.FrontEnd(pipeline, names, priors, front_end.Bins())
        # The rows save_model fitted on, built the way it builds them.
        X = np.hstack([counts.astype(np.float32), (powers / bin_len).astype(np.float32)])
        for i in range(0, n, 37):
            x = front_end.features(names, list(counts[i]), list(squares[i]))
            np.testing.assert_array_equal(x[0], X[i], f'bin {i}')
            line = f.frame(i, 96, list(counts[i]), list(squares[i]))[-1]
            got = [float(v) for v in line.split()[1:]]
            self.assertEqual(got, list(pipeline.predict_proba(X[i:i + 1])[0]), f'bin {i}')
        # And the model decodes them: well above chance on its own bins.
        self.assertGreater(np.mean(pipeline.predict(X) == y), 0.9)


class Lines(unittest.TestCase):
    def test_the_priors_come_first_and_read_back_exactly(self):
        f = front()
        (line,) = f.start()
        words = line.split()
        self.assertEqual(words[0], 'priors')
        self.assertEqual([float(w) for w in words[1:]], list(f.priors))

    def test_each_frame_is_one_line_of_its_four_probabilities_in_class_order(self):
        f = front()
        for cls in front_end.CLASSES:
            channels, power = leaning(cls)
            (line,) = f.frame(1500 * cls, 96, channels, power)
            words = line.split()
            self.assertEqual(words[0], 'frame')
            p = [float(w) for w in words[1:]]
            want = f.pipeline.predict_proba(front_end.features(f.names, channels, power))[0]
            self.assertEqual(p, list(want))
            self.assertEqual(int(np.argmax(p)), cls)
            self.assertAlmostEqual(sum(p), 1.0, places=9)

    def test_numbers_are_written_so_they_read_back_to_the_same_bits(self):
        for v in (0.1 + 0.2, 1e-300, 5e-324, 1.0, 0.0, 0.9999999999999999):
            self.assertEqual(float(front_end.number(v)), v)
        self.assertEqual(front_end.number(np.float64(0.25)), '0.25')


class Gaps(unittest.TestCase):
    def feed(self, f, samples, cls=1):
        channels, power = leaning(cls)
        return [f.frame(s, 96, channels, power) for s in samples]

    def test_frames_1500_samples_apart_are_consecutive_bins(self):
        out = self.feed(front(), [3000, 4500, 6000, 7500])
        self.assertEqual([kinds(o) for o in out], [['frame']] * 4)

    def test_lost_frames_become_missed_bins_before_the_next_one(self):
        out = self.feed(front(), [0, 1500, 6000, 7500])
        self.assertEqual([kinds(o) for o in out],
                         [['frame'], ['frame'], ['missed', 'missed', 'frame'], ['frame']])

    def test_a_repeated_frame_is_dropped(self):
        f = front()
        out = self.feed(f, [0, 1500, 1500, 3000])
        self.assertEqual([kinds(o) for o in out], [['frame'], ['frame'], [], ['frame']])
        self.assertEqual(f.repeated, 1)

    def test_a_jump_off_the_grid_or_back_writes_the_longest_gap(self):
        for jump in (1501, 2999, 1500 - 1, 0 - 1500):
            f = front(max_gap_bins=7)
            out = self.feed(f, [15000, 15000 + jump, 15000 + jump + 1500])
            self.assertEqual([kinds(o) for o in out],
                             [['frame'], ['missed'] * 7 + ['frame'], ['frame']], jump)
            self.assertEqual(f.bins.jumps, 1, jump)

    def test_a_gap_is_written_whole_up_to_the_longest_and_no_further(self):
        f = front(max_gap_bins=7)
        out = self.feed(f, [0, 1500 * 8, 1500 * 17])
        self.assertEqual([kinds(o) for o in out],
                         [['frame'], ['missed'] * 7 + ['frame'], ['missed'] * 7 + ['frame']])
        self.assertEqual(f.bins.jumps, 0)

    def test_the_sample_index_wraps_at_32_bits(self):
        f = front(bin_samples=256)   # 256 divides 2^32, so the grid survives the wrap
        out = self.feed(f, [(1 << 32) - 512, (1 << 32) - 256, 256, 512, 1024])
        self.assertEqual([kinds(o) for o in out],
                         [['frame'], ['frame'], ['missed', 'frame'], ['frame'],
                          ['missed', 'frame']])
        self.assertEqual(f.bins.jumps, 0)

    def test_an_empty_or_partial_frame_is_a_missed_bin_on_the_grid(self):
        f = front()
        channels, power = leaning(1)
        self.assertEqual(kinds(f.frame(0, 96, channels, power)), ['frame'])
        self.assertEqual(f.frame(1500, 0, channels, power), ['missed'])
        self.assertEqual(f.frame(3000, 95, channels, power), ['missed'])
        self.assertEqual(f.frame(4500, 96, channels[:95], power), ['missed'])
        self.assertEqual(f.frame(9000, 0, channels, power), ['missed'] * 3)
        self.assertEqual(kinds(f.frame(10500, 96, channels, power)), ['frame'])

    def test_the_counts_say_what_was_written(self):
        f = front(max_gap_bins=4)
        self.feed(f, [0, 1500, 6000, 6000])
        channels, power = leaning(2)
        f.frame(7500, 0, channels, power)
        self.feed(f, [7501, 7501 + 1500 * 1000])   # a jump, then a long gap on the new grid
        self.assertEqual((f.frames, f.missed, f.repeated, f.bins.jumps), (5, 11, 1, 1))
        self.assertEqual(f.summary(), '16 bins (5 frames, 11 missed), 1 repeated frames '
                                      'dropped, 1 jumps off the 1500-sample grid')

    def test_the_grid_needs_a_bin_and_a_gap_of_at_least_1(self):
        for bin_samples, gap in ((0, 5), (1500, 0)):
            with self.assertRaises(ValueError):
                front_end.Bins(bin_samples, gap)


class Default(unittest.TestCase):
    """The default grid: each frame's `sample` is its bin's number."""

    def feed(self, f, samples, cls=1):
        channels, power = leaning(cls)
        return [f.frame(s, 96, channels, power) for s in samples]

    def default_front(self):
        pipeline = fitted()
        _, names, priors = front_end.check_model(bundle(pipeline))
        return front_end.FrontEnd(pipeline, names, priors, front_end.Bins())

    def test_by_default_a_bin_is_one_step_in_the_frames_sample(self):
        self.assertEqual(front_end.Bins().bin_samples, 1)
        self.assertEqual(front_end.parse_args(['--model', 'm']).bin_samples, 1)

    def test_by_default_consecutive_bin_numbers_are_consecutive_bins(self):
        # argus_bringup's healthy log shows `sample=209 t=10.446`: bin 209.
        f = self.default_front()
        out = self.feed(f, [209, 210, 211, 212])
        self.assertEqual([kinds(o) for o in out], [['frame']] * 4)
        self.assertEqual((f.frames, f.missed, f.bins.jumps), (4, 0, 0))

    def test_by_default_a_skipped_bin_number_is_a_missed_bin(self):
        f = self.default_front()
        out = self.feed(f, [209, 210, 213, 214])
        self.assertEqual([kinds(o) for o in out],
                         [['frame'], ['frame'], ['missed', 'missed', 'frame'], ['frame']])
        self.assertEqual((f.frames, f.missed, f.bins.jumps), (4, 2, 0))

    def test_by_default_a_repeated_bin_number_is_dropped(self):
        f = self.default_front()
        out = self.feed(f, [209, 210, 210, 211])
        self.assertEqual([kinds(o) for o in out], [['frame'], ['frame'], [], ['frame']])
        self.assertEqual(f.repeated, 1)

    def test_by_default_a_restarted_board_writes_the_longest_gap(self):
        # Every step is on a grid of 1, so the step back reads as a gap
        # longer than the longest, and is written as the longest.
        f = self.default_front()
        out = self.feed(f, [5000, 5001, 3, 4])
        self.assertEqual([kinds(o) for o in out],
                         [['frame'], ['frame'], ['missed'] * 1200 + ['frame'], ['frame']])
        self.assertEqual(f.missed, 1200)

    def test_by_default_bin_numbers_wrap_at_32_bits_without_a_gap(self):
        f = self.default_front()
        out = self.feed(f, [(1 << 32) - 2, (1 << 32) - 1, 0, 1])
        self.assertEqual([kinds(o) for o in out], [['frame']] * 4)
        self.assertEqual((f.missed, f.bins.jumps), (0, 0))

    def test_by_default_a_gap_is_written_whole_up_to_the_longest(self):
        f = self.default_front()
        out = self.feed(f, [0, 1200, 1201, 2403])
        self.assertEqual([kinds(o) for o in out],
                         [['frame'], ['missed'] * 1199 + ['frame'], ['frame'],
                          ['missed'] * 1200 + ['frame']])


class Adapter(unittest.TestCase):
    @unittest.skipUnless(BUILT, 'governor_input is not built (cargo build --release)')
    def test_the_lines_go_through_the_real_adapter_without_a_bad_line(self):
        f = front()
        lines = f.start()
        channels, power = leaning(1)
        for i in range(130):
            lines += f.frame(1500 * i, 96, channels, power)
        lines += f.frame(1500 * 134, 96, channels, power)   # bins 130 to 133 lost
        channels, power = leaning(0)
        for i in range(135, 260):
            lines += f.frame(1500 * i, 96, channels, power)
        done = subprocess.run([sweep.DEFAULT_ADAPTER, '--offline'], input='\n'.join(lines) + '\n',
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        fired = [line.split()[:3] for line in done.stdout.splitlines()]
        # Real-up at 19 and after the wait; the four lost bins make the
        # input stale, and the reach to the right fires reactive-up once
        # the window has refilled with it and the wait is over.
        self.assertEqual(fired, [['bin', '19', 'real-up'], ['bin', '119', 'real-up'],
                                 ['bin', '219', 'reactive-up']])
        self.assertIn('260 bins (256 frames, 4 missed, 0 bad lines), 3 commands', done.stderr)


class CommandLine(unittest.TestCase):
    def test_help_needs_neither_ros_nor_a_model(self):
        with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(SystemExit) as e:
            front_end.main(['--help'])
        self.assertEqual(e.exception.code, 0)
        self.assertIn('--max-gap-bins', out.getvalue())
        self.assertNotIn('rclpy', sys.modules)

    def test_the_grid_options_must_be_at_least_1(self):
        for argv in (['--model', 'm', '--bin-samples', '0'], ['--model', 'm', '--max-gap-bins', '0']):
            with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as e:
                front_end.main(argv)
            self.assertEqual(e.exception.code, 2)

    def test_a_bad_model_is_refused_before_anything_is_written(self):
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, 'm.pkl')
            with open(path, 'wb') as f:
                pickle.dump(bundle(fitted(width=193)), f)
            with self.assertRaises(SystemExit) as e:
                front_end.main(['--model', path], run=self.fail, out=out)
        self.assertIn('193 wide, not 192', str(e.exception.code))
        self.assertEqual(out.getvalue(), '')

    def test_when_the_adapter_stops_reading_the_front_end_says_so_and_exits_1(self):
        def adapter_gone(f, topic, out):
            raise BrokenPipeError

        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, 'm.pkl')
            with open(path, 'wb') as f:
                pickle.dump(bundle(), f)
            with contextlib.redirect_stderr(io.StringIO()) as err, \
                    self.assertRaises(SystemExit) as e:
                front_end.main(['--model', path], run=adapter_gone, out=io.StringIO())
        self.assertEqual(e.exception.code, 1)
        self.assertIn('the adapter stopped reading', err.getvalue())
        self.assertIn('0 bins (0 frames, 0 missed)', err.getvalue())

    def test_a_good_model_writes_its_priors_then_hands_over_the_settings(self):
        seen = []
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, 'm.pkl')
            with open(path, 'wb') as f:
                pickle.dump(bundle(), f)
            with contextlib.redirect_stderr(io.StringIO()) as err:
                front_end.main(['--model', path, '--topic', '/t', '--bin-samples', '256',
                                '--max-gap-bins', '9'],
                               run=lambda f, topic, o: seen.append((f, topic, o)), out=out)
        (f, topic, o), = seen
        self.assertEqual((topic, o), ('/t', out))
        self.assertEqual((f.bins.bin_samples, f.bins.max_gap_bins), (256, 9))
        self.assertEqual(out.getvalue(), f.start()[0] + '\n')
        self.assertIn('0 bins (0 frames, 0 missed), 0 repeated frames dropped, '
                      '0 jumps off the 256-sample grid', err.getvalue())


if __name__ == '__main__':
    unittest.main()
