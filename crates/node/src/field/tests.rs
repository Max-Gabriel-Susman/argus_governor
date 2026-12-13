use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

use governor_modbus::rtu::line::Parity;
use proptest::prelude::*;

use super::*;
use crate::profile::json::parse;

const SUNSPEC: &str = include_str!("../../../../profiles/sunspec.json");
const AWKWARD: &str = include_str!("../../../../profiles/vendor-awkward.json");

const PLC: u8 = 1;
const BATTERY: u8 = 2;

const FORMAT: Format = Format::rtu(19_200);

fn config() -> Config {
    Config::new(FORMAT)
}

fn sunspec() -> Profile {
    parse(SUNSPEC).unwrap().profile
}

fn awkward() -> Profile {
    parse(AWKWARD).unwrap().profile
}

/// A slave on the simulated bus: function codes 3 and 16 over the
/// registers it holds, an illegal data address (exception 2) for any it
/// doesn't.
#[derive(Clone, Debug, Default)]
struct Device {
    registers: BTreeMap<u16, u16>,
    /// Every write: its address and registers.
    writes: Vec<(u16, Vec<u16>)>,
    /// Answers nothing.
    silent: bool,
    /// Answers the next write to this address with an illegal data value.
    refuse: Option<u16>,
    /// The requests whose replies are lost, by their count from 0.
    lose: Vec<usize>,
    asked: usize,
    /// How long it takes to start answering.
    turnaround: Duration,
}

impl Device {
    fn serve(&mut self, pdu: &[u8]) -> Option<Vec<u8>> {
        let n = self.asked;
        self.asked += 1;
        if self.silent || self.lose.contains(&n) {
            return None;
        }
        let word = |i: usize| u16::from_be_bytes([pdu[i], pdu[i + 1]]);
        let (address, count) = (word(1), word(3));
        let span = address..address.saturating_add(count);
        let held = span.clone().all(|a| self.registers.contains_key(&a));
        Some(match pdu[0] {
            _ if !held => vec![pdu[0] | 0x80, 2],
            16 if self.refuse == Some(address) => {
                self.refuse = None;
                vec![pdu[0] | 0x80, 3]
            }
            3 => {
                let mut reply = vec![3, (2 * count) as u8];
                for a in span {
                    reply.extend(self.registers[&a].to_be_bytes());
                }
                reply
            }
            16 => {
                let words: Vec<u16> = (0..usize::from(count)).map(|i| word(6 + 2 * i)).collect();
                for (a, w) in span.zip(&words) {
                    self.registers.insert(a, *w);
                }
                self.writes.push((address, words));
                pdu[..5].to_vec()
            }
            _ => vec![pdu[0] | 0x80, 1],
        })
    }
}

/// The PLC's registers: the heartbeat, and a state block reading RUNNING
/// with both relays and the feedback closed.
fn plc_device() -> Device {
    let mut registers = BTreeMap::new();
    registers.insert(plc::HEARTBEAT, 0);
    for (i, w) in [2, 1, 1, 1].into_iter().enumerate() {
        registers.insert(plc::STATE_BLOCK + i as u16, w);
    }
    Device {
        registers,
        ..Device::default()
    }
}

/// The SunSpec registers the master touches, with W_SF 1 (tens of
/// watts), where the profile says 0, and Pct_SF -1.
fn sunspec_device() -> Device {
    let mut registers = BTreeMap::new();
    for a in [
        40186, 40189, 40280, 40282, 40080, 40082, 40296, 40367, 40368, 40247, 40248, 40249, 40250,
        40260, 40261, 40263, 40264,
    ] {
        registers.insert(a, 0);
    }
    registers.insert(40186, 1);
    registers.insert(40300, (-1_i16) as u16);
    registers.insert(40080, 300);
    registers.insert(40082, (-150_i16) as u16);
    registers.insert(40296, 497);
    Device {
        registers,
        ..Device::default()
    }
}

fn awkward_device() -> Device {
    let mut registers = BTreeMap::new();
    for a in (1000..1008).chain(1010..1018) {
        registers.insert(a, 0);
    }
    // 3000 W and 1500 var, low word first in tens; 49.79 %.
    registers.insert(1002, 300);
    registers.insert(1004, 150);
    registers.insert(1001, 4979);
    Device {
        registers,
        ..Device::default()
    }
}

/// One request on the bus: when it was sent, to whom, and its PDU; over
/// TCP, its transaction identifier too.
#[derive(Clone, Debug)]
struct Sent {
    at: Instant,
    unit: u8,
    pdu: Vec<u8>,
    transaction: Option<u16>,
}

impl Sent {
    fn function(&self) -> u8 {
        self.pdu[0]
    }

    fn address(&self) -> u16 {
        u16::from_be_bytes([self.pdu[1], self.pdu[2]])
    }

    /// A write's first register, if it's a write.
    fn written(&self) -> Option<u16> {
        (self.function() == 16).then(|| self.address())
    }
}

/// A simulated RS-485 bus in simulated time: the master's frames go out
/// at the line's rate, the slaves answer after their turnaround, and the
/// master hears a reply once the silence after it has passed. Or, made
/// with [`Bus::tcp`], a field network: each slave on a connection of its
/// own, a request there at once and its reply after the slave's
/// turnaround.
struct Bus {
    /// The line's timing; None on the network.
    timing: Option<Timing>,
    devices: BTreeMap<u8, Device>,
    now: Instant,
    command: Command,
    sent: Vec<Sent>,
    /// A reply on its way: when the master hears it, from whom, its PDU,
    /// and over TCP the transaction it answers.
    reply: Option<(Instant, u8, Vec<u8>, Option<u16>)>,
    /// Replies that came after the master had stopped waiting.
    late: usize,
}

impl Bus {
    fn new(format: Format, devices: impl IntoIterator<Item = (u8, Device)>) -> Self {
        Self::on(Some(Timing::new(format)), devices)
    }

    fn tcp(devices: impl IntoIterator<Item = (u8, Device)>) -> Self {
        Self::on(None, devices)
    }

    fn on(timing: Option<Timing>, devices: impl IntoIterator<Item = (u8, Device)>) -> Self {
        Self {
            timing,
            devices: devices.into_iter().collect(),
            now: Instant::ZERO,
            command: Command::default(),
            sent: Vec::new(),
            reply: None,
            late: 0,
        }
    }

    fn device(&mut self, unit: u8) -> &mut Device {
        self.devices.get_mut(&unit).unwrap()
    }

    fn after(&self, ns: u64) -> Instant {
        self.now.saturating_add(Duration::from_nanos(ns))
    }

    /// Runs the master until `until`.
    fn run(&mut self, master: &mut Master, until: Instant) {
        let mut out = [0; MAX_FRAME];
        while self.now < until {
            match master.poll(self.now, &self.command, &mut out) {
                Action::Send(len) => {
                    if let Some((at, ..)) = self.reply.take() {
                        assert!(at > self.now);
                        self.late += 1;
                    }
                    let (unit, pdu, transaction) = match self.timing {
                        Some(_) => {
                            let (unit, pdu) = rtu::split(&out[..len]).unwrap();
                            (unit, pdu, None)
                        }
                        None => {
                            let (header, pdu) = tcp::split(&out[..len]).unwrap();
                            // It goes on its slave's connection.
                            assert_eq!(master.sending_to(), Some(who(header.unit)));
                            (header.unit, pdu, Some(header.transaction))
                        }
                    };
                    self.sent.push(Sent {
                        at: self.now,
                        unit,
                        pdu: pdu.to_vec(),
                        transaction,
                    });
                    let (char_ns, inter_frame_ns) = self
                        .timing
                        .map_or((0, 0), |t| (t.char_ns, t.inter_frame_ns));
                    let done = self.after(len as u64 * char_ns);
                    let device = self.devices.get_mut(&unit);
                    if let Some((reply, turnaround)) =
                        device.and_then(|d| Some((d.serve(pdu)?, d.turnaround)))
                    {
                        let bytes = (reply.len() + 3) as u64;
                        let line = match self.timing {
                            Some(_) => Duration::from_nanos(bytes * char_ns + inter_frame_ns),
                            None => Duration::ZERO,
                        };
                        let heard = done.saturating_add(turnaround + line);
                        self.reply = Some((heard, unit, reply, transaction));
                    }
                    // The line is busy until the request has gone and the
                    // silence after it has passed.
                    self.now = done.saturating_add(Duration::from_nanos(inter_frame_ns));
                }
                Action::Wait(t) => {
                    assert!(t > self.now, "a wait for {t:?} at {:?}", self.now);
                    match self.reply.take() {
                        Some((heard, unit, pdu, transaction)) if heard <= t => {
                            self.now = self.now.max(heard);
                            match transaction {
                                None => master.received(unit, &pdu, self.now),
                                Some(transaction) => master.received_tcp(
                                    who(unit),
                                    tcp::Header { transaction, unit },
                                    &pdu,
                                    self.now,
                                ),
                            }
                        }
                        reply => {
                            self.reply = reply;
                            self.now = t.min(until.max(self.now));
                            if self.now < t {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    fn to(&self, unit: u8) -> Vec<&Sent> {
        self.sent.iter().filter(|s| s.unit == unit).collect()
    }
}

fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}

/// The slave at a unit ID, as these tests number them.
fn who(unit: u8) -> Who {
    if unit == PLC { Who::Plc } else { Who::Battery }
}

fn master(battery: Option<Profile>) -> Master {
    Master::new(
        config(),
        Some(PLC),
        battery.map(|p| (BATTERY, p)),
        Instant::ZERO,
    )
    .unwrap()
}

#[test]
fn a_cycle_beats_the_plc_first_then_connects_the_battery_then_polls_it() {
    let mut m = master(Some(sunspec()));
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, sunspec_device())]);
    bus.command = Command {
        beat: 5,
        output_mw: 2_000_000,
        output_mvar: -500_000,
    };
    bus.run(&mut m, ms(1000));
    let first = &bus.sent[..2];
    assert_eq!((first[0].unit, first[0].written()), (PLC, Some(0)));
    assert_eq!(&first[0].pdu[6..], &[0, 5], "the control step's beat");
    assert_eq!(
        (first[1].unit, first[1].function(), first[1].address()),
        (PLC, 3, 16)
    );
    // Then the battery: its scale factors, then the enable and the gates,
    // six requests to a cycle, so it takes two.
    let battery = bus.to(BATTERY);
    let reads: Vec<u16> = battery
        .iter()
        .take_while(|s| s.function() == 3)
        .map(|s| s.address())
        .collect();
    assert_eq!(reads, sunspec().scale_registers().to_vec());
    let setup: Vec<u16> = battery
        .iter()
        .skip(reads.len())
        .take(5)
        .map(|s| s.written().unwrap())
        .collect();
    assert_eq!(setup, [40368, 40247, 40248, 40260, 40261]);
    let cycle_of = |s: &Sent| s.at.since_start().as_millis() / 100;
    assert_eq!(cycle_of(battery[5]), 0);
    assert_eq!(cycle_of(battery[6]), 1);
    // Every cycle after that: the setpoints, the heartbeat, three reads.
    let polled: Vec<(u8, u16)> = battery[10..16]
        .iter()
        .map(|s| (s.function(), s.address()))
        .collect();
    assert_eq!(
        polled,
        [
            (16, 40249),
            (16, 40263),
            (16, 40367),
            (3, 40080),
            (3, 40082),
            (3, 40296)
        ]
    );
    // The device's W_SF (1), not the profile's (0): 300 is 3000 W.
    assert_eq!(
        m.battery(bus.now),
        Some(Measured {
            output_mw: 3_000_000,
            output_mvar: -150_000,
            soc: Soc::from_permille(497),
        })
    );
    // 2000 W at WSet's own scale factor, 0: an int32, high word first.
    let registers = &bus.device(BATTERY).registers;
    assert_eq!((registers[&40249], registers[&40250]), (0, 2000));
    assert_eq!(
        m.plc(bus.now),
        link::Plc::Fresh(Status {
            trip: plc::Trip::Running,
            contactor: true,
            enable: true,
            feedback: true,
        })
    );
    assert_eq!(m.state(Who::Plc), Some(State::Up));
    assert_eq!(m.state(Who::Battery), Some(State::Up));
    assert_eq!(m.timeouts(), 0);
    assert_eq!(m.strays(), 0);
}

#[test]
fn the_awkward_profile_is_unlocked_first_then_takes_its_setpoints_then_its_heartbeat() {
    let mut m = master(Some(awkward()));
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, awkward_device())]);
    bus.command = Command {
        beat: 9,
        output_mw: 2_500_000,
        output_mvar: -1_000_000,
    };
    bus.run(&mut m, ms(300));
    let writes = bus.device(BATTERY).writes[..5].to_vec();
    assert_eq!(
        writes,
        [
            // The enable, then the unlock, before any setpoint.
            (1011, vec![1]),
            (1012, vec![0x55AA]),
            // 250 and -100 tens, low word first; then the beat.
            (1014, vec![250, 0]),
            (1016, vec![(-100_i16) as u16, 0xFFFF]),
            (1010, vec![9]),
        ]
    );
    assert_eq!(
        m.battery(bus.now),
        Some(Measured {
            output_mw: 3_000_000,
            output_mvar: 1_500_000,
            soc: Soc::from_permille(497),
        })
    );
}

#[test]
fn the_heartbeats_count_control_steps_not_cycles() {
    let mut m = master(Some(awkward()));
    // A reply lost now and then: the retry, and the requests after it,
    // carry the same beat.
    let mut lossy = plc_device();
    lossy.lose = vec![4, 9];
    let mut bus = Bus::new(FORMAT, [(PLC, lossy), (BATTERY, awkward_device())]);
    bus.command.beat = 3;
    bus.run(&mut m, ms(1000));
    let beats = |bus: &Bus, unit: u8, address: u16| -> Vec<u16> {
        bus.to(unit)
            .iter()
            .filter(|s| s.written() == Some(address))
            .map(|s| u16::from_be_bytes([s.pdu[6], s.pdu[7]]))
            .collect()
    };
    let plc = beats(&bus, PLC, 0);
    assert!(plc.len() >= 9, "a beat a cycle: {plc:?}");
    assert_eq!(m.timeouts(), 2);
    assert!(
        plc.iter().all(|&b| b == 3),
        "the same step, the same beat: {plc:?}"
    );
    assert!(beats(&bus, BATTERY, 1010).iter().all(|&b| b == 3));
    bus.command.beat = 4;
    bus.run(&mut m, ms(1200));
    assert_eq!(beats(&bus, PLC, 0).last(), Some(&4));
    assert_eq!(beats(&bus, BATTERY, 1010).last(), Some(&4));
}

#[test]
fn a_cycle_starts_at_most_once_a_period_and_a_long_one_is_followed_at_once() {
    // The PLC alone takes about 31 ms at 19200: one cycle a period.
    let mut m = Master::new(config(), Some(PLC), None, Instant::ZERO).unwrap();
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device())]);
    bus.run(&mut m, ms(1000));
    let starts: Vec<u128> = bus
        .to(PLC)
        .iter()
        .filter(|s| s.written().is_some())
        .map(|s| s.at.since_start().as_micros())
        .collect();
    assert_eq!(starts.len(), 10);
    assert!(
        starts.windows(2).all(|w| w[1] - w[0] == 100_000),
        "{starts:?}"
    );
    assert!(m.cycle_time().unwrap() < Duration::from_millis(40));
    // With the battery, eight exchanges take longer than a period at
    // 19200: the next cycle starts as soon as one ends, with no catching
    // up.
    let mut m = master(Some(awkward()));
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, awkward_device())]);
    for d in bus.devices.values_mut() {
        d.turnaround = Duration::from_millis(5);
    }
    bus.run(&mut m, ms(2000));
    let cycle = m.cycle_time().unwrap();
    assert!(cycle > Duration::from_millis(100), "{cycle:?}");
    assert!(cycle <= m.budget().wire, "{cycle:?}");
    let starts: Vec<Instant> = bus
        .to(PLC)
        .iter()
        .filter(|s| s.written().is_some())
        .map(|s| s.at)
        .collect();
    let gaps: Vec<Duration> = starts
        .windows(2)
        .skip(2)
        .map(|w| w[1].saturating_duration_since(w[0]))
        .collect();
    assert!(
        gaps.iter()
            .all(|g| g.abs_diff(cycle) < Duration::from_millis(1)),
        "{gaps:?} against {cycle:?}"
    );
}

#[test]
fn a_silent_plc_gets_its_retries_then_one_try_after_a_wait_and_the_battery_goes_on() {
    let mut m = master(Some(awkward()));
    let mut silent = plc_device();
    silent.silent = true;
    let mut bus = Bus::new(FORMAT, [(PLC, silent), (BATTERY, awkward_device())]);
    bus.run(&mut m, ms(150));
    // The heartbeat, sent twice: one try and one retry.
    let plc = bus.to(PLC);
    assert_eq!(plc.len(), 2);
    assert!(plc.iter().all(|s| s.written() == Some(0)));
    assert_eq!(m.timeouts(), 2);
    assert_eq!(m.state(Who::Plc), Some(State::Down(Fault::Silent)));
    // The battery was still connected in the same cycle.
    assert!(!bus.to(BATTERY).is_empty());
    let went_down = plc[1].at;
    bus.run(&mut m, ms(2000));
    let tries: Vec<Instant> = bus.to(PLC)[2..].iter().map(|s| s.at).collect();
    // One try each time it comes due, never two in a row.
    assert!(!tries.is_empty());
    assert!(tries[0].saturating_duration_since(went_down) >= PROBE_AFTER);
    assert!(
        tries
            .windows(2)
            .all(|w| w[1].saturating_duration_since(w[0]) >= PROBE_AFTER)
    );
    assert_eq!(m.timeouts() as usize, 2 + tries.len());
    assert_eq!(m.plc(bus.now), link::Plc::Silent);
    assert!(m.battery(bus.now).is_some());
    // Back, it's polled every cycle again.
    bus.device(PLC).silent = false;
    let before = bus.to(PLC).len();
    bus.run(&mut m, ms(3000));
    // Tried again once the wait is up, at the next cycle, then polled every cycle, each about
    // 120 ms with the battery.
    let back = &bus.to(PLC)[before..];
    let wait = back[0].at.saturating_duration_since(ms(2000));
    assert!(wait <= PROBE_AFTER + m.budget().worst(), "{wait:?}");
    assert!(back.len() >= 2 * 4, "{}", back.len());
    assert!(matches!(m.plc(bus.now), link::Plc::Fresh(_)));
    assert_eq!(m.state(Who::Plc), Some(State::Up));
}

#[test]
fn the_retries_are_a_slaves_for_the_whole_cycle_not_each_request() {
    // Each of its replies lost once, then answered: a retry for each.
    let mut m = master(Some(awkward()));
    let mut flaky = plc_device();
    flaky.lose = vec![0, 2];
    let mut bus = Bus::new(FORMAT, [(PLC, flaky), (BATTERY, awkward_device())]);
    bus.run(&mut m, ms(150));
    // The heartbeat got its retry; the state block's loss was the second
    // miss in the cycle, so the PLC went down without a second retry.
    assert_eq!(bus.to(PLC).len(), 3);
    assert_eq!(m.timeouts(), 2);
    assert_eq!(m.state(Who::Plc), Some(State::Down(Fault::Silent)));
    // With two retries, both losses are covered.
    let mut config = config();
    config.retries = 2;
    config.timeout = Duration::from_millis(30);
    let mut m = Master::new(config, Some(PLC), None, Instant::ZERO).unwrap();
    let mut flaky = plc_device();
    flaky.lose = vec![0, 2];
    let mut bus = Bus::new(FORMAT, [(PLC, flaky)]);
    bus.run(&mut m, ms(99));
    assert_eq!(bus.to(PLC).len(), 4);
    assert_eq!(m.state(Who::Plc), Some(State::Up));
    assert!(matches!(m.plc(bus.now), link::Plc::Fresh(_)));
}

#[test]
fn the_timeout_counts_from_the_requests_last_byte() {
    let config = config();
    let timing = Timing::new(FORMAT);
    // The state block's reply (13 bytes) heard just inside the timeout.
    let reply = |bytes: u64| Duration::from_nanos(bytes * timing.char_ns + timing.inter_frame_ns);
    let mut slow = plc_device();
    slow.turnaround = config.timeout - reply(13) - Duration::from_micros(10);
    let mut m = Master::new(config, Some(PLC), None, Instant::ZERO).unwrap();
    let mut bus = Bus::new(FORMAT, [(PLC, slow)]);
    bus.run(&mut m, ms(500));
    assert_eq!(m.timeouts(), 0);
    assert!(matches!(m.plc(bus.now), link::Plc::Fresh(_)));
    // Just outside it, every reply is late.
    let mut slower = plc_device();
    slower.turnaround = config.timeout - reply(8) + Duration::from_micros(10);
    let mut m = Master::new(config, Some(PLC), None, Instant::ZERO).unwrap();
    let mut bus = Bus::new(FORMAT, [(PLC, slower)]);
    bus.run(&mut m, ms(500));
    assert!(m.timeouts() >= 2);
    assert_eq!(m.plc(bus.now), link::Plc::Silent);
}

#[test]
fn a_refused_write_takes_the_battery_down_and_it_connects_again_later() {
    let mut m = master(Some(awkward()));
    let mut refusing = awkward_device();
    refusing.refuse = Some(1014);
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, refusing)]);
    bus.run(&mut m, ms(150));
    assert_eq!(
        m.state(Who::Battery),
        Some(State::Down(Fault::Exception(
            1014,
            ExceptionCode::IllegalDataValue
        )))
    );
    // Nothing after the refused write was sent.
    let battery = bus.to(BATTERY);
    assert_eq!(battery.last().unwrap().written(), Some(1014));
    assert_eq!(m.timeouts(), 0, "a refusal is no timeout");
    let down_at = battery.last().unwrap().at;
    bus.run(&mut m, ms(1500));
    // Connected again from the start: the enable first.
    let again: Vec<&Sent> = bus
        .to(BATTERY)
        .into_iter()
        .filter(|s| s.at > down_at)
        .collect();
    assert!(again[0].at.saturating_duration_since(down_at) >= PROBE_AFTER);
    assert_eq!(again[0].written(), Some(1011));
    assert_eq!(m.state(Who::Battery), Some(State::Up));
    assert!(m.battery(bus.now).is_some());
}

#[test]
fn a_battery_without_a_register_the_map_needs_goes_down() {
    let mut m = master(Some(sunspec()));
    let mut device = sunspec_device();
    device.registers.remove(&40296);
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, device)]);
    bus.run(&mut m, ms(350));
    assert_eq!(
        m.state(Who::Battery),
        Some(State::Down(Fault::Exception(
            40296,
            ExceptionCode::IllegalDataAddress
        )))
    );
    assert_eq!(m.battery(bus.now), None);
    // The PLC goes on every cycle.
    assert_eq!(
        bus.to(PLC).iter().filter(|s| s.written().is_some()).count(),
        4
    );
}

#[test]
fn a_scale_factor_the_profile_cant_use_takes_the_battery_down() {
    let mut m = master(Some(sunspec()));
    let mut device = sunspec_device();
    device.registers.insert(40186, 7);
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, device)]);
    bus.run(&mut m, ms(100));
    assert!(matches!(
        m.state(Who::Battery),
        Some(State::Down(Fault::Profile(ResolveError::OutOfRange { .. })))
    ));
    // No setup write went to a battery it couldn't scale.
    assert!(bus.device(BATTERY).writes.is_empty());
}

#[test]
fn a_reading_that_isnt_a_value_takes_the_battery_down() {
    let mut m = master(Some(sunspec()));
    let mut device = sunspec_device();
    // SunSpec's "not implemented" for an int16.
    device.registers.insert(40080, 0x8000);
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, device)]);
    bus.run(&mut m, ms(350));
    assert_eq!(
        m.state(Who::Battery),
        Some(State::Down(Fault::Unreadable(Unreadable {
            address: 40080
        })))
    );
    assert_eq!(m.battery(bus.now), None);
}

#[test]
fn a_state_block_the_map_doesnt_allow_takes_the_plc_down() {
    let mut m = Master::new(config(), Some(PLC), None, Instant::ZERO).unwrap();
    let mut device = plc_device();
    device.registers.insert(plc::STATE_BLOCK + 2, 2);
    let mut bus = Bus::new(FORMAT, [(PLC, device)]);
    bus.run(&mut m, ms(50));
    assert_eq!(
        m.state(Who::Plc),
        Some(State::Down(Fault::Odd(Odd {
            address: 18,
            value: 2
        })))
    );
    assert_eq!(m.plc(bus.now), link::Plc::Silent);
}

#[test]
fn a_reply_that_doesnt_answer_the_request_is_a_fault_and_strays_are_ignored() {
    let mut m = Master::new(config(), Some(PLC), None, Instant::ZERO).unwrap();
    let mut out = [0; MAX_FRAME];
    // Nothing asked: a stray.
    m.received(PLC, &[0x10, 0, 0, 0, 1], Instant::ZERO);
    assert_eq!(m.strays(), 1);
    let Action::Send(_) = m.poll(Instant::ZERO, &Command::default(), &mut out) else {
        panic!("the heartbeat goes first");
    };
    // Another unit's frame: a stray, and still waiting.
    m.received(9, &[0x10, 0, 0, 0, 1], ms(5));
    assert_eq!(m.strays(), 2);
    assert!(matches!(
        m.poll(ms(5), &Command::default(), &mut out),
        Action::Wait(_)
    ));
    // The write echoed as two registers, not one.
    m.received(PLC, &[0x10, 0, 0, 0, 2], ms(6));
    assert_eq!(
        m.state(Who::Plc),
        Some(State::Down(Fault::Protocol(
            governor_modbus::Error::Mismatch
        )))
    );
    assert_eq!(m.timeouts(), 0);
}

#[test]
fn readings_count_only_while_they_are_fresh() {
    let mut m = master(Some(awkward()));
    let mut bus = Bus::new(FORMAT, [(PLC, plc_device()), (BATTERY, awkward_device())]);
    bus.run(&mut m, ms(300));
    assert!(m.soc(bus.now).is_some());
    for d in bus.devices.values_mut() {
        d.silent = true;
    }
    let last = bus.now;
    bus.run(&mut m, last.saturating_add(FRESH));
    // The last reading may be up to a cycle old when the slaves went quiet.
    assert!(m.soc(bus.now).is_none() || m.soc(last.saturating_add(FRESH)).is_some());
    bus.run(
        &mut m,
        last.saturating_add(FRESH + Duration::from_millis(200)),
    );
    assert_eq!(m.soc(bus.now), None);
    assert_eq!(m.battery(bus.now), None);
    assert_eq!(m.plc(bus.now), link::Plc::Silent);
}

#[test]
fn no_plc_on_the_bus_reads_as_absent() {
    let mut m = Master::new(config(), None, Some((BATTERY, awkward())), Instant::ZERO).unwrap();
    let mut bus = Bus::new(FORMAT, [(BATTERY, awkward_device())]);
    bus.run(&mut m, ms(300));
    assert_eq!(m.plc(bus.now), link::Plc::Absent);
    assert_eq!(m.state(Who::Plc), None);
    assert!(m.battery(bus.now).is_some());
}

#[test]
fn a_bus_the_node_cant_run_safely_is_refused() {
    let both = |p: u8, b: u8| Master::new(config(), Some(p), Some((b, awkward())), Instant::ZERO);
    assert_eq!(both(1, 1).err(), Some(Refused::SameUnit(1)));
    assert_eq!(both(0, 2).err(), Some(Refused::Unit(0)));
    assert_eq!(both(1, 248).err(), Some(Refused::Unit(248)));
    assert!(both(1, 247).is_ok());
    // A timeout shorter than the state block's reply takes at 19200.
    let mut short = config();
    short.timeout = Duration::from_millis(9);
    assert!(matches!(
        Master::new(short, Some(PLC), None, Instant::ZERO).err(),
        Some(Refused::TimeoutTooShort { .. })
    ));
    // 9600 baud with a 200 ms timeout: a slow bus and slow giving up.
    let mut slow = Config::new(Format::rtu(9_600));
    slow.timeout = Duration::from_millis(200);
    let refused = Master::new(slow, Some(PLC), Some((BATTERY, awkward())), Instant::ZERO).err();
    let Some(Refused::OverBudget {
        budget,
        heartbeat_timeout,
    }) = refused
    else {
        panic!("{refused:?}");
    };
    assert!(budget.worst().saturating_mul(2) > heartbeat_timeout);
    // The same bus with a 3 s heartbeat timeout fits the budget, but the
    // PLC could see the heartbeat jump.
    let mut patient = slow;
    patient.heartbeat_timeout = Duration::from_secs(3);
    let refused = Master::new(
        patient,
        Some(PLC),
        Some((BATTERY, awkward())),
        Instant::ZERO,
    )
    .err();
    let Some(Refused::PlcJump { steps }) = refused else {
        panic!("{refused:?}");
    };
    assert!(steps > PLC_MAX_STEP);
    // Without the PLC there is no jump to see.
    assert!(Master::new(patient, None, Some((BATTERY, awkward())), Instant::ZERO).is_ok());
}

#[test]
fn the_plc_sees_at_most_its_largest_beat_at_the_defaults_and_at_the_budgets_limit() {
    assert_eq!(plc_steps_between(Duration::ZERO), 11);
    // The defaults' worst cycle, the PLC and a SunSpec battery both
    // silent, is over 400 ms.
    assert_eq!(
        plc_steps_between(master(Some(sunspec())).budget().worst()),
        15
    );
    // Two worst cycles fill the 1 s heartbeat timeout at most, so the
    // worst cycle the budget lets through is 500 ms: 15 steps and the one
    // under way.
    assert_eq!(plc_steps_between(Duration::from_millis(500)), PLC_MAX_STEP);
    assert_eq!(
        plc_steps_between(Duration::from_millis(600)),
        PLC_MAX_STEP + 1
    );
}

#[test]
fn the_budget_at_the_defaults_fits_the_heartbeat_and_the_default_lease() {
    let m = master(Some(sunspec()));
    let budget = m.budget();
    // The PLC's two exchanges and the battery's six at their widest, each
    // with two silences and the 10 ms turnaround.
    let timing = Timing::new(FORMAT);
    let exchange = |bytes: u64| {
        Duration::from_nanos(bytes * timing.char_ns + 2 * timing.inter_frame_ns)
            + Duration::from_millis(10)
    };
    // Its setpoints are int32s, two registers a write.
    let sunspec_write = exchange(13 + 8);
    let sunspec_read = exchange(8 + 7);
    assert_eq!(
        budget.wire,
        exchange(11 + 8) + exchange(8 + 13) + sunspec_write.max(sunspec_read) * 6
    );
    // Two tries each, two slaves.
    assert_eq!(budget.lost, Duration::from_millis(200));
    assert!(budget.worst() < Duration::from_millis(500));
    assert!(budget.fits_lease(Duration::from_secs(6)));
    assert!(!budget.fits_lease(Duration::from_secs(1)));
    // 8N1, as the Opta has it, is a shorter character, so a shorter cycle.
    let mut opta = config();
    opta.wire = Wire::Rtu(Format {
        parity: Parity::None,
        ..FORMAT
    });
    let opta = Master::new(opta, Some(PLC), Some((BATTERY, sunspec())), Instant::ZERO).unwrap();
    assert!(opta.budget().wire < budget.wire);
}

fn tcp_master(battery: Option<Profile>) -> Master {
    Master::new(
        Config::tcp(),
        Some(PLC),
        battery.map(|p| (BATTERY, p)),
        Instant::ZERO,
    )
    .unwrap()
}

#[test]
fn over_tcp_a_cycle_asks_what_it_asks_on_the_bus_each_on_its_slaves_connection() {
    let devices = || [(PLC, plc_device()), (BATTERY, sunspec_device())];
    let mut rtu = master(Some(sunspec()));
    let mut bus = Bus::new(FORMAT, devices());
    bus.run(&mut rtu, ms(1000));
    let mut tcp = tcp_master(Some(sunspec()));
    let mut net = Bus::tcp(devices());
    net.run(&mut tcp, ms(1000));
    // Bus::run checks each request against sending_to.
    let asked = |b: &Bus| -> Vec<(u8, Vec<u8>)> {
        b.sent.iter().map(|s| (s.unit, s.pdu.clone())).collect()
    };
    assert!(net.sent.len() > 50);
    assert_eq!(asked(&net), asked(&bus));
    for (n, s) in net.sent.iter().enumerate() {
        assert_eq!(s.transaction, Some(n as u16));
    }
    assert!(matches!(tcp.plc(net.now), link::Plc::Fresh(_)));
    assert!(tcp.battery(net.now).is_some());
    assert_eq!((tcp.timeouts(), tcp.strays()), (0, 0));
}

#[test]
fn over_tcp_a_late_reply_is_a_stray_and_not_taken_for_the_next_requests() {
    let mut m = Master::new(Config::tcp(), Some(PLC), None, Instant::ZERO).unwrap();
    let mut out = [0; MAX_FRAME];
    let command = Command::default();
    let send = |m: &mut Master, at: Instant, out: &mut [u8; MAX_FRAME]| {
        let Action::Send(len) = m.poll(at, &command, out) else {
            panic!("a request at {at:?}");
        };
        let (header, pdu) = tcp::split(&out[..len]).unwrap();
        (header, pdu.to_vec())
    };
    let (first, heartbeat) = send(&mut m, Instant::ZERO, &mut out);
    assert_eq!(
        first,
        tcp::Header {
            transaction: 0,
            unit: PLC
        }
    );
    assert_eq!(m.sending_to(), Some(Who::Plc));
    // No reply within the timeout: the retry, under a new transaction.
    let timeout = Config::tcp().timeout;
    let (retry, again) = send(&mut m, Instant::ZERO.saturating_add(timeout), &mut out);
    assert_eq!(retry.transaction, 1);
    assert_eq!(again, heartbeat);
    // The first reply comes after all. It answers the same request, but it
    // isn't the retry's: a stray, and the retry still waits.
    let echo = heartbeat[..5].to_vec();
    m.received_tcp(Who::Plc, first, &echo, ms(55));
    assert_eq!(m.strays(), 1);
    assert!(matches!(
        m.poll(ms(55), &command, &mut out),
        Action::Wait(_)
    ));
    // The retry's reply on the battery's connection is a stray too.
    m.received_tcp(Who::Battery, retry, &echo, ms(56));
    assert_eq!(m.strays(), 2);
    // On the PLC's, it's the answer, and the state block comes next.
    m.received_tcp(Who::Plc, retry, &echo, ms(57));
    let (next, read) = send(&mut m, ms(57), &mut out);
    assert_eq!(next.transaction, 2);
    assert_eq!(read[0], 3);
    assert_eq!((m.timeouts(), m.strays()), (1, 2));
    assert_eq!(m.state(Who::Plc), Some(State::Up));
}

#[test]
fn over_tcp_the_budget_is_the_turnaround_allowance_and_the_timeouts() {
    let budget = tcp_master(Some(sunspec())).budget();
    // Two PLC exchanges and six battery ones at the 10 ms allowance.
    assert_eq!(budget.wire, Duration::from_millis(80));
    assert_eq!(budget.lost, Duration::from_millis(200));
    assert!(budget.wire < master(Some(sunspec())).budget().wire);
    // No timeout is too short for the bytes: there are none to count.
    let mut quick = Config::tcp();
    quick.timeout = Duration::from_millis(1);
    assert!(Master::new(quick, Some(PLC), Some((BATTERY, sunspec())), Instant::ZERO).is_ok());
}

/// The awkward profile or SunSpec, at random.
fn either() -> impl Strategy<Value = (bool, Device)> {
    any::<bool>().prop_map(|s| {
        if s {
            (true, sunspec_device())
        } else {
            (false, awkward_device())
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever the battery does (answer slowly, lose replies, refuse, go
    /// silent and come back), no cycle runs past the budget, and the PLC,
    /// answering, never goes longer than its heartbeat timeout between
    /// beats.
    #[test]
    fn a_misbehaving_battery_never_stretches_a_cycle_past_the_budget(
        (sunspec, mut device) in either(),
        turnaround_us in 0_u64..=10_000,
        plc_turnaround_us in 0_u64..=10_000,
        lose in proptest::collection::vec(0_usize..120, 0..40),
        silences in proptest::collection::vec((0_u64..3000, 0_u64..1500), 0..4),
        refuse in proptest::option::of(prop_oneof![Just(1014_u16), Just(40249), Just(1011)]),
        tcp in any::<bool>(),
    ) {
        let profile = if sunspec { super::tests::sunspec() } else { awkward() };
        device.turnaround = Duration::from_micros(turnaround_us);
        device.lose = lose;
        device.refuse = refuse;
        let mut plc = plc_device();
        plc.turnaround = Duration::from_micros(plc_turnaround_us);
        let (mut m, mut bus) = if tcp {
            (tcp_master(Some(profile)), Bus::tcp([(PLC, plc), (BATTERY, device)]))
        } else {
            (master(Some(profile)), Bus::new(FORMAT, [(PLC, plc), (BATTERY, device)]))
        };
        let budget = m.budget();
        let mut cycles = Vec::new();
        let mut silences = silences;
        silences.sort();
        let mut t = 0;
        while t < 4000 {
            t += 50;
            let silent = silences.iter().any(|&(from, len)| t >= from && t < from + len);
            bus.device(BATTERY).silent = silent;
            bus.run(&mut m, ms(t));
            cycles.extend(m.cycle_time());
        }
        for c in &cycles {
            prop_assert!(*c <= budget.worst(), "{c:?} past {budget:?}");
        }
        let beats: Vec<Instant> = bus
            .to(PLC)
            .iter()
            .filter(|s| s.written().is_some())
            .map(|s| s.at)
            .collect();
        prop_assert!(beats.len() > 20);
        for w in beats.windows(2) {
            let gap = w[1].saturating_duration_since(w[0]);
            prop_assert!(gap <= budget.worst().saturating_mul(2), "{gap:?}");
            prop_assert!(gap <= config().heartbeat_timeout);
        }
        prop_assert_eq!(m.state(Who::Plc), Some(State::Up));
    }

    /// Whatever the slaves lose, the master never sends while a request is
    /// still waiting for its reply or its timeout, and every request is
    /// one the register map allows.
    #[test]
    fn the_master_asks_one_thing_at_a_time_and_only_what_the_map_allows(
        lose_plc in proptest::collection::vec(0_usize..60, 0..20),
        lose_battery in proptest::collection::vec(0_usize..120, 0..40),
        tcp in any::<bool>(),
    ) {
        let mut plc = plc_device();
        plc.lose = lose_plc;
        let mut battery = awkward_device();
        battery.lose = lose_battery;
        let (mut m, mut bus) = if tcp {
            (tcp_master(Some(awkward())), Bus::tcp([(PLC, plc), (BATTERY, battery)]))
        } else {
            (master(Some(awkward())), Bus::new(FORMAT, [(PLC, plc), (BATTERY, battery)]))
        };
        bus.run(&mut m, ms(3000));
        prop_assert_eq!(bus.late, 0);
        let timing = Timing::new(FORMAT);
        for w in bus.sent.windows(2) {
            let gap = w[1].at.saturating_duration_since(w[0].at);
            if tcp {
                // Each request its own transaction, one after another.
                prop_assert_eq!(w[1].transaction, w[0].transaction.map(|t| t.wrapping_add(1)));
            } else {
                let len = (w[0].pdu.len() + 3) as u64;
                prop_assert!(gap >= Duration::from_nanos(len * timing.char_ns + timing.inter_frame_ns));
            }
        }
        for s in &bus.sent {
            let allowed = match s.unit {
                PLC => match s.function() {
                    16 => s.address() == plc::HEARTBEAT,
                    3 => s.address() == plc::STATE_BLOCK,
                    _ => false,
                },
                BATTERY => (1000..1018).contains(&s.address()),
                _ => false,
            };
            prop_assert!(allowed, "{s:?}");
        }
    }
}
