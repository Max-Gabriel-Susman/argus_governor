//! Property tests for the adapter, run offline. proptest generates random
//! parameters, priors and inputs: frame lines leaning toward one class
//! (some with numbers the filter refuses, such as NaN or a negative),
//! `missed` lines, and bad lines, many of them frames spoiled so they would
//! vote if they were taken. Then:
//!
//! 1. Every line after the priors is one bin, a bad line counting as a
//!    missed one, and the adapter prints exactly what the filter fires on
//!    those bins, line for line: the same bins, commands, votes and
//!    confidence, to the bit.
//! 2. Input with no frame line in it never fires a command, however its
//!    bad lines lean.
//!
//! When a property fails, proptest shrinks the input to a short one that
//! still fails, prints it, and saves its seed next to this file, in
//! `properties.proptest-regressions`. Commit that file: proptest runs the
//! saved cases first, every time.

use governor_input::{Mode, Summary, fired_line, line, run};
use governor_intent::{Bin, CLASSES, Filter, Params, Priors};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

/// Random inputs per property.
const CASES: u32 = 1_000;

/// One line of the input after the priors, and the bin it stands for.
#[derive(Clone, Debug)]
enum Line {
    /// A frame line with these probabilities, written out in full.
    Frame([f64; CLASSES]),
    Missed,
    /// A line that isn't a frame or `missed`.
    Bad(String),
}

impl Line {
    fn text(&self) -> String {
        match self {
            Self::Frame([a, b, c, d]) => format!("frame {a} {b} {c} {d}"),
            Self::Missed => "missed".into(),
            Self::Bad(text) => text.clone(),
        }
    }

    /// The bin the adapter should hand the filter for the line.
    fn bin(&self) -> Bin {
        match self {
            Self::Frame(p) => Bin::Frame(*p),
            Self::Missed | Self::Bad(_) => Bin::Missed,
        }
    }
}

/// Probabilities leaning `lean` of the way toward `class`, the rest spread
/// by the noise.
fn leaning(class: usize, lean: f64, noise: [f64; CLASSES]) -> [f64; CLASSES] {
    let mut p = [0.0; CLASSES];
    for (i, share) in p.iter_mut().enumerate() {
        *share = (1.0 - lean) * noise[i] + if i == class { lean } else { 0.0 };
    }
    let sum: f64 = p.iter().sum();
    if sum > 0.0 {
        p.iter_mut().for_each(|share| *share /= sum);
    }
    p
}

/// A frame line spoiled in one of a few ways, so it's a bad line that would
/// still vote for its class if the adapter took it.
fn spoiled(p: [f64; CLASSES], how: u8) -> String {
    let [a, b, c, d] = p;
    match how % 7 {
        0 => format!("frame {a} {b} {c}"),
        1 => format!("frame {a} {b} {c} {d} {d}"),
        2 => format!("frame {a} {b} {c} {d}x"),
        3 => format!("Frame {a} {b} {c} {d}"),
        4 => format!("{a} {b} {c} {d}"),
        5 => format!("frame {a},{b} {c} {d}"),
        _ => format!("priors {a} {b} {c} {d}"),
    }
}

/// Lines of text that aren't bin lines: anything printable, without a
/// newline, that the parser refuses.
fn junk() -> impl Strategy<Value = String> {
    "[ -~\t]{0,60}".prop_filter("a valid bin line", |text| line::bin(text).is_err())
}

/// A stretch of input: frames leaning toward one class, in which some
/// lines are missed or bad.
fn stretch(frames: bool) -> impl Strategy<Value = Vec<Line>> {
    (
        0..CLASSES,
        0.0..1.0f64,
        prop::collection::vec(
            (
                prop::array::uniform4(0.0..1.0f64),
                0.0..1.0f64,
                any::<u8>(),
                // Made only for the lines that are junk, since it's slow.
                prop::option::weighted(0.05, junk()),
            ),
            1..60,
        ),
    )
        .prop_map(move |(class, lean, bins)| {
            bins.into_iter()
                .map(|(noise, kind, how, junk)| {
                    let mut p = leaning(class, lean, noise);
                    let other = (class + 1) % CLASSES;
                    if let Some(junk) = junk {
                        return Line::Bad(junk);
                    }
                    match kind {
                        x if x < 0.05 => Line::Missed,
                        x if x < 0.20 => Line::Bad(spoiled(p, how)),
                        _ if !frames => Line::Missed,
                        // Numbers that parse, which the filter refuses.
                        x if x < 0.27 => {
                            p[other] = f64::NAN;
                            Line::Frame(p)
                        }
                        x if x < 0.29 => {
                            p[other] = -p[other] - 0.01;
                            Line::Frame(p)
                        }
                        _ => Line::Frame(p),
                    }
                })
                .collect()
        })
}

fn lines(frames: bool) -> impl Strategy<Value = Vec<Line>> {
    prop::collection::vec(stretch(frames), 1..12).prop_map(|s| s.concat())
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

/// The whole input: the priors line, then a line per bin.
fn input(priors: &Priors, lines: &[Line]) -> String {
    let [a, b, c, d] = priors.get();
    let mut text = format!("priors {a} {b} {c} {d}\n");
    for line in lines {
        text.push_str(&line.text());
        text.push('\n');
    }
    text
}

/// Runs the adapter offline, returning its summary, stdout and stderr.
fn adapter(params: Params, priors: &Priors, lines: &[Line]) -> (Summary, String, String) {
    let (mut out, mut log) = (Vec::new(), Vec::new());
    let text = input(priors, lines);
    let summary = run(text.as_bytes(), params, Mode::Offline, &mut out, &mut log).unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (summary, text(out), text(log))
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
    fn the_adapter_prints_what_the_filter_fires_one_bin_a_line(
        params in params(),
        priors in priors(),
        lines in lines(true),
    ) {
        let (summary, out, log) = adapter(params, &priors, &lines);

        let mut filter = Filter::new(params, priors).unwrap();
        let expected: String = lines
            .iter()
            .filter_map(|line| filter.push(line.bin()))
            .map(|fired| fired_line(&fired) + "\n")
            .collect();
        prop_assert_eq!(&out, &expected);

        let count = |f: fn(&Line) -> bool| lines.iter().filter(|l| f(l)).count() as u64;
        prop_assert_eq!(summary.bins, lines.len() as u64);
        prop_assert_eq!(summary.frames, count(|l| matches!(l, Line::Frame(_))));
        prop_assert_eq!(summary.missed, count(|l| matches!(l, Line::Missed)));
        prop_assert_eq!(summary.bad, count(|l| matches!(l, Line::Bad(_))));
        prop_assert_eq!(summary.commands, expected.lines().count() as u64);
        prop_assert_eq!(summary.unsent, 0);
        // Each bad line reported once, by its line number.
        let reported: Vec<usize> = log
            .lines()
            .map(|l| l["governor_input: line ".len()..].split(':').next().unwrap().parse().unwrap())
            .collect();
        let bad: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l, Line::Bad(_)))
            .map(|(i, _)| i + 2)
            .collect();
        prop_assert_eq!(reported, bad);
    }

    #[test]
    fn input_without_a_frame_line_never_fires(
        params in params(),
        priors in priors(),
        lines in lines(false),
    ) {
        prop_assume!(!lines.iter().any(|l| matches!(l, Line::Frame(_))));
        let (summary, out, _) = adapter(params, &priors, &lines);
        prop_assert_eq!(out, "");
        prop_assert_eq!(summary.commands, 0);
        prop_assert_eq!(summary.frames, 0);
    }
}
