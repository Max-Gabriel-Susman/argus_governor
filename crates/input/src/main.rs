//! governor_input: the decoder input's adapter, as a program. It reads the
//! decoder's probabilities on stdin and sends the commands the filter fires
//! to the host's command port, or with --offline only prints them. The
//! format and the rest are in the library's docs.
//!
//!     front_end | governor_input --to 127.0.0.1:7422
//!     governor_input --offline < probabilities.txt

use std::io::{self, BufWriter};
use std::process::ExitCode;

use governor_input::{Mode, Stop, port, run};
use governor_intent::Params;

const USAGE: &str = "usage: governor_input (--to ADDRESS | --offline) [--agree K] [--window N]
                      [--threshold P] [--wait BINS] [--stale BINS] [--tolerance T]
  Reads the decoder's output on stdin, one line per bin: first the priors,
  once, then each bin's four class probabilities, or a missed frame:
    priors 0.172 0.369 0.304 0.156
    frame 0.0712 0.8013 0.0921 0.0354
    missed
  A line that's neither counts as a missed bin. Each command the filter fires
  is printed as `bin 19 real-up votes 15 confidence 0.55`.
  --to         the host's command port, a loopback address such as
               127.0.0.1:7422: each command is sent there, and the host's
               reply goes to stderr
  --offline    send nothing, only print the commands
  --agree      k: the bins of the window one class must win (default 15)
  --window     n: the window, in bins (default 20)
  --threshold  the winner's mean equal-prior probability must reach this
               (default 0.5)
  --wait       the bins after a command before the next one (default 100)
  --stale      this many missed bins in a row clear the window (default 3)
  --tolerance  how far from 1 a frame's probabilities may sum (default 0.01)";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Invocation {
    Help,
    Run { mode: Mode, params: Params },
}

fn main() -> ExitCode {
    let (mode, params) = match parse(std::env::args().skip(1)) {
        Ok(Invocation::Run { mode, params }) => (mode, params),
        Ok(Invocation::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("governor_input: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let stdin = io::stdin().lock();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut log = io::stderr().lock();
    match run(stdin, params, mode, &mut out, &mut log) {
        Ok(summary) => {
            eprintln!("governor_input: {summary}");
            ExitCode::SUCCESS
        }
        Err(Stop::Io(e)) => {
            eprintln!("governor_input: {e}");
            ExitCode::FAILURE
        }
        Err(stop) => {
            eprintln!("governor_input: {stop}");
            ExitCode::from(2)
        }
    }
}

/// What the arguments ask for.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut mode = None;
    let mut params = Params::default();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        let chosen = match flag.as_str() {
            "--to" => Some(Mode::Live(
                port::loopback(&value()?).map_err(|e| format!("--to: {e}"))?,
            )),
            "--offline" => Some(Mode::Offline),
            "--agree" => {
                params.agree_bins = number(&flag, value()?)?;
                None
            }
            "--window" => {
                params.window_bins = number(&flag, value()?)?;
                None
            }
            "--threshold" => {
                params.threshold = number(&flag, value()?)?;
                None
            }
            "--wait" => {
                params.wait_bins = number(&flag, value()?)?;
                None
            }
            "--stale" => {
                params.stale_bins = number(&flag, value()?)?;
                None
            }
            "--tolerance" => {
                params.sum_tolerance = number(&flag, value()?)?;
                None
            }
            "--help" | "-h" => return Ok(Invocation::Help),
            _ => return Err(format!("unknown argument {flag}")),
        };
        if let Some(chosen) = chosen {
            if mode.is_some() {
                return Err("give one of --to and --offline, once".into());
            }
            mode = Some(chosen);
        }
    }
    let mode = mode.ok_or("--to ADDRESS, the host's command port, or --offline")?;
    params.check().map_err(|e| e.to_string())?;
    Ok(Invocation::Run { mode, params })
}

/// A flag's value as a number.
fn number<T: std::str::FromStr>(flag: &str, text: String) -> Result<T, String> {
    text.parse()
        .map_err(|_| format!("{flag}: {text:?} isn't a number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Invocation, String> {
        parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn offline_or_live_must_be_chosen_once() {
        assert_eq!(
            parse_args(&["--offline"]),
            Ok(Invocation::Run {
                mode: Mode::Offline,
                params: Params::default()
            })
        );
        assert_eq!(
            parse_args(&["--to", "127.0.0.1:7422"]),
            Ok(Invocation::Run {
                mode: Mode::Live("127.0.0.1:7422".parse().unwrap()),
                params: Params::default()
            })
        );
        assert!(parse_args(&[]).is_err(), "neither");
        assert!(parse_args(&["--offline", "--to", "127.0.0.1:7422"]).is_err());
        assert!(parse_args(&["--offline", "--offline"]).is_err());
        assert!(parse_args(&["--to"]).is_err(), "no address");
    }

    #[test]
    fn commands_only_go_to_a_loopback_address() {
        assert!(parse_args(&["--to", "192.168.1.20:7422"]).is_err());
        assert!(parse_args(&["--to", "localhost:7422"]).is_err());
        assert!(parse_args(&["--to", "[::1]:7422"]).is_ok());
    }

    #[test]
    fn each_filter_parameter_can_be_set() {
        let Ok(Invocation::Run { params, .. }) = parse_args(&[
            "--offline",
            "--agree",
            "8",
            "--window",
            "10",
            "--threshold",
            "0.4",
            "--wait",
            "40",
            "--stale",
            "5",
            "--tolerance",
            "0.02",
        ]) else {
            panic!("not a run");
        };
        assert_eq!(
            params,
            Params {
                agree_bins: 8,
                window_bins: 10,
                threshold: 0.4,
                wait_bins: 40,
                stale_bins: 5,
                sum_tolerance: 0.02,
            }
        );
    }

    #[test]
    fn parameters_that_dont_make_sense_are_refused() {
        assert_eq!(
            parse_args(&["--offline", "--agree", "10"]),
            Err(
                "agreement in 10 of 20 bins must be more than half the window and no more \
                 than all of it"
                    .into()
            )
        );
        assert!(parse_args(&["--offline", "--threshold", "1.5"]).is_err());
        assert!(parse_args(&["--offline", "--wait", "-1"]).is_err());
        assert_eq!(
            parse_args(&["--offline", "--window", "twenty"]),
            Err("--window: \"twenty\" isn't a number".into())
        );
        assert!(parse_args(&["--offline", "--stale"]).is_err(), "no value");
        assert!(parse_args(&["--offline", "--colour"]).is_err());
    }

    #[test]
    fn help_is_there_whatever_else_is_given() {
        assert_eq!(parse_args(&["--help"]), Ok(Invocation::Help));
        assert_eq!(parse_args(&["--offline", "-h"]), Ok(Invocation::Help));
    }
}
