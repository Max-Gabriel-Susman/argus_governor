//! Property tests for the decoder input's filter. proptest generates random
//! parameters, priors and streams of bins: runs of frames leaning toward one
//! class, missed bins alone and in runs, and frames that aren't valid. The
//! filter's commands are then checked against the rules:
//!
//! 1. The filter fires exactly what a plain model of the rules fires, which
//!    looks back over the whole stream at each bin instead of keeping a
//!    window.
//! 2. Never two commands within the waiting period.
//! 3. No command without one class the most probable in k of the last n
//!    bins, with its mean equal-prior probability over them at the
//!    threshold or above.
//! 4. Stale input fires nothing: no command until n bins have passed since
//!    the last run of missed or bad bins long enough to be stale, and a
//!    stream with no valid frames never fires.
//! 5. The same input always gives the same output.
//!
//! When a property fails, proptest shrinks the stream to a short one that
//! still fails, prints it, and saves its seed next to this file, in
//! `properties.proptest-regressions`. Commit that file: proptest runs the
//! saved cases first, every time.

use governor_intent::{Bin, CLASSES, Filter, Fired, Intent, Params, Priors};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

/// Random streams per property.
const CASES: u32 = 1_000;

/// A stretch of the stream.
#[derive(Clone, Debug)]
enum Stretch {
    /// Frames leaning `lean` of the way toward `class`, the rest spread by
    /// the noise. The fifth number of each bin's noise makes a few of them
    /// missed or bad, a few sum to a little off 1, and a few tie two classes
    /// for most probable.
    Lean {
        class: usize,
        lean: f64,
        noise: Vec<[f64; 5]>,
    },
    /// Missed bins in a row.
    Missed(usize),
}

fn stretch() -> impl Strategy<Value = Stretch> {
    let lean = (
        0..CLASSES,
        0.0..1.0f64,
        prop::collection::vec(prop::array::uniform5(0.0..1.0f64), 1..80),
    )
        .prop_map(|(class, lean, noise)| Stretch::Lean { class, lean, noise });
    let missed = (1..6usize).prop_map(Stretch::Missed);
    prop_oneof![4 => lean, 1 => missed]
}

/// The bins a stretch stands for.
fn bins(stretches: &[Stretch]) -> Vec<Bin> {
    let mut bins = Vec::new();
    for stretch in stretches {
        match stretch {
            Stretch::Missed(count) => bins.extend(std::iter::repeat_n(Bin::Missed, *count)),
            Stretch::Lean { class, lean, noise } => {
                for n in noise {
                    let mut p = [0.0; CLASSES];
                    for (i, share) in p.iter_mut().enumerate() {
                        *share = (1.0 - lean) * n[i] + if i == *class { *lean } else { 0.0 };
                    }
                    let sum: f64 = p.iter().sum();
                    if sum > 0.0 {
                        p.iter_mut().for_each(|share| *share /= sum);
                    }
                    // A bad frame still leans toward its class, so a filter
                    // that took it would count it as a vote.
                    let other = (class + 1) % CLASSES;
                    let bin = match n[4] {
                        x if x < 0.06 => Bin::Missed,
                        x if x < 0.07 => {
                            p[other] = f64::NAN;
                            Bin::Frame(p)
                        }
                        x if x < 0.08 => {
                            p[other] = f64::INFINITY;
                            Bin::Frame(p)
                        }
                        x if x < 0.09 => {
                            p[other] = -p[other] - 0.01;
                            Bin::Frame(p)
                        }
                        x if x < 0.10 => Bin::Frame(p.map(|share| share * 1.2)),
                        x if x < 0.11 => Bin::Frame(p.map(|share| share * 0.8)),
                        // Off 1 by up to 1.5%, either side of the tolerance.
                        x if x < 0.20 => {
                            let scale = 1.0 + (x - 0.155) / 3.0;
                            Bin::Frame(p.map(|share| share * scale))
                        }
                        // A tie for most probable, which should be no vote.
                        // It's still a tie after the priors are divided out
                        // when they're equal, since dividing by 0.25 is exact.
                        x if x < 0.30 => {
                            p[other] = p[*class];
                            let sum: f64 = p.iter().sum();
                            Bin::Frame(p.map(|share| share / sum))
                        }
                        _ => Bin::Frame(p),
                    };
                    bins.push(bin);
                }
            }
        }
    }
    bins
}

/// Any valid parameters, small enough that commands fire often.
fn params() -> impl Strategy<Value = Params> {
    (1..=30usize)
        .prop_flat_map(|window_bins| {
            (
                Just(window_bins),
                (window_bins / 2 + 1)..=window_bins,
                0.0..=1.0f64,
                0..120u64,
                1..=5usize,
                0.0..0.02f64,
            )
        })
        .prop_map(
            |(window_bins, agree_bins, threshold, wait_bins, stale_bins, sum_tolerance)| Params {
                agree_bins,
                window_bins,
                threshold,
                wait_bins,
                stale_bins,
                sum_tolerance,
            },
        )
}

fn priors() -> impl Strategy<Value = Priors> {
    prop_oneof![
        1 => Just(Priors::EQUAL),
        3 => prop::array::uniform4(0.05..1.0f64).prop_map(|p| Priors::new(p).unwrap()),
    ]
}

fn case() -> impl Strategy<Value = (Params, Priors, Vec<Bin>)> {
    (params(), priors(), prop::collection::vec(stretch(), 1..16))
        .prop_map(|(params, priors, stretches)| (params, priors, bins(&stretches)))
}

/// Everything the filter fires on a stream, from a fresh start.
fn run(params: Params, priors: Priors, bins: &[Bin]) -> Vec<Fired> {
    let mut filter = Filter::new(params, priors).unwrap();
    bins.iter().filter_map(|&bin| filter.push(bin)).collect()
}

// The model: the rules put as plainly as they can be, looking back over the
// whole stream at each bin. Its sums go in the same order as the filter's,
// oldest first, so the two agree to the bit at the threshold.

/// A bin's equal-prior probabilities, or `None` if it's missed or not a
/// valid set of probabilities.
fn model_equal_prior(params: &Params, priors: &Priors, bin: &Bin) -> Option<[f64; CLASSES]> {
    let Bin::Frame(p) = bin else { return None };
    if p.iter().any(|x| x.is_nan() || x.is_infinite() || *x < 0.0) {
        return None;
    }
    let sum: f64 = p.iter().sum();
    if (sum - 1.0).abs() > params.sum_tolerance {
        return None;
    }
    let priors = priors.get();
    let scaled: Vec<f64> = (0..CLASSES).map(|c| p[c] / priors[c]).collect();
    let total: f64 = scaled.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    Some(std::array::from_fn(|c| scaled[c] / total))
}

/// The class with the highest probability, if no other has the same.
fn model_most_probable(p: &[f64; CLASSES]) -> Option<usize> {
    (0..CLASSES).find(|&c| (0..CLASSES).all(|other| other == c || p[other] < p[c]))
}

/// The votes for each class over the bins, and the mean of each class's
/// probability over `window` bins.
fn model_tally(window: &[Option<[f64; CLASSES]>]) -> ([usize; CLASSES], [f64; CLASSES]) {
    let mut votes = [0; CLASSES];
    let mut sums = [0.0; CLASSES];
    for p in window.iter().flatten() {
        if let Some(c) = model_most_probable(p) {
            votes[c] += 1;
        }
        for (sum, share) in sums.iter_mut().zip(p) {
            *sum += share;
        }
    }
    (votes, sums.map(|sum| sum / window.len() as f64))
}

/// Whether bin `i` ends a run of missed or bad bins long enough to be stale.
fn ends_a_stale_run(params: &Params, equal: &[Option<[f64; CLASSES]>], i: usize) -> bool {
    i + 1 >= params.stale_bins
        && equal[i + 1 - params.stale_bins..=i]
            .iter()
            .all(Option::is_none)
}

/// Whether the filter may look at the window at bin `t`: n bins have passed
/// since the input was last stale.
fn model_window_full(params: &Params, equal: &[Option<[f64; CLASSES]>], t: usize) -> bool {
    let n = params.window_bins;
    t + 1 >= n && !(t + 1 - n..=t).any(|i| ends_a_stale_run(params, equal, i))
}

fn model(params: Params, priors: Priors, bins: &[Bin]) -> Vec<Fired> {
    let equal: Vec<_> = bins
        .iter()
        .map(|bin| model_equal_prior(&params, &priors, bin))
        .collect();
    let n = params.window_bins;
    let mut fired: Vec<Fired> = Vec::new();
    for t in 0..bins.len() {
        if !model_window_full(&params, &equal, t) {
            continue;
        }
        if let Some(last) = fired.last()
            && (t as u64) < last.bin + params.wait_bins
        {
            continue;
        }
        let (votes, means) = model_tally(&equal[t + 1 - n..=t]);
        let Some(c) = (0..CLASSES).find(|&c| votes[c] >= params.agree_bins) else {
            continue;
        };
        if means[c] >= params.threshold {
            fired.push(Fired {
                intent: Intent::from_class(c).unwrap(),
                bin: t as u64,
                votes: votes[c],
                confidence: means[c],
            });
        }
    }
    fired
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: CASES,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn the_filter_fires_what_the_model_fires((params, priors, bins) in case()) {
        prop_assert_eq!(run(params, priors, &bins), model(params, priors, &bins));
    }

    #[test]
    fn never_two_commands_within_the_waiting_period((params, priors, bins) in case()) {
        let fired = run(params, priors, &bins);
        for pair in fired.windows(2) {
            prop_assert!(
                pair[1].bin - pair[0].bin >= params.wait_bins,
                "{:?} then {:?}, with a wait of {}", pair[0], pair[1], params.wait_bins
            );
        }
    }

    #[test]
    fn no_command_without_k_of_n_agreement_above_the_threshold(
        (params, priors, bins) in case(),
    ) {
        let n = params.window_bins;
        for fired in run(params, priors, &bins) {
            let t = fired.bin as usize;
            prop_assert!(t + 1 >= n, "{:?} before the window filled", fired);
            let window: Vec<_> = bins[t + 1 - n..=t]
                .iter()
                .map(|bin| model_equal_prior(&params, &priors, bin))
                .collect();
            let (votes, means) = model_tally(&window);
            let c = fired.intent.class();
            prop_assert!(votes[c] >= params.agree_bins, "{:?}: {:?} votes", fired, votes);
            prop_assert!(means[c] >= params.threshold, "{:?}: means {:?}", fired, means);
        }
    }

    #[test]
    fn stale_input_fires_nothing((params, priors, bins) in case()) {
        let equal: Vec<_> = bins
            .iter()
            .map(|bin| model_equal_prior(&params, &priors, bin))
            .collect();
        for fired in run(params, priors, &bins) {
            prop_assert!(
                model_window_full(&params, &equal, fired.bin as usize),
                "{:?} within {} bins of stale input", fired, params.window_bins
            );
        }
        // Without its valid frames, the same stream never fires.
        let invalid: Vec<Bin> = bins
            .iter()
            .zip(&equal)
            .filter(|(_, equal)| equal.is_none())
            .map(|(&bin, _)| bin)
            .collect();
        prop_assert_eq!(run(params, priors, &invalid), vec![]);
    }

    #[test]
    fn the_same_input_always_gives_the_same_output((params, priors, bins) in case()) {
        let first = run(params, priors, &bins);
        prop_assert_eq!(&first, &run(params, priors, &bins));
        // A copy taken part way through carries on the same as the original.
        let mut filter = Filter::new(params, priors).unwrap();
        let half = bins.len() / 2;
        let mut fired: Vec<Fired> = bins[..half].iter().filter_map(|&bin| filter.push(bin)).collect();
        let mut copy = filter.clone();
        let rest: Vec<Fired> = bins[half..].iter().filter_map(|&bin| filter.push(bin)).collect();
        let copied: Vec<Fired> = bins[half..].iter().filter_map(|&bin| copy.push(bin)).collect();
        prop_assert_eq!(&rest, &copied);
        fired.extend(rest);
        prop_assert_eq!(fired, first);
    }
}
