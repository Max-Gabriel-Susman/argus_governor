#!/usr/bin/env python3
"""The live front end: Argus frames in, the adapter's lines out.

This subscribes to the Argus receiver's topic (/argus/sensors/neural_telemetry
by default), runs the saved decoder model on each frame, and writes the lines
governor_input reads on its standard input: the model's priors once, first,
then one line per bin, either `frame` and the four class probabilities or
`missed`. Pipe it into the adapter:

  front_end.py --model ~/argus_model.pkl | governor_input --to 127.0.0.1:7422

The model is the pickle argus_sim's tools/decode_test.py writes with
--save-model: a dict holding a fitted scikit-learn `pipeline` and the
`layout` of its input. Unpickling runs code, so load only a pickle you made.
The front end refuses a model whose classes aren't exactly 0 to 3 (the
decoder's: 0 right, 1 up, 2 left, 3 down), whose input isn't 192 wide, whose
layout isn't the frame's two fields over its 96 channels, or whose last step
has no priors.

Each frame's feature vector follows the layout's order, as decode_test's
save_model stacks it: for ["counts", "power"], the 96 channels' threshold
crossings, then their 96 mean-square spike-band powers, as 32-bit floats.
The frame carries power as mean-square already, which is what save_model
fits on.

Bins: the frame's `sample` is the bin's number. The Arty firmware's main
loop sends each frame with argus_send_frame(bin, ...), and its comment says
the sample on the wire is the bin number and t the bin's time at the sweep
rate. So by default consecutive frames are 1 apart (--bin-samples 1); a
source that numbers frames by the board's sample index instead, 1500 a bin
in argus_sim's fabric, needs --bin-samples 1500. A larger step that stays on
that grid means frames were lost on the way (the topic is best effort), and
each lost bin is written as `missed`, so the filter counts bins as the board
made them. A repeated sample is dropped. A step off the grid, or back, or
more than --max-gap-bins bins long (a restarted board or replay) is written
as --max-gap-bins missed bins: enough to make the input stale and to see out
any waiting period. With the default step every step is on the grid, so a
step back counts as a long gap, not a jump. A frame with no channels, or
with fewer or more than the model's, is a missed bin too, never a guess.

The front end has no clock of its own. If frames stop altogether it writes
nothing, so nothing fires, and the host holds its last setpoints.

ROS 2 (rclpy) and argus_core's message type are needed only to run it live,
from a shell with the Argus workspace sourced. Everything else here is
plain functions, tested without ROS by test_front_end.py.

The model is fitted on session indy_20161005_06 from O'Doherty, Cardoso,
Makin and Sabes (Zenodo, doi:10.5281/zenodo.583331, CC-BY-4.0). This is a
bench demonstration on replayed data.
"""

import argparse
import pickle
import sys

import numpy as np

TOPIC = '/argus/sensors/neural_telemetry'
CLASSES = (0, 1, 2, 3)
CHANNELS = 96
WIDTH = 192
FIELDS = {'counts': 'channels', 'power': 'power'}
BIN_SAMPLES = 1
MAX_GAP_BINS = 1200
SAMPLE_WRAP = 1 << 32
WARN_JUMPS = 5
MISSED = 'missed'


class ModelError(ValueError):
    """The model isn't one the front end can use, and why."""


def check_model(bundle):
    """The pipeline, the layout's feature names and the priors of a usable model.

    Raises ModelError naming the first thing wrong.
    """
    if not isinstance(bundle, dict) or 'pipeline' not in bundle or 'layout' not in bundle:
        raise ModelError("not a decode_test model: expected a dict with 'pipeline' and 'layout'")
    pipeline, layout = bundle['pipeline'], bundle['layout']
    if not hasattr(pipeline, 'predict_proba'):
        raise ModelError('the pipeline gives no class probabilities (no predict_proba)')

    classes = np.asarray(getattr(pipeline, 'classes_', []))
    if not np.issubdtype(classes.dtype, np.integer) or list(classes) != list(CLASSES):
        raise ModelError(f'the classes are {list(classes)}, not exactly {list(CLASSES)}')

    width = getattr(pipeline, 'n_features_in_', None)
    if width != WIDTH:
        raise ModelError(f'the input is {width} wide, not {WIDTH}')

    try:
        names = list(layout['features'])
        channels = int(layout['channels'])
    except (KeyError, TypeError, ValueError) as e:
        raise ModelError(f'the layout has no usable features and channels ({e!r})') from None
    unknown = [n for n in names if n not in FIELDS]
    if unknown or len(set(names)) != len(names):
        raise ModelError(f'the layout features {names} are not distinct names '
                         f'from {sorted(FIELDS)}')
    if channels != CHANNELS:
        raise ModelError(f'the layout has {channels} channels, and a frame has {CHANNELS}')
    if len(names) * channels != width:
        raise ModelError(f'the layout describes {len(names) * channels} features, '
                         f'and the pipeline takes {width}')

    last = pipeline.steps[-1][1] if hasattr(pipeline, 'steps') else pipeline
    priors = np.asarray(getattr(last, 'priors_', []), dtype=np.float64)
    if priors.shape != (len(CLASSES),) or not np.all(np.isfinite(priors)) \
            or not np.all(priors > 0):
        raise ModelError(f'the priors are {list(priors)}, not {len(CLASSES)} finite '
                         'numbers above 0')
    return pipeline, names, priors


def load_model(path):
    """Unpickle a model and check it. Only load pickles you made."""
    with open(path, 'rb') as f:
        bundle = pickle.load(f)
    return check_model(bundle)


def features(names, channels, power):
    """One frame's feature vector, (1, 96 * len(names)), in the layout's order."""
    fields = {'channels': channels, 'power': power}
    parts = [np.asarray(fields[FIELDS[n]], dtype=np.float32) for n in names]
    return np.concatenate(parts).reshape(1, -1)


def number(value):
    """A float written so the adapter reads back the same bits."""
    return repr(float(value))


def priors_line(priors):
    return 'priors ' + ' '.join(number(p) for p in priors)


def frame_line(probabilities):
    return 'frame ' + ' '.join(number(p) for p in probabilities)


class Bins:
    """The bin grid: how many bins were lost before each frame's sample."""

    def __init__(self, bin_samples=BIN_SAMPLES, max_gap_bins=MAX_GAP_BINS):
        if bin_samples < 1 or max_gap_bins < 1:
            raise ValueError('the bin length and the longest gap must be at least 1')
        self.bin_samples = bin_samples
        self.max_gap_bins = max_gap_bins
        self.last = None
        self.jumps = 0

    def missed_before(self, sample):
        """Bins lost since the last frame, or None for a repeated sample."""
        last, self.last = self.last, sample
        if last is None:
            return 0
        step = (sample - last) % SAMPLE_WRAP
        if step == 0:
            return None
        bins, off_grid = divmod(step, self.bin_samples)
        if off_grid:
            self.jumps += 1
            return self.max_gap_bins
        return min(bins - 1, self.max_gap_bins)


class FrontEnd:
    """Frames in, the adapter's lines out, with no ROS and no I/O."""

    def __init__(self, pipeline, names, priors, bins):
        self.pipeline = pipeline
        self.names = names
        self.priors = priors
        self.bins = bins
        self.frames = 0
        self.missed = 0
        self.repeated = 0

    def start(self):
        """The first line: the priors."""
        return [priors_line(self.priors)]

    def frame(self, sample, channel_count, channels, power):
        """The lines for one frame: any lost bins, then the frame's own."""
        lost = self.bins.missed_before(sample)
        if lost is None:
            self.repeated += 1
            return []
        self.missed += lost
        if channel_count != CHANNELS or len(channels) != CHANNELS or len(power) != CHANNELS:
            self.missed += 1
            return [MISSED] * (lost + 1)
        p = self.pipeline.predict_proba(features(self.names, channels, power))[0]
        self.frames += 1
        return [MISSED] * lost + [frame_line(p)]

    def summary(self):
        return (f'{self.frames + self.missed} bins ({self.frames} frames, '
                f'{self.missed} missed), {self.repeated} repeated frames dropped, '
                f'{self.bins.jumps} jumps off the {self.bins.bin_samples}-sample grid')


def write(out, lines):
    for line in lines:
        out.write(line + '\n')
    out.flush()


def spin(front, topic, out):
    """Subscribe to the topic and write each frame's lines until interrupted."""
    import rclpy
    from rclpy.qos import qos_profile_sensor_data
    from argus_core.msg import NeuralFrame

    rclpy.init()
    node = rclpy.create_node('governor_front_end')

    def on_frame(msg):
        jumps = front.bins.jumps
        write(out, front.frame(int(msg.sample), int(msg.channel_count),
                               msg.channels, msg.power))
        if jumps < front.bins.jumps <= WARN_JUMPS:
            print(f'front end: sample {msg.sample} is off the {front.bins.bin_samples}-sample '
                  'grid; if every frame says this, check --bin-samples', file=sys.stderr)

    node.create_subscription(NeuralFrame, topic, on_frame, qos_profile_sensor_data)
    print(f'front end: subscribed to {topic}', file=sys.stderr)
    try:
        rclpy.spin(node)
    except KeyboardInterrupt:
        pass
    finally:
        node.destroy_node()
        if rclpy.ok():
            rclpy.shutdown()


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        description=__doc__.split('\n\n')[0],
        epilog=__doc__.split('\n\n', 1)[1],
        formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('--model', required=True,
                   help="decode_test's --save-model pickle (load only one you made)")
    p.add_argument('--topic', default=TOPIC, help=f'the frames topic (default {TOPIC})')
    p.add_argument('--bin-samples', type=int, default=BIN_SAMPLES,
                   help='the step in `sample` from one bin to the next (default '
                        f'{BIN_SAMPLES}: the firmware numbers bins; 1500 if it '
                        "carries the board's sample index)")
    p.add_argument('--max-gap-bins', type=int, default=MAX_GAP_BINS,
                   help='the most missed bins written for one gap, and the count '
                        f'written for a jump off the grid (default {MAX_GAP_BINS})')
    args = p.parse_args(argv)
    if args.bin_samples < 1:
        p.error('--bin-samples must be at least 1')
    if args.max_gap_bins < 1:
        p.error('--max-gap-bins must be at least 1')
    return args


def main(argv=None, run=spin, out=None):
    args = parse_args(argv)
    out = sys.stdout if out is None else out
    try:
        pipeline, names, priors = load_model(args.model)
    except ModelError as e:
        sys.exit(f'{args.model}: {e}')
    front = FrontEnd(pipeline, names, priors, Bins(args.bin_samples, args.max_gap_bins))
    print(f'front end: model {args.model}, features {names}, priors '
          + ' '.join(f'{p:.3f}' for p in priors), file=sys.stderr)
    try:
        write(out, front.start())
        run(front, args.topic, out)
    except BrokenPipeError:
        print('front end: the adapter stopped reading', file=sys.stderr)
        sys.exit(1)
    finally:
        print(f'front end: {front.summary()}', file=sys.stderr)


if __name__ == '__main__':
    main()
