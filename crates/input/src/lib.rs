//! governor_input: the decoder input's adapter. It reads the decoder's
//! output on stdin, one line per bin, runs `governor_intent`'s filter on it,
//! and sends each command the filter fires to the primary host's command
//! port, or, offline, only prints it.
//!
//! The line format is in [`line`]: the priors once, first, then one line per
//! bin, `frame` and the four probabilities or `missed`. Every line after the
//! priors is one bin, so the filter's bin numbers are the line numbers less
//! two (counting lines from 1). A line that isn't a frame or `missed` is
//! reported and counts as a missed bin, so bad input never fires a command,
//! and three in a row make the input stale like three missed frames.
//!
//! Each command fired is printed on stdout as one line,
//! `bin 19 real-up votes 15 confidence 0.55`, in both modes: the confidence
//! is written so it reads back to the same number. Live, the command then
//! goes to the host, and the host's reply, or why it couldn't be sent, goes
//! on stderr. A command that can't be sent is dropped, never kept for later.

pub mod line;
pub mod port;

use std::fmt;
use std::io::{self, BufRead, Write};
use std::net::SocketAddr;

use governor_intent::{Filter, Fired, Params};

use crate::line::Read;

/// Where the commands go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nowhere: they're only printed. For the sweep, which runs this code
    /// over recorded probabilities.
    Offline,
    /// To the host's command port at this loopback address.
    Live(SocketAddr),
}

/// What a run read and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Every line after the priors, each one bin.
    pub bins: u64,
    /// Frame lines, valid or not as probabilities.
    pub frames: u64,
    /// `missed` lines.
    pub missed: u64,
    /// Lines that weren't a frame or `missed`, counted as missed bins.
    pub bad: u64,
    /// Commands the filter fired.
    pub commands: u64,
    /// Commands fired live that couldn't be sent.
    pub unsent: u64,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            bins,
            frames,
            missed,
            bad,
            commands,
            unsent,
        } = self;
        write!(
            f,
            "{bins} bins ({frames} frames, {missed} missed, {bad} bad lines), {commands} commands"
        )?;
        if *unsent > 0 {
            write!(f, ", {unsent} not sent")?;
        }
        Ok(())
    }
}

/// Why a run stopped before the end of its input.
#[derive(Debug)]
pub enum Stop {
    /// The input ended before the priors line.
    NoPriors,
    /// The first line isn't the priors.
    Priors(line::Bad),
    /// The filter's parameters don't make sense.
    Params(governor_intent::Invalid),
    /// Reading the input, or writing the output, failed.
    Io(io::Error),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPriors => f.write_str("the input ended before the priors line"),
            Self::Priors(bad) => write!(f, "line 1 must be the priors: {bad}"),
            Self::Params(invalid) => write!(f, "{invalid}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Reads the priors and then one bin per line from `input` to its end,
/// runs the filter over them, and prints each command fired on `out`.
/// Live, each command goes to the host too. Bad lines, replies and failed
/// sends are reported on `log`.
pub fn run<R, O, L>(
    mut input: R,
    params: Params,
    mode: Mode,
    out: &mut O,
    log: &mut L,
) -> Result<Summary, Stop>
where
    R: BufRead,
    O: Write,
    L: Write,
{
    params.check().map_err(Stop::Params)?;
    let first = match line::next(&mut input)? {
        None => return Err(Stop::NoPriors),
        Some(Read::TooLong) => return Err(Stop::Priors(line::Bad::TooLong)),
        Some(Read::Line(text)) => text,
    };
    let priors = line::priors(&first).map_err(Stop::Priors)?;
    let mut filter = Filter::new(params, priors).map_err(Stop::Params)?;
    let mut summary = Summary::default();
    // Line 1 was the priors.
    let mut number: u64 = 1;
    while let Some(read) = line::next(&mut input)? {
        number += 1;
        summary.bins += 1;
        let parsed = match read {
            Read::Line(text) => line::bin(&text),
            Read::TooLong => Err(line::Bad::TooLong),
        };
        let bin = match parsed {
            Ok(bin) => {
                match bin {
                    governor_intent::Bin::Frame(_) => summary.frames += 1,
                    governor_intent::Bin::Missed => summary.missed += 1,
                }
                bin
            }
            Err(bad) => {
                summary.bad += 1;
                writeln!(
                    log,
                    "governor_input: line {number}: {bad}; counted as missed"
                )?;
                governor_intent::Bin::Missed
            }
        };
        let Some(fired) = filter.push(bin) else {
            continue;
        };
        summary.commands += 1;
        writeln!(out, "{}", fired_line(&fired))?;
        out.flush()?;
        if let Mode::Live(to) = mode {
            let command = fired.intent.command();
            match port::send(to, command) {
                Ok(reply) => {
                    writeln!(log, "governor_input: bin {}: {command}: {reply}", fired.bin)?
                }
                Err(e) => {
                    summary.unsent += 1;
                    writeln!(
                        log,
                        "governor_input: bin {}: {command} not sent to {to}: {e}",
                        fired.bin
                    )?;
                }
            }
        }
    }
    Ok(summary)
}

/// A command's line on stdout.
pub fn fired_line(fired: &Fired) -> String {
    format!(
        "bin {} {} votes {} confidence {}",
        fired.bin,
        fired.intent.command(),
        fired.votes,
        fired.confidence
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use governor_intent::Intent;
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// The defaults with no waiting period.
    fn no_wait() -> Params {
        Params {
            wait_bins: 0,
            ..Params::default()
        }
    }

    /// `count` frame lines with `p` on `intent` and the rest shared evenly.
    fn frames(intent: Intent, p: f64, count: usize) -> String {
        let mut probabilities = [(1.0 - p) / 3.0; 4];
        probabilities[intent.class()] = p;
        let [a, b, c, d] = probabilities;
        format!("frame {a} {b} {c} {d}\n").repeat(count)
    }

    const EQUAL: &str = "priors 0.25 0.25 0.25 0.25\n";

    /// Runs offline, returning the summary, stdout and stderr.
    fn offline(input: &str, params: Params) -> (Result<Summary, Stop>, String, String) {
        let (mut out, mut log) = (Vec::new(), Vec::new());
        let result = run(input.as_bytes(), params, Mode::Offline, &mut out, &mut log);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (result, text(out), text(log))
    }

    #[test]
    fn offline_each_command_is_printed_with_its_bin() {
        let input = format!(
            "{EQUAL}{}{}",
            frames(Intent::Up, 0.7, 20),
            frames(Intent::Left, 0.9, 20)
        );
        let (summary, out, log) = offline(&input, no_wait());
        let lines: Vec<&str> = out.lines().collect();
        // 20 bins at 0.7, give or take the rounding of their sum.
        let first = lines[0].strip_prefix("bin 19 real-up votes 20 confidence ");
        let confidence: f64 = first.unwrap().parse().unwrap();
        assert!((confidence - 0.7).abs() < 1e-12, "{confidence}");
        // Up keeps 15 votes of 20 through bin 24, and Left has them from
        // bin 34, when its fifteenth bin comes in.
        let fired: Vec<(u64, &str, usize)> = lines
            .iter()
            .map(|line| {
                let words: Vec<&str> = line.split(' ').collect();
                assert_eq!(
                    (words[0], words[3], words[5]),
                    ("bin", "votes", "confidence")
                );
                let confidence: f64 = words[6].parse().unwrap();
                assert!((0.5..=1.0).contains(&confidence), "{line}");
                (
                    words[1].parse().unwrap(),
                    words[2],
                    words[4].parse().unwrap(),
                )
            })
            .collect();
        let mut expected = Vec::new();
        for (bin, votes) in (19..=24).zip((15..=20).rev()) {
            expected.push((bin, "real-up", votes));
        }
        for (bin, votes) in (34..=39).zip(15..=20) {
            expected.push((bin, "reactive-down", votes));
        }
        assert_eq!(fired, expected);
        assert_eq!(log, "");
        let summary = summary.unwrap();
        assert_eq!(
            (summary.bins, summary.frames, summary.commands),
            (40, 40, 12)
        );
    }

    #[test]
    fn offline_runs_the_filter_with_its_parameters() {
        let input = format!("{EQUAL}{}", frames(Intent::Right, 0.9, 200));
        let (summary, out, _) = offline(&input, Params::default());
        let bins: Vec<&str> = out
            .lines()
            .map(|line| line.split(' ').nth(1).unwrap())
            .collect();
        assert_eq!(bins, ["19", "79", "139", "199"], "the waiting period");
        assert!(out.lines().all(|line| line.contains(" reactive-up ")));
        assert_eq!(summary.unwrap().commands, 4);
    }

    #[test]
    fn the_priors_from_line_1_are_divided_out() {
        // As in the filter's own test: with Up six times as common, these
        // bins vote for nothing; with equal priors they fire Up.
        let bins = "frame 0.15 0.55 0.15 0.15\n".repeat(40);
        let common_up = format!("priors 0.1 0.6 0.1 0.2\n{bins}");
        assert_eq!(offline(&common_up, no_wait()).1, "");
        let equal = format!("{EQUAL}{bins}");
        assert!(offline(&equal, no_wait()).1.starts_with("bin 19 real-up "));
    }

    #[test]
    fn every_line_after_the_priors_is_one_bin() {
        // Two missed bins and one bad line among the frames: the window is
        // full at bin 19 all the same, and three of its bins add nothing.
        let input = format!(
            "{EQUAL}missed\n{}missed\nnot a frame\n{}",
            frames(Intent::Down, 0.95, 8),
            frames(Intent::Down, 0.95, 9)
        );
        let (summary, out, log) = offline(&input, no_wait());
        assert!(out.starts_with("bin 19 real-down votes 17 "), "{out}");
        assert_eq!(
            log,
            "governor_input: line 12: \"not\" isn't priors, frame or missed; counted as missed\n"
        );
        let summary = summary.unwrap();
        assert_eq!(
            (summary.bins, summary.frames, summary.missed, summary.bad),
            (20, 17, 2, 1)
        );
    }

    #[test]
    fn three_bad_lines_in_a_row_make_the_input_stale() {
        let input = format!(
            "{EQUAL}{}frame 0.1\nframe x 0 0 0\n\n{}",
            frames(Intent::Up, 0.9, 20),
            frames(Intent::Up, 0.9, 20)
        );
        let bins: Vec<String> = offline(&input, no_wait())
            .1
            .lines()
            .map(|line| line.split(' ').nth(1).unwrap().to_owned())
            .collect();
        // As three missed frames would: 19, 20 and 21 with one and two bad
        // bins in the window, cleared at 22, and full again at 42.
        assert_eq!(bins, ["19", "20", "21", "42"]);
    }

    #[test]
    fn bad_input_never_fires_a_command() {
        let bad_lines = [
            "frame NaN 0.9 0.05 0.05",
            "frame 0 inf 0 0",
            "frame -0.1 0.9 0.1 0.1",
            "frame 0.05 0.95 0.05 0.05",
            "frame 0.9 0.05 0.05",
            "frame 0.9 0.05 0.05 0 0",
            "0.9 0.05 0.03 0.02",
            "frame 0.9 0.05 0.03 0.02x",
            "priors 0.25 0.25 0.25 0.25",
            "",
        ];
        for bad in bad_lines {
            let input = format!("{EQUAL}{}", format!("{bad}\n").repeat(100));
            let (summary, out, _) = offline(&input, no_wait());
            assert_eq!(out, "", "{bad:?}");
            assert_eq!(summary.unwrap().commands, 0, "{bad:?}");
        }
        // A line over the limit, made of a frame repeated.
        let long = "frame 0.97 0.01 0.01 0.01 ".repeat(50);
        let input = format!("{EQUAL}{}", format!("{long}\n").repeat(30));
        let (summary, out, log) = offline(&input, no_wait());
        assert_eq!(out, "");
        assert_eq!(summary.unwrap().bad, 30);
        assert!(log.contains("a line over 1024 bytes"), "{log}");
    }

    #[test]
    fn without_the_priors_first_nothing_runs() {
        for (input, why) in [
            ("", "the input ended before the priors line"),
            (
                "frame 0.25 0.25 0.25 0.25\n",
                "line 1 must be the priors: \"frame\" isn't priors, frame or missed",
            ),
            (
                "priors 0.25 0 0.25 0.5\n",
                "line 1 must be the priors: the prior for class 1 must be above 0",
            ),
            (
                "\npriors 0.25 0.25 0.25 0.25\n",
                "line 1 must be the priors: an empty line",
            ),
        ] {
            let (result, out, _) = offline(input, no_wait());
            assert_eq!(result.unwrap_err().to_string(), why);
            assert_eq!(out, "");
        }
    }

    #[test]
    fn parameters_that_dont_make_sense_are_refused_before_reading() {
        let params = Params {
            agree_bins: 10,
            ..Params::default()
        };
        let (result, _, _) = offline("", params);
        assert!(matches!(result, Err(Stop::Params(_))));
    }

    #[test]
    fn the_summary_says_what_was_read() {
        let summary = Summary {
            bins: 7451,
            frames: 7440,
            missed: 8,
            bad: 3,
            commands: 40,
            unsent: 0,
        };
        assert_eq!(
            summary.to_string(),
            "7451 bins (7440 frames, 8 missed, 3 bad lines), 40 commands"
        );
        let summary = Summary {
            unsent: 2,
            ..summary
        };
        assert!(summary.to_string().ends_with(", 40 commands, 2 not sent"));
    }

    /// A stand-in for the host's command port: answers each line on each
    /// connection with `held ...`, and hands every line it reads to the
    /// test. It stops when the test drops its listener's address.
    fn stand_in_host() -> (SocketAddr, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let command = line.trim().to_owned();
                    let reply = format!("held after {command}\n");
                    // Before the reply, so the line is there by the time the
                    // sender has its answer.
                    if lines.send(command).is_err() {
                        return;
                    }
                    (&stream).write_all(reply.as_bytes()).unwrap();
                    line.clear();
                }
            }
        });
        (address, received)
    }

    fn live(input: &str, params: Params, to: SocketAddr) -> (Summary, String, String) {
        let (mut out, mut log) = (Vec::new(), Vec::new());
        let summary = run(input.as_bytes(), params, Mode::Live(to), &mut out, &mut log).unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (summary, text(out), text(log))
    }

    #[test]
    fn live_each_command_reaches_the_host_once_in_order() {
        let (host, received) = stand_in_host();
        let params = Params {
            wait_bins: 30,
            ..Params::default()
        };
        let input = format!(
            "{EQUAL}{}{}missed\nmissed\nmissed\n{}",
            frames(Intent::Up, 0.9, 50),
            frames(Intent::Right, 0.9, 40),
            frames(Intent::Left, 0.9, 20)
        );
        let (summary, out, log) = live(&input, params, host);
        let sent: Vec<String> = received.try_iter().collect();
        assert_eq!(sent, ["real-up", "real-up", "reactive-up", "reactive-down"]);
        // The same lines on stdout as offline.
        assert_eq!(out, offline(&input, params).1);
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            [
                "governor_input: bin 19: real-up: held after real-up",
                "governor_input: bin 49: real-up: held after real-up",
                "governor_input: bin 79: reactive-up: held after reactive-up",
                "governor_input: bin 112: reactive-down: held after reactive-down",
            ]
        );
        assert_eq!((summary.commands, summary.unsent), (4, 0));
    }

    #[test]
    fn live_bad_input_sends_nothing() {
        let (host, received) = stand_in_host();
        let input = format!(
            "{EQUAL}{}",
            "frame 0.0 0.95 0.05 0.05\nframe NaN 0.9 0.1 0\nnonsense\n".repeat(100)
        );
        let (summary, out, _) = live(&input, no_wait(), host);
        assert_eq!(out, "");
        assert_eq!(summary.commands, 0);
        // A line the stand-in answers, so an empty channel below means
        // nothing was sent, not that the stand-in hadn't got to it yet.
        assert_eq!(port::send(host, "probe").unwrap(), "held after probe");
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["probe"]);
    }

    #[test]
    fn a_command_the_host_cant_take_is_dropped_and_the_run_carries_on() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap();
        drop(listener);
        let params = Params {
            wait_bins: 30,
            ..Params::default()
        };
        let input = format!("{EQUAL}{}", frames(Intent::Down, 0.9, 50));
        let (summary, out, log) = live(&input, params, closed);
        assert_eq!(out.lines().count(), 2, "both fired");
        assert_eq!((summary.commands, summary.unsent), (2, 2));
        assert!(
            log.lines()
                .all(|line| line.contains(": real-down not sent to ")),
            "{log}"
        );
    }
}
