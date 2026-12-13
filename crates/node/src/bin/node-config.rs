//! node-config: writes the node's configuration in its binary form, for
//! QEMU's fw_cfg (`-fw_cfg name=opt/governor/node,file=...`) or to build into
//! the hardware image (`GOVERNOR_NODE_CONFIG=... cargo xtask build`), and
//! reads one back.
//!
//! It refuses a field the node would refuse: unit IDs out of range or
//! shared, a timeout too short for the longest reply, a worst cycle that
//! two of wouldn't fit in the heartbeat timeout, a worst cycle so long that
//! the PLC could see the heartbeat move more than the 16 steps it reads as a
//! beat, or on the field network an address off the node's subnet.

use std::process::ExitCode;
use std::time::Duration;

use governor_core::time::Instant;
use governor_modbus::rtu::line::{Format, Parity};
use governor_node::config::{
    Battery, Carrier, Config, Direction, Endpoint, Field, MAX_ENCODED, Network, Serial,
};
use governor_node::field::{self, Master};
use governor_node::profile::json;

const USAGE: &str = "usage: node-config --out FILE [--link LINE]
                   [--field LINE | --field-net ADDRESS/PREFIX]
                   [--plc UNIT] [--battery simulated|UNIT:PROFILE]
                   [--plc-at ADDRESS:PORT] [--battery-at ADDRESS:PORT]
                   [--period-ms N] [--timeout-ms N] [--retries N]
                   [--turnaround-ms N] [--heartbeat-timeout-ms N]
       node-config --show FILE
  LINE is BAUD,FRAME with FRAME one of 8E1, 8O1, 8N2, 8N1, 8E2 or 8O2,
  and ,rts at the end to turn the line around with RTS instead of
  leaving it to the hardware: 19200,8E1 (the default for --link) or
  9600,8N1,rts.
  --link     COM3, the line to the gateway
  --field    COM2, the field bus, with the node as its master; without
             it or --field-net the node has no field bus
  --field-net  the field network on the second Ethernet port instead,
             Modbus TCP, with the node at this IPv4 address and prefix
             length: 192.168.50.10/24
  --plc      the PLC's unit ID on the field bus
  --battery  simulated, in the node (the default), or on the field bus at
             UNIT, read and written as the profile file says
  --plc-at, --battery-at  on the field network, where the PLC and the
             battery's controller listen, on the node's subnet:
             192.168.50.20:502
  The field bus's timings default to a 100 ms period, a 50 ms timeout,
  1 retry, a 10 ms turnaround and a 1000 ms heartbeat timeout.";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("node-config: {problem}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let mut args = args.into_iter();
    let mut out = None;
    let mut link = Serial::rtu(19_200);
    let mut field = None;
    let mut net = None;
    let mut plc_at = None;
    let mut battery_at = None;
    let mut plc = None;
    let mut battery = None;
    let mut timings: [Option<u64>; 5] = [None; 5];
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--show" => return show(&value()?),
            "--out" => out = Some(value()?),
            "--link" => link = serial(&value()?)?,
            "--field" => field = Some(serial(&value()?)?),
            "--field-net" => net = Some(network(&value()?)?),
            "--plc-at" => plc_at = Some(endpoint(&value()?)?),
            "--battery-at" => battery_at = Some(endpoint(&value()?)?),
            "--plc" => plc = Some(unit(&value()?)?),
            "--battery" => battery = Some(value()?),
            "--period-ms" => timings[0] = Some(number(&value()?)?),
            "--timeout-ms" => timings[1] = Some(number(&value()?)?),
            "--retries" => timings[2] = Some(number(&value()?)?),
            "--turnaround-ms" => timings[3] = Some(number(&value()?)?),
            "--heartbeat-timeout-ms" => timings[4] = Some(number(&value()?)?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(format!("unknown argument {arg}\n{USAGE}")),
        }
    }
    let out = out.ok_or_else(|| format!("--out is needed\n{USAGE}"))?;

    let carrier = match (field, net) {
        (Some(_), Some(_)) => return Err("--field and --field-net don't go together".into()),
        (Some(serial), None) => Some(Carrier::Serial(serial)),
        (None, Some(mut network)) => {
            network.plc = plc_at;
            network.battery = battery_at;
            Some(Carrier::Network(network))
        }
        (None, None) => None,
    };
    if !matches!(carrier, Some(Carrier::Network(_))) && (plc_at.is_some() || battery_at.is_some()) {
        return Err("--plc-at and --battery-at need --field-net".into());
    }
    let field = match carrier {
        None => {
            if plc.is_some() || timings.iter().any(Option::is_some) {
                return Err("--plc and the field bus's timings need --field or --field-net".into());
            }
            None
        }
        Some(carrier) => {
            let mut bus = match carrier {
                Carrier::Serial(serial) => field::Config::new(serial.format),
                Carrier::Network(_) => field::Config::tcp(),
            };
            let ms = Duration::from_millis;
            if let Some(n) = timings[0] {
                bus.period = ms(n);
            }
            if let Some(n) = timings[1] {
                bus.timeout = ms(n);
            }
            if let Some(n) = timings[2] {
                bus.retries = u8::try_from(n).map_err(|_| format!("{n} retries is too many"))?;
            }
            if let Some(n) = timings[3] {
                bus.turnaround = ms(n);
            }
            if let Some(n) = timings[4] {
                bus.heartbeat_timeout = ms(n);
            }
            Some(Field { carrier, bus, plc })
        }
    };
    let battery = match battery.as_deref() {
        None | Some("simulated") => Battery::Simulated,
        Some(text) => {
            let (id, path) = text
                .split_once(':')
                .ok_or_else(|| format!("--battery {text} is neither simulated nor UNIT:PROFILE"))?;
            let json = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let profile = json::parse(&json)
                .map_err(|e| format!("{path}: {e}"))?
                .profile;
            Battery::Field {
                unit: unit(id)?,
                profile,
            }
        }
    };
    let config = Config {
        link,
        field,
        battery,
    };
    let budget = check(&config)?;
    let mut bytes = [0; MAX_ENCODED];
    let n = config
        .encode(&mut bytes)
        .ok_or("the configuration doesn't fit its binary form")?;
    // Read back, so a value its field can't hold, or an address the node
    // would refuse, is caught here.
    match Config::decode(&bytes[..n]) {
        Ok(back) if back == config => {}
        Ok(_) => return Err("a timing doesn't fit its field (65535 ms at most)".into()),
        Err(problem) => return Err(network_hint(problem.to_string(), &config)),
    }
    std::fs::write(&out, &bytes[..n]).map_err(|e| format!("{out}: {e}"))?;
    println!("{}", Described(&config));
    if let Some(budget) = budget {
        // The shortest lease the worst cycle fits, by Budget::fits_lease.
        println!(
            "the field bus's worst cycle: {} ms ({} ms on the wire, {} ms more if every slave stops answering), which fits leases of {} ms or longer",
            budget.worst().as_millis(),
            budget.wire.as_millis(),
            budget.lost.as_millis(),
            budget.worst().saturating_mul(4).as_millis(),
        );
    }
    Ok(())
}

/// Refuses what the node would refuse at its start, and gives the field
/// bus's budget when there is one.
fn check(config: &Config) -> Result<Option<field::Budget>, String> {
    match (&config.field, &config.battery) {
        (None, Battery::Field { .. }) => {
            Err("a battery on the field bus needs --field".to_string())
        }
        (None, Battery::Simulated) => Ok(None),
        (Some(field), battery) => {
            let battery = match battery {
                Battery::Simulated => None,
                Battery::Field { unit, profile } => Some((*unit, *profile)),
            };
            Master::new(field.bus, field.plc, battery, Instant::ZERO)
                .map(|master| Some(master.budget()))
                .map_err(|refused| refused.to_string())
        }
    }
}

/// On the field network, a slave's address that's missing gets named.
fn network_hint(problem: String, config: &Config) -> String {
    let Some(network) = config.field.as_ref().and_then(Field::network) else {
        return problem;
    };
    let plc = config.field.as_ref().is_some_and(|f| f.plc.is_some());
    let battery = matches!(config.battery, Battery::Field { .. });
    if plc != network.plc.is_some() {
        format!("{problem}: --plc and --plc-at go together")
    } else if battery != network.battery.is_some() {
        format!("{problem}: a battery on the field and --battery-at go together")
    } else {
        problem
    }
}

fn show(path: &str) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let config = Config::decode(&bytes).map_err(|e| format!("{path}: {e}"))?;
    println!("{}", Described(&config));
    Ok(())
}

fn number(text: &str) -> Result<u64, String> {
    text.parse().map_err(|_| format!("{text} isn't a number"))
}

fn unit(text: &str) -> Result<u8, String> {
    match text.parse::<u8>() {
        Ok(id @ 1..=field::MAX_UNIT) => Ok(id),
        _ => Err(format!(
            "unit ID {text} is outside 1 to {}",
            field::MAX_UNIT
        )),
    }
}

fn address(text: &str) -> Result<[u8; 4], String> {
    text.parse::<std::net::Ipv4Addr>()
        .map(|a| a.octets())
        .map_err(|_| format!("{text} isn't an IPv4 address"))
}

fn network(text: &str) -> Result<Network, String> {
    let (at, prefix) = text
        .split_once('/')
        .ok_or_else(|| format!("{text} isn't ADDRESS/PREFIX"))?;
    let prefix = prefix
        .parse()
        .map_err(|_| format!("{prefix} isn't a prefix length"))?;
    Ok(Network {
        address: address(at)?,
        prefix,
        plc: None,
        battery: None,
    })
}

fn endpoint(text: &str) -> Result<Endpoint, String> {
    let (at, port) = text
        .rsplit_once(':')
        .ok_or_else(|| format!("{text} isn't ADDRESS:PORT"))?;
    let port = port
        .parse()
        .map_err(|_| format!("{port} isn't a TCP port"))?;
    Ok(Endpoint {
        address: address(at)?,
        port,
    })
}

fn serial(text: &str) -> Result<Serial, String> {
    let mut parts = text.split(',');
    let bad = || format!("{text} isn't BAUD,FRAME or BAUD,FRAME,rts");
    let baud = parts.next().and_then(|b| b.parse().ok()).ok_or_else(bad)?;
    let (parity, stop_bits) = match parts.next().ok_or_else(bad)? {
        "8E1" => (Parity::Even, 1),
        "8O1" => (Parity::Odd, 1),
        "8N2" => (Parity::None, 2),
        "8N1" => (Parity::None, 1),
        "8E2" => (Parity::Even, 2),
        "8O2" => (Parity::Odd, 2),
        _ => return Err(bad()),
    };
    let direction = match parts.next() {
        None => Direction::Auto,
        Some("rts") => Direction::Rts,
        Some(_) => return Err(bad()),
    };
    if parts.next().is_some() {
        return Err(bad());
    }
    if !(1..=governor_node::config::MAX_BAUD).contains(&baud) {
        return Err(format!(
            "{baud} baud is outside 1 to {}",
            governor_node::config::MAX_BAUD
        ));
    }
    Ok(Serial {
        format: Format {
            baud,
            parity,
            stop_bits,
        },
        direction,
    })
}

/// A configuration in a line or two of words.
struct Described<'a>(&'a Config);

fn line(serial: &Serial) -> String {
    let format = &serial.format;
    let parity = match format.parity {
        Parity::None => 'N',
        Parity::Odd => 'O',
        Parity::Even => 'E',
    };
    let direction = match serial.direction {
        Direction::Auto => "turned around by the hardware",
        Direction::Rts => "turned around with RTS",
    };
    format!("{} 8{parity}{}, {direction}", format.baud, format.stop_bits)
}

impl std::fmt::Display for Described<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let config = self.0;
        write!(f, "COM3, the link: {}", line(&config.link))?;
        match &config.field {
            None => write!(f, "; COM2: no field bus")?,
            Some(field) => {
                let bus = &field.bus;
                let carrier = match &field.carrier {
                    Carrier::Serial(serial) => format!("COM2, the field bus: {}", line(serial)),
                    Carrier::Network(network) => format!(
                        "COM2: no field bus; the field network on the second Ethernet port, Modbus TCP, the node at {}/{}",
                        std::net::Ipv4Addr::from(network.address),
                        network.prefix
                    ),
                };
                write!(
                    f,
                    "; {carrier}, a cycle every {} ms at most, a {} ms timeout, {} {}, a {} ms turnaround, a {} ms heartbeat timeout",
                    bus.period.as_millis(),
                    bus.timeout.as_millis(),
                    bus.retries,
                    if bus.retries == 1 { "retry" } else { "retries" },
                    bus.turnaround.as_millis(),
                    bus.heartbeat_timeout.as_millis(),
                )?;
                let at = |end: Option<Endpoint>| {
                    end.map_or(String::new(), |e| {
                        format!(" at {}:{}", std::net::Ipv4Addr::from(e.address), e.port)
                    })
                };
                let network = field.network();
                match field.plc {
                    Some(unit) => write!(
                        f,
                        ", the PLC at unit {unit}{}",
                        at(network.and_then(|n| n.plc))
                    )?,
                    None => write!(f, ", no PLC")?,
                }
            }
        }
        match &config.battery {
            Battery::Simulated => write!(f, "; the battery: simulated in the node"),
            Battery::Field { unit, .. } => {
                let at = config
                    .field
                    .as_ref()
                    .and_then(Field::network)
                    .and_then(|n| n.battery)
                    .map_or(String::new(), |e| {
                        format!(" at {}:{}", std::net::Ipv4Addr::from(e.address), e.port)
                    });
                write!(f, "; the battery: on the field bus at unit {unit}{at}")
            }
        }
    }
}
