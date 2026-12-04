//! governor_intent: the decoder input's filter. It decides when the Argus
//! decoder's output counts as one of the four step commands to the primary
//! host.
//!
//! The decoder classifies each bin of neural data (50 ms, 20 bins a second)
//! into one of four reach directions and gives a probability for each. One
//! bin is far too little to act on, so the filter is fed one bin at a time,
//! the four probabilities or a missed frame, and fires a command only when
//! all of these hold:
//!
//! - **Agreement:** one class is the most probable in at least `agree_bins`
//!   of the last `window_bins` bins (15 of 20 by default).
//! - **Confidence:** that class's mean probability over the window clears
//!   `threshold` (0.5 by default). The probabilities are equal-prior ones:
//!   each class's probability is divided by its prior and the four are
//!   renormalized, so a class the decoder saw more often in training gets no
//!   head start. For
//!   LDA, the decoder's classifier, that's exactly the posterior it would
//!   give with equal priors. The priors are inputs (the decoder's `priors_`),
//!   and "most probable" in the agreement rule means the same equal-prior
//!   probabilities. A missed bin adds nothing to the mean, which is still
//!   taken over the whole window.
//! - **Waiting:** at least `wait_bins` bins have passed since the last
//!   command (100 by default, 5 s at 20 bins a second).
//! - **Fresh input:** `stale_bins` missed bins in a row (3 by default) clear
//!   the window, and nothing fires until it has filled again.
//!
//! The defaults for k, the threshold and the waiting period are the ones
//! `decoder/sweep.py` picked on the decoder's cross-validated output: with
//! the decoder's priors and at least two commands a minute, the lowest share
//! of commands against the window's true direction, then the highest share
//! with it. The window and the stale count weren't swept.
//!
//! The filter counts bins, never seconds, and reads no clock, so an offline
//! replay and a live run of the same bins give the same commands.
//!
//! Bad input never fires a command: a frame with a probability that's NaN,
//! infinite or negative, or whose probabilities sum to more than
//! `sum_tolerance` away from 1, counts as a missed frame.
//!
//! No I/O and no allocator: plain `core`, with the window in a fixed array.

// std only for the unit tests, which run on the host.
#![cfg_attr(not(test), no_std)]

use core::fmt;

/// How many classes the decoder has.
pub const CLASSES: usize = 4;

/// The longest window the filter can keep, in bins.
pub const MAX_WINDOW_BINS: usize = 64;

/// One of the decoder's four classes: the direction of the reach.
///
/// The order is the Argus decoder's. Its labels come from `labels_for` in
/// argus_sim's `tools/decode_test.py`, which quantizes the angle from the
/// cursor to the target at each bin's center: class 1 from 45 to 135 degrees,
/// class 2 from 135 degrees round to -135, class 3 from -135 to -45, and
/// class 0 for the rest. `argus_inference`'s node labels its training bins
/// the same way and documents the classes as 0 right (+x), 1 up (+y), 2 left
/// (-x) and 3 down (-y), the order its velocity commands follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Intent {
    /// Class 0, toward +x: `reactive-up`.
    Right = 0,
    /// Class 1, toward +y: `real-up`.
    Up = 1,
    /// Class 2, toward -x: `reactive-down`.
    Left = 2,
    /// Class 3, toward -y: `real-down`.
    Down = 3,
}

impl Intent {
    /// In the decoder's class order.
    pub const ALL: [Self; CLASSES] = [Self::Right, Self::Up, Self::Left, Self::Down];

    /// The intent for the decoder's class number, if there is one.
    pub fn from_class(class: usize) -> Option<Self> {
        Self::ALL.get(class).copied()
    }

    /// The decoder's class number.
    pub fn class(self) -> usize {
        self as usize
    }

    /// The step command the intent stands for, by its name on the host's
    /// command port.
    pub fn command(self) -> &'static str {
        match self {
            Self::Up => "real-up",
            Self::Down => "real-down",
            Self::Right => "reactive-up",
            Self::Left => "reactive-down",
        }
    }
}

/// One bin of the decoder's output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bin {
    /// The probability of each class, in the decoder's class order.
    Frame([f64; CLASSES]),
    /// No frame arrived for the bin.
    Missed,
}

/// The filter's parameters. `Params::default()` gives the values the sweep
/// picked, and the starting values for the rest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    /// k: the bins of the window one class must be the most probable in.
    pub agree_bins: usize,
    /// n: the window, the last this many bins.
    pub window_bins: usize,
    /// The winning class's mean equal-prior probability over the window
    /// must be at least this.
    pub threshold: f64,
    /// The bins that must pass after a command before the next one.
    pub wait_bins: u64,
    /// This many missed bins in a row clear the window.
    pub stale_bins: usize,
    /// How far from 1 a frame's probabilities may sum.
    pub sum_tolerance: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            agree_bins: 15,
            window_bins: 20,
            threshold: 0.5,
            wait_bins: 100,
            stale_bins: 3,
            sum_tolerance: 0.01,
        }
    }
}

/// The decoder's prior for each class, in its class order: how often it saw
/// each class in training. Only the ratios matter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Priors([f64; CLASSES]);

impl Priors {
    /// The same prior for every class, which leaves the probabilities as
    /// they are.
    pub const EQUAL: Self = Self([0.25; CLASSES]);

    /// The priors, if each one is finite and above 0.
    pub fn new(priors: [f64; CLASSES]) -> Result<Self, Invalid> {
        match priors
            .iter()
            .position(|&prior| !(prior.is_finite() && prior > 0.0))
        {
            Some(class) => Err(Invalid::Prior { class }),
            None => Ok(Self(priors)),
        }
    }

    pub fn get(&self) -> [f64; CLASSES] {
        self.0
    }
}

/// Why the filter can't be set up with these parameters or priors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// The window must be 1 to `MAX_WINDOW_BINS` bins.
    Window { window_bins: usize },
    /// Agreement must be more than half the window, so only one class can
    /// reach it, and no more than the window.
    Agreement {
        agree_bins: usize,
        window_bins: usize,
    },
    /// The threshold must be from 0 to 1.
    Threshold,
    /// At least one missed bin must make the input stale.
    Stale,
    /// The tolerance on a frame's sum must be at least 0 and below 1.
    Tolerance,
    /// Each prior must be finite and above 0.
    Prior { class: usize },
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Window { window_bins } => write!(
                f,
                "a window of {window_bins} bins is outside 1 to {MAX_WINDOW_BINS}"
            ),
            Self::Agreement {
                agree_bins,
                window_bins,
            } => write!(
                f,
                "agreement in {agree_bins} of {window_bins} bins must be more than half \
                 the window and no more than all of it"
            ),
            Self::Threshold => f.write_str("the threshold must be from 0 to 1"),
            Self::Stale => f.write_str("stale input needs at least 1 missed bin"),
            Self::Tolerance => f.write_str("the tolerance on a frame's sum must be from 0 to 1"),
            Self::Prior { class } => write!(f, "the prior for class {class} must be above 0"),
        }
    }
}

impl Params {
    /// Whether the parameters make sense together.
    pub fn check(&self) -> Result<(), Invalid> {
        let window_bins = self.window_bins;
        if !(1..=MAX_WINDOW_BINS).contains(&window_bins) {
            return Err(Invalid::Window { window_bins });
        }
        let agree_bins = self.agree_bins;
        if agree_bins > window_bins || 2 * agree_bins <= window_bins {
            return Err(Invalid::Agreement {
                agree_bins,
                window_bins,
            });
        }
        // Written so that NaN fails too.
        if !(self.threshold >= 0.0 && self.threshold <= 1.0) {
            return Err(Invalid::Threshold);
        }
        if self.stale_bins == 0 {
            return Err(Invalid::Stale);
        }
        if !(self.sum_tolerance >= 0.0 && self.sum_tolerance < 1.0) {
            return Err(Invalid::Tolerance);
        }
        Ok(())
    }
}

/// A command the filter fired.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fired {
    pub intent: Intent,
    /// The bin it fired on, counting every bin from 0, missed ones too.
    pub bin: u64,
    /// The bins of the window the intent was the most probable in.
    pub votes: usize,
    /// Its mean equal-prior probability over the window.
    pub confidence: f64,
}

/// The filter: fed one bin at a time, it says when a command fires.
#[derive(Clone, Debug)]
pub struct Filter {
    params: Params,
    priors: Priors,
    /// The last `len` bins, oldest first from `next - len` (wrapping at
    /// `window_bins`): each frame's equal-prior probabilities, or `None` for
    /// a missed bin.
    window: [Option<[f64; CLASSES]>; MAX_WINDOW_BINS],
    next: usize,
    len: usize,
    /// Missed bins in a row, up to the last one.
    missed_in_a_row: usize,
    /// The number of the next bin.
    bin: u64,
    last_fired: Option<u64>,
}

impl Filter {
    pub fn new(params: Params, priors: Priors) -> Result<Self, Invalid> {
        params.check()?;
        Ok(Self {
            params,
            priors,
            window: [None; MAX_WINDOW_BINS],
            next: 0,
            len: 0,
            missed_in_a_row: 0,
            bin: 0,
            last_fired: None,
        })
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    pub fn priors(&self) -> &Priors {
        &self.priors
    }

    /// Takes the next bin, and returns the command it fires, if any.
    pub fn push(&mut self, bin: Bin) -> Option<Fired> {
        let number = self.bin;
        self.bin += 1;

        let entry = match bin {
            Bin::Frame(probabilities) => self.equal_prior(probabilities),
            Bin::Missed => None,
        };
        if entry.is_some() {
            self.missed_in_a_row = 0;
        } else {
            self.missed_in_a_row = self.missed_in_a_row.saturating_add(1);
            if self.missed_in_a_row >= self.params.stale_bins {
                self.len = 0;
                return None;
            }
        }
        let window_bins = self.params.window_bins;
        self.window[self.next] = entry;
        self.next = (self.next + 1) % window_bins;
        self.len = (self.len + 1).min(window_bins);

        if self.len < window_bins {
            return None;
        }
        if let Some(last) = self.last_fired
            && number - last < self.params.wait_bins
        {
            return None;
        }
        let (intent, votes) = self.most_votes()?;
        if votes < self.params.agree_bins {
            return None;
        }
        // Never NaN: every frame in the window was checked on the way in.
        let confidence = self.mean(intent);
        if confidence < self.params.threshold {
            return None;
        }
        self.last_fired = Some(number);
        Some(Fired {
            intent,
            bin: number,
            votes,
            confidence,
        })
    }

    /// A frame's equal-prior probabilities, or `None` if the frame isn't a
    /// valid set of probabilities.
    fn equal_prior(&self, probabilities: [f64; CLASSES]) -> Option<[f64; CLASSES]> {
        if !probabilities.iter().all(|&p| p.is_finite() && p >= 0.0) {
            return None;
        }
        let sum: f64 = probabilities.iter().sum();
        let tolerance = self.params.sum_tolerance;
        if !(sum >= 1.0 - tolerance && sum <= 1.0 + tolerance) {
            return None;
        }
        let mut scaled = probabilities;
        for (share, prior) in scaled.iter_mut().zip(self.priors.0) {
            *share /= prior;
        }
        let total: f64 = scaled.iter().sum();
        if !(total.is_finite() && total > 0.0) {
            return None;
        }
        for share in &mut scaled {
            *share /= total;
        }
        Some(scaled)
    }

    /// The window's bins, oldest first.
    fn bins(&self) -> impl Iterator<Item = &Option<[f64; CLASSES]>> {
        let window_bins = self.params.window_bins;
        let start = (self.next + window_bins - self.len) % window_bins;
        (0..self.len).map(move |i| &self.window[(start + i) % window_bins])
    }

    /// The class most probable in the most bins, and in how many. A bin
    /// where two classes tie for most probable, or a missed one, counts for
    /// none.
    fn most_votes(&self) -> Option<(Intent, usize)> {
        let mut votes = [0usize; CLASSES];
        for probabilities in self.bins().flatten() {
            if let Some(class) = most_probable(probabilities) {
                votes[class] += 1;
            }
        }
        let (class, &most) = votes.iter().enumerate().max_by_key(|&(_, &n)| n)?;
        if most == 0 {
            return None;
        }
        Some((Intent::from_class(class)?, most))
    }

    /// The class's mean probability over the whole window.
    fn mean(&self, intent: Intent) -> f64 {
        let class = intent.class();
        let sum: f64 = self
            .bins()
            .flatten()
            .map(|probabilities| probabilities[class])
            .sum();
        sum / self.params.window_bins as f64
    }
}

/// The one class with the highest probability, or `None` on a tie.
fn most_probable(probabilities: &[f64; CLASSES]) -> Option<usize> {
    let highest = probabilities.iter().copied().fold(f64::MIN, f64::max);
    let mut at_highest = probabilities
        .iter()
        .enumerate()
        .filter(|&(_, &p)| p == highest);
    match (at_highest.next(), at_highest.next()) {
        (Some((class, _)), None) => Some(class),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with `p` on `intent` and the rest shared evenly.
    fn frame(intent: Intent, p: f64) -> Bin {
        let mut probabilities = [(1.0 - p) / 3.0; CLASSES];
        probabilities[intent.class()] = p;
        Bin::Frame(probabilities)
    }

    fn new_filter(params: Params) -> Filter {
        Filter::new(params, Priors::EQUAL).unwrap()
    }

    /// The defaults with no waiting period, so each test sees every bin a
    /// command could fire on.
    fn no_wait() -> Params {
        Params {
            wait_bins: 0,
            ..Params::default()
        }
    }

    /// Feeds the bins in, returning the numbers of those that fired.
    fn fired_on(filter: &mut Filter, bins: impl IntoIterator<Item = Bin>) -> Vec<u64> {
        bins.into_iter()
            .filter_map(|bin| filter.push(bin))
            .map(|fired| fired.bin)
            .collect()
    }

    fn repeat(bin: Bin, times: usize) -> impl Iterator<Item = Bin> {
        core::iter::repeat_n(bin, times)
    }

    #[test]
    fn the_classes_are_in_the_argus_decoders_order() {
        assert_eq!(Intent::from_class(0), Some(Intent::Right));
        assert_eq!(Intent::from_class(1), Some(Intent::Up));
        assert_eq!(Intent::from_class(2), Some(Intent::Left));
        assert_eq!(Intent::from_class(3), Some(Intent::Down));
        assert_eq!(Intent::from_class(4), None);
        for intent in Intent::ALL {
            assert_eq!(Intent::from_class(intent.class()), Some(intent));
        }
    }

    #[test]
    fn each_intent_stands_for_one_step_command() {
        assert_eq!(Intent::Up.command(), "real-up");
        assert_eq!(Intent::Down.command(), "real-down");
        assert_eq!(Intent::Right.command(), "reactive-up");
        assert_eq!(Intent::Left.command(), "reactive-down");
    }

    #[test]
    fn the_defaults_are_15_of_20_bins_at_0_5_a_5_s_wait_and_3_missed_bins() {
        let params = Params::default();
        assert_eq!(params.agree_bins, 15);
        assert_eq!(params.window_bins, 20);
        assert_eq!(params.threshold, 0.5);
        assert_eq!(params.wait_bins, 100);
        assert_eq!(params.stale_bins, 3);
        assert!(Filter::new(params, Priors::EQUAL).is_ok());
    }

    #[test]
    fn a_class_most_probable_in_15_of_20_bins_fires() {
        let mut filter = new_filter(Params::default());
        for bin in repeat(frame(Intent::Left, 0.7), 5).chain(repeat(frame(Intent::Up, 0.7), 14)) {
            assert_eq!(filter.push(bin), None);
        }
        let fired = filter.push(frame(Intent::Up, 0.7)).unwrap();
        assert_eq!(fired.intent, Intent::Up);
        assert_eq!(fired.bin, 19);
        assert_eq!(fired.votes, 15);
        // 15 bins at 0.7 and 5 at 0.1, over 20.
        assert!(
            (fired.confidence - 0.55).abs() < 1e-12,
            "{}",
            fired.confidence
        );
    }

    #[test]
    fn a_mean_exactly_at_the_threshold_clears_it() {
        let mut filter = new_filter(no_wait());
        // Exact in binary: 20 bins at 0.5 average to 0.5.
        let bin = Bin::Frame([0.5, 0.25, 0.25, 0.0]);
        assert_eq!(fired_on(&mut filter, repeat(bin, 19)), []);
        let fired = filter.push(bin).unwrap();
        assert_eq!(fired.intent, Intent::Right);
        assert_eq!(fired.confidence, 0.5);
    }

    #[test]
    fn a_frame_its_priors_scale_past_f64s_range_counts_as_missed() {
        // Only the ratios matter, so a prior this small is allowed, and
        // 0.97 divided by it is past f64's range.
        let priors = Priors::new([1e-310, 1.0, 1.0, 1.0]).unwrap();
        let mut filter = Filter::new(no_wait(), priors).unwrap();
        let up = Bin::Frame([0.0, 0.9, 0.05, 0.05]);
        let past_range = Bin::Frame([0.97, 0.01, 0.01, 0.01]);
        // Three of them in a row clear the window like any missed bins, so
        // nothing fires until 20 more have filled it.
        let bins = repeat(up, 17)
            .chain(repeat(past_range, 3))
            .chain(repeat(up, 20));
        assert_eq!(fired_on(&mut filter, bins), [39]);
    }

    #[test]
    fn fourteen_of_20_bins_is_not_enough() {
        let mut filter = new_filter(no_wait());
        let bins = repeat(frame(Intent::Left, 0.9), 6).chain(repeat(frame(Intent::Up, 0.9), 14));
        assert_eq!(fired_on(&mut filter, bins), []);
        // One more, and the oldest Left bin leaves the window: 15 of 20.
        assert_eq!(fired_on(&mut filter, [frame(Intent::Up, 0.9)]), [20]);
    }

    #[test]
    fn nothing_fires_before_the_window_is_full() {
        let mut filter = new_filter(no_wait());
        assert_eq!(
            fired_on(&mut filter, repeat(frame(Intent::Down, 0.99), 19)),
            []
        );
        assert_eq!(fired_on(&mut filter, [frame(Intent::Down, 0.99)]), [19]);
    }

    #[test]
    fn agreement_without_enough_confidence_fires_nothing() {
        // Up is the most probable in every bin, at 0.4 against 0.2 each.
        let bins = || repeat(frame(Intent::Up, 0.4), 100);
        assert_eq!(fired_on(&mut new_filter(no_wait()), bins()), []);
        let lower = Params {
            threshold: 0.35,
            ..no_wait()
        };
        assert_eq!(fired_on(&mut new_filter(lower), bins()).first(), Some(&19));
    }

    #[test]
    fn the_priors_are_divided_out_before_both_rules() {
        // Up is the most probable as given, but the decoder saw it six times
        // as often as Right or Left. Divided by the priors, Right and Left
        // tie and Up comes last but one: no bin votes for anything.
        let common_up = Priors::new([0.1, 0.6, 0.1, 0.2]).unwrap();
        let bin = Bin::Frame([0.15, 0.55, 0.15, 0.15]);
        let mut filter = Filter::new(no_wait(), common_up).unwrap();
        assert_eq!(fired_on(&mut filter, repeat(bin, 100)), []);
        // With equal priors the same bins fire Up, at 0.55.
        let mut equal = Filter::new(no_wait(), Priors::EQUAL).unwrap();
        let fired = repeat(bin, 20).filter_map(|bin| equal.push(bin)).next();
        assert_eq!(fired.map(|fired| fired.intent), Some(Intent::Up));

        // A rare class comes out ahead: 0.3 / 0.1 against 0.4 / 0.4, which
        // is 3 against 1, and 3 / 5.2 of the total.
        let rare_right = Priors::new([0.1, 0.4, 0.25, 0.25]).unwrap();
        let mut filter = Filter::new(no_wait(), rare_right).unwrap();
        let fired = repeat(Bin::Frame([0.3, 0.4, 0.15, 0.15]), 20)
            .filter_map(|bin| filter.push(bin))
            .next()
            .unwrap();
        assert_eq!(fired.intent, Intent::Right);
        assert!((fired.confidence - 3.0 / 5.2).abs() < 1e-12);
    }

    #[test]
    fn a_command_waits_out_the_waiting_period() {
        let mut filter = new_filter(Params::default());
        assert_eq!(
            fired_on(&mut filter, repeat(frame(Intent::Right, 0.9), 300)),
            [19, 119, 219]
        );
    }

    #[test]
    fn missed_bins_count_toward_the_waiting_period() {
        let mut filter = new_filter(Params::default());
        let bins = repeat(frame(Intent::Up, 0.9), 110)
            .chain(repeat(Bin::Missed, 2))
            .chain(repeat(frame(Intent::Up, 0.9), 20));
        // Counted by position in the stream, not by the numbers the filter
        // reports, which would move along with a counter that skipped them.
        let positions: Vec<usize> = bins
            .enumerate()
            .filter_map(|(position, bin)| {
                let fired = filter.push(bin)?;
                assert_eq!(fired.bin, position as u64);
                Some(position)
            })
            .collect();
        assert_eq!(positions, [19, 119]);
    }

    #[test]
    fn two_missed_bins_in_a_row_keep_the_window_but_add_nothing() {
        // 18 votes of 20, at 0.9 each: a mean of 0.81.
        let mut filter = new_filter(no_wait());
        let bins = repeat(frame(Intent::Up, 0.9), 18).chain(repeat(Bin::Missed, 2));
        assert_eq!(fired_on(&mut filter, bins), [19]);
        // At 0.55 the mean is 18 * 0.55 / 20, which is 0.495: the missed
        // bins count as nothing, not as more of the same.
        let mut filter = new_filter(no_wait());
        let bins = repeat(frame(Intent::Up, 0.55), 18).chain(repeat(Bin::Missed, 2));
        assert_eq!(fired_on(&mut filter, bins), []);
    }

    #[test]
    fn three_missed_bins_in_a_row_clear_the_window() {
        let mut filter = new_filter(no_wait());
        let bins = repeat(frame(Intent::Up, 0.9), 20)
            .chain(repeat(Bin::Missed, 3))
            .chain(repeat(frame(Intent::Up, 0.9), 20));
        // 19, then 20 and 21 with one and two missed in the window. The third
        // clears it at 22, and it's full again at 42.
        assert_eq!(fired_on(&mut filter, bins), [19, 20, 21, 42]);
    }

    #[test]
    fn missed_bins_that_arent_in_a_row_dont_clear_the_window() {
        let mut filter = new_filter(no_wait());
        let mut bins = Vec::new();
        for _ in 0..4 {
            bins.extend(repeat(Bin::Missed, 2));
            bins.extend(repeat(frame(Intent::Up, 0.95), 8));
        }
        // The window first fills at 19, with 4 missed and 16 votes.
        assert_eq!(fired_on(&mut filter, bins).first(), Some(&19));
    }

    /// Frames that would vote for Up, if they were taken.
    fn bad_frames() -> [[f64; CLASSES]; 7] {
        [
            [f64::NAN, 0.9, 0.05, 0.05],
            [0.0, f64::INFINITY, 0.0, 0.0],
            [-0.1, 0.9, 0.1, 0.1],
            [0.05, 0.95, 0.05, 0.05],
            [0.0, 0.85, 0.0, 0.0],
            [0.0; CLASSES],
            [0.0, f64::NAN, 0.0, 0.0],
        ]
    }

    #[test]
    fn bad_frames_never_fire() {
        for bad in bad_frames() {
            let mut filter = new_filter(no_wait());
            assert_eq!(
                fired_on(&mut filter, repeat(Bin::Frame(bad), 100)),
                [],
                "{bad:?}"
            );
        }
    }

    #[test]
    fn bad_frames_count_as_missed_ones() {
        for bad in bad_frames() {
            // Three in a row clear the window, like missed frames.
            let mut filter = new_filter(no_wait());
            let bins = repeat(frame(Intent::Up, 0.9), 17)
                .chain(repeat(Bin::Frame(bad), 3))
                .chain(repeat(frame(Intent::Up, 0.9), 20));
            assert_eq!(fired_on(&mut filter, bins), [39], "{bad:?}");
            // Two keep it, and add nothing: 18 votes, a mean of 0.495.
            let mut filter = new_filter(no_wait());
            let bins = repeat(frame(Intent::Up, 0.55), 18).chain(repeat(Bin::Frame(bad), 2));
            assert_eq!(fired_on(&mut filter, bins), [], "{bad:?}");
        }
    }

    #[test]
    fn a_frame_may_sum_to_within_the_tolerance_of_1() {
        let within = Bin::Frame([0.004, 0.9, 0.05, 0.05]);
        assert_eq!(
            fired_on(&mut new_filter(no_wait()), repeat(within, 20)),
            [19]
        );
        let beyond = Bin::Frame([0.02, 0.9, 0.05, 0.05]);
        assert_eq!(fired_on(&mut new_filter(no_wait()), repeat(beyond, 20)), []);
        let under = Bin::Frame([0.0, 0.88, 0.05, 0.05]);
        assert_eq!(fired_on(&mut new_filter(no_wait()), repeat(under, 20)), []);
    }

    #[test]
    fn a_tie_for_most_probable_is_no_vote() {
        let params = Params {
            threshold: 0.4,
            ..no_wait()
        };
        let tie = Bin::Frame([0.45, 0.45, 0.05, 0.05]);
        assert_eq!(fired_on(&mut new_filter(params), repeat(tie, 100)), []);
    }

    #[test]
    fn parameters_that_dont_make_sense_are_refused() {
        let refused = |params: Params| Filter::new(params, Priors::EQUAL).unwrap_err();
        let base = Params::default();
        assert_eq!(
            refused(Params {
                window_bins: 0,
                agree_bins: 0,
                ..base
            }),
            Invalid::Window { window_bins: 0 }
        );
        assert_eq!(
            refused(Params {
                window_bins: 65,
                agree_bins: 40,
                ..base
            }),
            Invalid::Window { window_bins: 65 }
        );
        assert!(
            Filter::new(
                Params {
                    window_bins: 64,
                    agree_bins: 33,
                    ..base
                },
                Priors::EQUAL
            )
            .is_ok()
        );
        let agreement = |agree_bins, window_bins| Invalid::Agreement {
            agree_bins,
            window_bins,
        };
        for (agree_bins, window_bins) in [(21, 20), (10, 20), (0, 1), (1, 2)] {
            assert_eq!(
                refused(Params {
                    agree_bins,
                    window_bins,
                    ..base
                }),
                agreement(agree_bins, window_bins)
            );
        }
        for (agree_bins, window_bins) in [(11, 20), (20, 20), (1, 1), (2, 3)] {
            let params = Params {
                agree_bins,
                window_bins,
                ..base
            };
            assert!(Filter::new(params, Priors::EQUAL).is_ok(), "{params:?}");
        }
        for threshold in [-0.01, 1.01, f64::NAN] {
            assert_eq!(
                refused(Params { threshold, ..base }),
                Invalid::Threshold,
                "{threshold}"
            );
        }
        assert_eq!(
            refused(Params {
                stale_bins: 0,
                ..base
            }),
            Invalid::Stale
        );
        for sum_tolerance in [-0.01, 1.0, f64::NAN] {
            assert_eq!(
                refused(Params {
                    sum_tolerance,
                    ..base
                }),
                Invalid::Tolerance
            );
        }
    }

    #[test]
    fn priors_must_be_finite_and_above_0() {
        assert!(Priors::new([0.1, 0.2, 0.3, 0.4]).is_ok());
        assert!(
            Priors::new([1.0, 5.0, 3.0, 2.0]).is_ok(),
            "only the ratios matter"
        );
        for (class, bad) in [(0, 0.0), (1, -0.1), (2, f64::NAN), (3, f64::INFINITY)] {
            let mut priors = [0.25; CLASSES];
            priors[class] = bad;
            assert_eq!(Priors::new(priors), Err(Invalid::Prior { class }));
        }
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(
            Invalid::Agreement {
                agree_bins: 10,
                window_bins: 20
            }
            .to_string(),
            "agreement in 10 of 20 bins must be more than half the window and no more than all of it"
        );
        assert_eq!(
            Invalid::Window { window_bins: 65 }.to_string(),
            "a window of 65 bins is outside 1 to 64"
        );
        assert_eq!(
            Invalid::Prior { class: 2 }.to_string(),
            "the prior for class 2 must be above 0"
        );
    }
}
