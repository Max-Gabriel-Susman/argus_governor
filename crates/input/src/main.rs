//! governor_input: the decoder input's adapter, as a program. It reads the
//! decoder's probabilities on stdin and sends the commands the filter fires
//! to the host's command port, or with --sparkplug to a Sparkplug primary
//! host as steps of its own edge node, or with --offline only prints them.
//! The format and the rest are in the library's docs.
//!
//!     front_end | governor_input --to 127.0.0.1:7422
//!     front_end | governor_input --sparkplug --certs ~/governor-certs
//!     governor_input --offline < probabilities.txt

use std::io::{self, BufWriter};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use governor_core::lease::BootNonce;
use governor_input::sparkplug::{self, Commands, Options, Uplink};
use governor_input::{Mode, Stop, Summary, port, run, run_with};
use governor_intent::Params;
use governor_sparkplug::adapter::{Config as SessionConfig, Session};
use governor_sparkplug::topic::Id;

const USAGE: &str = "usage: governor_input (--to ADDRESS | --sparkplug | --offline) [--agree K]
                      [--window N] [--threshold P] [--wait BINS] [--stale BINS]
                      [--tolerance T] [--broker ADDRESS] [--certs DIR]
                      [--group ID] [--node ID] [--primary-host ID]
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
  --sparkplug  be a Sparkplug B edge node of its own, over MQTT and TLS
               through a broker: each command goes to the primary host as
               one NDATA while the node is born, and is dropped otherwise
  --offline    send nothing, only print the commands
  --broker     with --sparkplug, the broker's IP address and port
               (default 127.0.0.1:8883)
  --certs      with --sparkplug, the directory scripts/make-certs.sh made:
               ca.crt, and the node's NODE.crt and NODE.key (required;
               scripts/make-certs.sh DIR argus-input makes them)
  --group      with --sparkplug, the Sparkplug group (default bench)
  --node       with --sparkplug, the node's edge node ID (default argus-input)
  --primary-host  with --sparkplug, the host whose STATE must say online
               before the node is born (default host)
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
    Sparkplug { options: Options, params: Params },
}

/// Which of the three ways to run was chosen, while parsing.
enum Chosen {
    Mode(Mode),
    Sparkplug,
}

fn main() -> ExitCode {
    let (mode, params) = match parse(std::env::args().skip(1)) {
        Ok(Invocation::Run { mode, params }) => (mode, params),
        Ok(Invocation::Sparkplug { options, params }) => return sparkplug_main(options, params),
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
    finish(run(stdin, params, mode, &mut out, &mut log))
}

/// The summary, or why the run stopped, and the exit code that goes with it.
fn finish(result: Result<Summary, Stop>) -> ExitCode {
    match result {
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

/// The Sparkplug mode: the node's uplink on a tokio runtime, and stdin read
/// and filtered on a thread of its own, as in the other modes, handing each
/// command fired to the uplink. The end of stdin or Ctrl-C stops it, with
/// the NDEATH published first.
fn sparkplug_main(options: Options, params: Params) -> ExitCode {
    // The certificates are read at the start, so a missing or broken one
    // stops the adapter at once rather than failing every connection.
    let tls = match options.tls() {
        Ok(tls) => tls,
        Err(e) => {
            eprintln!("governor_input: --certs: {e}");
            return ExitCode::FAILURE;
        }
    };
    let run_nonce = match draw_run_nonce() {
        Ok(nonce) => nonce,
        Err(e) => {
            eprintln!("governor_input: no random number from the OS: {e}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("governor_input: can't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!(
        "governor_input: the node {} in group {}, run {run_nonce}, through the broker at {}, \
         born once {} is online",
        options.node.as_str(),
        options.group.as_str(),
        options.broker,
        options.primary_host.as_str()
    );
    let session = Session::new(SessionConfig {
        group: options.group.clone(),
        edge_node: options.node.clone(),
        primary_host: Some(options.primary_host.clone()),
        run_nonce,
    });
    let uplink = Uplink::new(options.broker, tls, options.client_id(), session);
    let interrupted = async {
        // A Ctrl-C handler that can't be set up never fires: the end of
        // stdin still stops the adapter cleanly.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
        eprintln!("governor_input: stopping");
    };
    let read = move |commands| read_stdin(params, commands);
    match runtime.block_on(sparkplug::serve(uplink, read, interrupted)) {
        Some(result) => finish(result),
        // Interrupted: stdin's thread may still be waiting for a line, so
        // there's no summary to give.
        None => ExitCode::SUCCESS,
    }
}

/// This run's nonce, from the OS.
///
/// Drawn fresh at every start, so a host can tell this run's steps from an
/// earlier run's. It keeps 53 of the random bits, as the gateway's boot
/// nonce does ([`BootNonce::from_random`]), so a host that holds it as a
/// signed 64-bit integer, as Ignition does, or as a double reads the same
/// number.
fn draw_run_nonce() -> Result<u64, getrandom::Error> {
    Ok(BootNonce::from_random(getrandom::u64()?).0)
}

/// Reads stdin to its end, as `run` does, firing each command through the
/// uplink. Its sequence, or why it wasn't sent, goes to stderr.
fn read_stdin(params: Params, commands: Commands) -> Result<Summary, Stop> {
    let stdin = io::stdin().lock();
    let mut out = BufWriter::new(io::stdout().lock());
    let mut log = io::stderr().lock();
    run_with(stdin, params, &mut out, &mut log, |fired| {
        Some(
            commands
                .fire(fired.intent.command())
                .map(|sequence| format!("sent as step {sequence}"))
                .map_err(|why| why.to_string()),
        )
    })
}

/// What the arguments ask for.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Invocation, String> {
    let mut mode = None;
    let mut params = Params::default();
    let mut broker = None;
    let mut certs = None;
    let mut group = None;
    let mut node = None;
    let mut primary_host = None;
    let id = |flag: &str, text: String| {
        Id::new(&text).map_err(|_| {
            format!("{flag}: {text:?} can't be a Sparkplug ID (not empty, and no '/', '+' or '#')")
        })
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        let chosen = match flag.as_str() {
            "--to" => Some(Chosen::Mode(Mode::Live(
                port::loopback(&value()?).map_err(|e| format!("--to: {e}"))?,
            ))),
            "--offline" => Some(Chosen::Mode(Mode::Offline)),
            "--sparkplug" => Some(Chosen::Sparkplug),
            "--broker" => {
                let text = value()?;
                broker = Some(
                    text.parse::<SocketAddr>()
                        .map_err(|e| format!("--broker: {text}: {e} (an IP address and port)"))?,
                );
                None
            }
            "--certs" => {
                certs = Some(PathBuf::from(value()?));
                None
            }
            "--group" => {
                group = Some(id("--group", value()?)?);
                None
            }
            "--node" => {
                node = Some(id("--node", value()?)?);
                None
            }
            "--primary-host" => {
                primary_host = Some(id("--primary-host", value()?)?);
                None
            }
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
                return Err("give one of --to, --sparkplug and --offline, once".into());
            }
            mode = Some(chosen);
        }
    }
    let mode = mode.ok_or(
        "--to ADDRESS, the host's command port, --sparkplug, a Sparkplug host, or --offline",
    )?;
    params.check().map_err(|e| e.to_string())?;
    match mode {
        Chosen::Sparkplug => Ok(Invocation::Sparkplug {
            options: Options {
                broker: broker.unwrap_or(SocketAddr::from(([127, 0, 0, 1], 8883))),
                certs: certs.ok_or("--sparkplug needs --certs DIR")?,
                group: group.unwrap_or_else(|| Id::new("bench").unwrap()),
                node: node.unwrap_or_else(|| Id::new("argus-input").unwrap()),
                primary_host: primary_host.unwrap_or_else(|| Id::new("host").unwrap()),
            },
            params,
        }),
        Chosen::Mode(_)
            if broker.is_some()
                || certs.is_some()
                || group.is_some()
                || node.is_some()
                || primary_host.is_some() =>
        {
            Err("--broker, --certs, --group, --node and --primary-host go with --sparkplug".into())
        }
        Chosen::Mode(mode) => Ok(Invocation::Run { mode, params }),
    }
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

    fn id(text: &str) -> Id {
        Id::new(text).unwrap()
    }

    #[test]
    fn every_run_nonce_drawn_fits_a_signed_64_bit_integer_and_a_double() {
        // A full 64-bit draw would land at or above 2^53 nearly every time,
        // so a thousand draws below it show the bits are kept.
        for _ in 0..1000 {
            let nonce = draw_run_nonce().unwrap();
            assert!(nonce < BootNonce::LIMIT, "{nonce:#x}");
            assert!(i64::try_from(nonce).is_ok());
            assert_eq!(nonce as f64 as u64, nonce);
        }
    }

    #[test]
    fn sparkplug_takes_a_broker_certificates_a_group_a_node_and_a_primary_host() {
        assert_eq!(
            parse_args(&["--sparkplug", "--certs", "/tmp/certs"]),
            Ok(Invocation::Sparkplug {
                options: Options {
                    broker: "127.0.0.1:8883".parse().unwrap(),
                    certs: "/tmp/certs".into(),
                    group: id("bench"),
                    node: id("argus-input"),
                    primary_host: id("host"),
                },
                params: Params::default(),
            })
        );
        let Ok(Invocation::Sparkplug { options, params }) = parse_args(&[
            "--node",
            "decoder-2",
            "--broker",
            "127.0.0.1:18883",
            "--sparkplug",
            "--primary-host",
            "ignition",
            "--group",
            "plant",
            "--certs",
            "c",
            "--wait",
            "40",
        ]) else {
            panic!("not a Sparkplug run");
        };
        assert_eq!(
            options,
            Options {
                broker: "127.0.0.1:18883".parse().unwrap(),
                certs: "c".into(),
                group: id("plant"),
                node: id("decoder-2"),
                primary_host: id("ignition"),
            }
        );
        assert_eq!(params.wait_bins, 40);
    }

    #[test]
    fn sparkplug_options_that_dont_make_sense_are_refused() {
        let refused = |args: &[&str], why: &str| {
            let error = parse_args(args).unwrap_err();
            assert!(error.contains(why), "{args:?}: {error}");
        };
        refused(&["--sparkplug"], "--sparkplug needs --certs DIR");
        refused(
            &["--sparkplug", "--certs", "c", "--offline"],
            "give one of --to, --sparkplug and --offline, once",
        );
        refused(
            &["--to", "127.0.0.1:7422", "--sparkplug", "--certs", "c"],
            "once",
        );
        for (flag, value) in [
            ("--broker", "127.0.0.1:8883"),
            ("--certs", "c"),
            ("--group", "bench"),
            ("--node", "argus-input"),
            ("--primary-host", "host"),
        ] {
            refused(&["--offline", flag, value], "go with --sparkplug");
            refused(
                &["--to", "127.0.0.1:7422", flag, value],
                "go with --sparkplug",
            );
        }
        refused(
            &["--sparkplug", "--certs", "c", "--broker", "localhost:8883"],
            "--broker: localhost:8883",
        );
        for flag in ["--group", "--node", "--primary-host"] {
            for bad in ["", "a/b", "a+", "#"] {
                refused(
                    &["--sparkplug", "--certs", "c", flag, bad],
                    "can't be a Sparkplug ID",
                );
            }
        }
        refused(
            &["--sparkplug", "--certs", "c", "--agree", "10"],
            "more than half the window",
        );
    }

    #[test]
    fn help_is_there_whatever_else_is_given() {
        assert_eq!(parse_args(&["--help"]), Ok(Invocation::Help));
        assert_eq!(parse_args(&["--offline", "-h"]), Ok(Invocation::Help));
    }
}
