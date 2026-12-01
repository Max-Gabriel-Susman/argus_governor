//! The setpoints the host holds, and the four commands that step them.
//!
//! | Command | Step | Range |
//! | --- | --- | --- |
//! | `real-up`: discharge more | +500 W | to 5 kW discharging |
//! | `real-down`: discharge less, then charge | -500 W | to 5 kW charging |
//! | `reactive-up`: inject | +550 var | to 2.2 kvar injecting |
//! | `reactive-down`: absorb | -550 var | to 2.2 kvar absorbing |
//!
//! The two setpoints also share the bench inverter's 5 kVA rating, and real
//! power comes first, the same rule as the core's dispatch: a real step cuts
//! the held reactive setpoint back to what the rating leaves beside the new
//! real one, and a reactive step stops at what it leaves. A step a limit cuts
//! short goes as far as the limit; a command a limit stops entirely is
//! refused and changes nothing. Each command is one step, and the opposite
//! command undoes it unless a limit cut it, so a stray command costs one step.
//!
//! Pure: no I/O and no clock, so the rules can be tested on their own.

use std::fmt;

/// How far `real-up` and `real-down` step real power.
pub const REAL_STEP_W: i32 = 500;
/// The most real power either way, discharging or charging.
pub const REAL_LIMIT_W: i32 = 5_000;
/// How far `reactive-up` and `reactive-down` step reactive power.
pub const REACTIVE_STEP_VAR: i32 = 550;
/// The most reactive power either way, injecting or absorbing.
pub const REACTIVE_LIMIT_VAR: i32 = 2_200;
/// The inverter's apparent-power rating: real and reactive power together,
/// the square root of the sum of their squares, never exceed it.
pub const RATING_VA: i32 = 5_000;

/// One operator command to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    RealUp,
    RealDown,
    ReactiveUp,
    ReactiveDown,
}

impl Command {
    pub const ALL: [Self; 4] = [
        Self::RealUp,
        Self::RealDown,
        Self::ReactiveUp,
        Self::ReactiveDown,
    ];

    /// The command's name, as it's sent on the command port.
    pub fn name(self) -> &'static str {
        match self {
            Self::RealUp => "real-up",
            Self::RealDown => "real-down",
            Self::ReactiveUp => "reactive-up",
            Self::ReactiveDown => "reactive-down",
        }
    }

    /// The command with this name, if there is one.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.name() == name)
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The setpoints the host holds, always within the ranges and the rating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    setpoint_w: i32,
    setpoint_var: i32,
}

/// Why a command changed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Real power is at the end of its range, this way.
    RealAtLimit(i32),
    /// Reactive power is at the end of its range, this way.
    ReactiveAtLimit(i32),
    /// The rating leaves no more reactive power beside the real setpoint.
    NoRoom { setpoint_w: i32 },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::RealAtLimit(w) if w > 0 => write!(f, "real power is at its limit, {w} W"),
            Self::RealAtLimit(w) => write!(f, "real power is at its limit, {w} W, charging"),
            Self::ReactiveAtLimit(var) => write!(f, "reactive power is at its limit, {var} var"),
            Self::NoRoom { setpoint_w } => write!(
                f,
                "the {RATING_VA} VA rating leaves no more reactive power beside {setpoint_w} W"
            ),
        }
    }
}

impl Held {
    /// Starting setpoints, if they're within the ranges and the rating.
    pub fn new(setpoint_w: i32, setpoint_var: i32) -> Result<Self, String> {
        if !(-REAL_LIMIT_W..=REAL_LIMIT_W).contains(&setpoint_w) {
            return Err(format!(
                "{setpoint_w} W is outside the range, {REAL_LIMIT_W} W either way"
            ));
        }
        if !(-REACTIVE_LIMIT_VAR..=REACTIVE_LIMIT_VAR).contains(&setpoint_var) {
            return Err(format!(
                "{setpoint_var} var is outside the range, {REACTIVE_LIMIT_VAR} var either way"
            ));
        }
        let room = reactive_room_var(setpoint_w);
        if setpoint_var.abs() > room {
            return Err(format!(
                "{setpoint_w} W and {setpoint_var} var exceed the {RATING_VA} VA rating, \
                 which leaves {room} var beside {setpoint_w} W"
            ));
        }
        Ok(Self {
            setpoint_w,
            setpoint_var,
        })
    }

    pub fn setpoint_w(self) -> i32 {
        self.setpoint_w
    }

    pub fn setpoint_var(self) -> i32 {
        self.setpoint_var
    }

    /// The setpoints after `command`, or why it changed nothing.
    pub fn step(self, command: Command) -> Result<Self, Refused> {
        match command {
            Command::RealUp | Command::RealDown => {
                let (step, limit) = match command {
                    Command::RealUp => (REAL_STEP_W, REAL_LIMIT_W),
                    _ => (-REAL_STEP_W, -REAL_LIMIT_W),
                };
                let setpoint_w = (self.setpoint_w + step).clamp(-REAL_LIMIT_W, REAL_LIMIT_W);
                if setpoint_w == self.setpoint_w {
                    return Err(Refused::RealAtLimit(limit));
                }
                // Real power first: reactive power keeps its sign and gives
                // up whatever the rating no longer leaves it.
                let room = reactive_room_var(setpoint_w);
                Ok(Self {
                    setpoint_w,
                    setpoint_var: self.setpoint_var.clamp(-room, room),
                })
            }
            Command::ReactiveUp | Command::ReactiveDown => {
                let room = reactive_room_var(self.setpoint_w);
                let step = match command {
                    Command::ReactiveUp => REACTIVE_STEP_VAR,
                    _ => -REACTIVE_STEP_VAR,
                };
                let setpoint_var = (self.setpoint_var + step).clamp(-room, room);
                if setpoint_var == self.setpoint_var {
                    return Err(if room < REACTIVE_LIMIT_VAR {
                        Refused::NoRoom {
                            setpoint_w: self.setpoint_w,
                        }
                    } else {
                        Refused::ReactiveAtLimit(step.signum() * REACTIVE_LIMIT_VAR)
                    });
                }
                Ok(Self {
                    setpoint_var,
                    ..self
                })
            }
        }
    }
}

impl fmt::Display for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} W, {} var", self.setpoint_w, self.setpoint_var)
    }
}

/// The most reactive power either way beside `setpoint_w`: the range, or
/// what the rating leaves if that's less, in whole vars rounded down. None
/// at the rating or beyond it.
pub fn reactive_room_var(setpoint_w: i32) -> i32 {
    let rating = i64::from(RATING_VA);
    let real = i64::from(setpoint_w);
    let left = (rating * rating - real * real).max(0);
    // In range: at most the rating, an i32.
    (left.isqrt() as i32).min(REACTIVE_LIMIT_VAR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use proptest::test_runner::FileFailurePersistence;

    fn held(setpoint_w: i32, setpoint_var: i32) -> Held {
        Held::new(setpoint_w, setpoint_var).unwrap()
    }

    /// The command that undoes `command`.
    fn opposite(command: Command) -> Command {
        match command {
            Command::RealUp => Command::RealDown,
            Command::RealDown => Command::RealUp,
            Command::ReactiveUp => Command::ReactiveDown,
            Command::ReactiveDown => Command::ReactiveUp,
        }
    }

    #[test]
    fn the_commands_go_by_their_names() {
        for command in Command::ALL {
            assert_eq!(Command::from_name(command.name()), Some(command));
        }
        assert_eq!(Command::RealUp.to_string(), "real-up");
        assert_eq!(Command::from_name("Real-Up"), None);
        assert_eq!(Command::from_name("real-up "), None);
    }

    #[test]
    fn each_command_steps_its_own_setpoint_by_one_step() {
        let start = held(1000, 550);
        assert_eq!(start.step(Command::RealUp), Ok(held(1500, 550)));
        assert_eq!(start.step(Command::RealDown), Ok(held(500, 550)));
        assert_eq!(start.step(Command::ReactiveUp), Ok(held(1000, 1100)));
        assert_eq!(start.step(Command::ReactiveDown), Ok(held(1000, 0)));
    }

    #[test]
    fn real_power_steps_down_through_0_w_into_charging() {
        let mut setpoint = held(500, 0);
        for expected in [0, -500, -1000] {
            setpoint = setpoint.step(Command::RealDown).unwrap();
            assert_eq!(setpoint.setpoint_w(), expected);
        }
    }

    #[test]
    fn real_power_stops_at_5_kw_either_way() {
        assert_eq!(held(4800, 0).step(Command::RealUp), Ok(held(5000, 0)));
        assert_eq!(
            held(5000, 0).step(Command::RealUp),
            Err(Refused::RealAtLimit(5000))
        );
        assert_eq!(held(-4800, 0).step(Command::RealDown), Ok(held(-5000, 0)));
        assert_eq!(
            held(-5000, 0).step(Command::RealDown),
            Err(Refused::RealAtLimit(-5000))
        );
        // A limit one way doesn't stop the other.
        assert_eq!(held(5000, 0).step(Command::RealDown), Ok(held(4500, 0)));
    }

    #[test]
    fn reactive_power_stops_at_2_2_kvar_either_way() {
        assert_eq!(held(0, 1650).step(Command::ReactiveUp), Ok(held(0, 2200)));
        assert_eq!(
            held(0, 2200).step(Command::ReactiveUp),
            Err(Refused::ReactiveAtLimit(2200))
        );
        assert_eq!(
            held(0, -2000).step(Command::ReactiveDown),
            Ok(held(0, -2200))
        );
        assert_eq!(
            held(0, -2200).step(Command::ReactiveDown),
            Err(Refused::ReactiveAtLimit(-2200))
        );
    }

    #[test]
    fn a_real_step_cuts_reactive_power_back_to_what_the_rating_leaves() {
        // 4500 W leaves 2179 var (2179.4, rounded down).
        assert_eq!(held(4000, 2200).step(Command::RealUp), Ok(held(4500, 2179)));
        assert_eq!(
            held(-4000, -2200).step(Command::RealDown),
            Ok(held(-4500, -2179))
        );
        // The rating itself leaves none.
        assert_eq!(held(4500, -2179).step(Command::RealUp), Ok(held(5000, 0)));
        // Stepping back doesn't give the vars back: a limit cut them.
        assert_eq!(held(5000, 0).step(Command::RealDown), Ok(held(4500, 0)));
    }

    #[test]
    fn a_reactive_step_stops_at_what_the_rating_leaves() {
        assert_eq!(
            held(4500, 1650).step(Command::ReactiveUp),
            Ok(held(4500, 2179))
        );
        assert_eq!(
            held(4500, 2179).step(Command::ReactiveUp),
            Err(Refused::NoRoom { setpoint_w: 4500 })
        );
        assert_eq!(
            held(-5000, 0).step(Command::ReactiveDown),
            Err(Refused::NoRoom { setpoint_w: -5000 })
        );
        // A reactive step never moves real power.
        assert_eq!(
            held(4500, 2179).step(Command::ReactiveDown),
            Ok(held(4500, 1629))
        );
    }

    #[test]
    fn starting_setpoints_outside_the_ranges_or_the_rating_are_refused() {
        assert!(Held::new(5000, 0).is_ok());
        assert!(Held::new(-5000, 0).is_ok());
        assert!(Held::new(0, 2200).is_ok());
        assert!(Held::new(0, -2200).is_ok());
        assert!(Held::new(4500, 2179).is_ok());
        assert!(Held::new(5001, 0).is_err());
        assert!(Held::new(-5001, 0).is_err());
        assert!(Held::new(0, 2201).is_err());
        assert!(Held::new(0, -2201).is_err());
        assert!(Held::new(4500, 2180).is_err(), "over the rating");
        assert!(Held::new(4500, -2180).is_err(), "over the rating");
    }

    #[test]
    fn the_room_for_reactive_power_is_what_the_rating_leaves() {
        // Every real setpoint in the range, against a count down from the
        // reactive limit.
        for setpoint_w in -REAL_LIMIT_W..=REAL_LIMIT_W {
            let real = i64::from(setpoint_w);
            let expected = (0..=REACTIVE_LIMIT_VAR)
                .rev()
                .find(|&var| i64::from(var).pow(2) + real * real <= i64::from(RATING_VA).pow(2))
                .unwrap();
            assert_eq!(reactive_room_var(setpoint_w), expected, "at {setpoint_w} W");
        }
        assert_eq!(reactive_room_var(i32::MAX), 0);
        assert_eq!(reactive_room_var(i32::MIN), 0);
    }

    #[test]
    fn refusals_say_why() {
        let refused = |setpoint_w, setpoint_var, command| {
            held(setpoint_w, setpoint_var)
                .step(command)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            refused(5000, 0, Command::RealUp),
            "real power is at its limit, 5000 W"
        );
        assert_eq!(
            refused(-5000, 0, Command::RealDown),
            "real power is at its limit, -5000 W, charging"
        );
        assert_eq!(
            refused(0, -2200, Command::ReactiveDown),
            "reactive power is at its limit, -2200 var"
        );
        assert_eq!(
            refused(4500, 2179, Command::ReactiveUp),
            "the 5000 VA rating leaves no more reactive power beside 4500 W"
        );
    }

    /// The table Ignition's copy of these rules is checked against.
    const STEP_CASES: &str = include_str!("../../../scada/scripts/step-cases.txt");

    /// One line of the table: the line number, the held setpoints, the
    /// command, the setpoints after it, and the refusal if it was refused.
    type Case = (usize, i32, i32, Command, i32, i32, Option<String>);

    fn step_cases() -> Vec<Case> {
        let mut cases = Vec::new();
        for (index, line) in STEP_CASES.lines().enumerate() {
            let number = index + 1;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split(';').collect();
            assert_eq!(fields.len(), 6, "line {number}: six fields");
            let int = |field: &str| -> i32 {
                field
                    .parse()
                    .unwrap_or_else(|e| panic!("line {number}: {field:?}: {e}"))
            };
            let command = Command::from_name(fields[2].trim())
                .unwrap_or_else(|| panic!("line {number}: no command {:?}", fields[2]));
            let refused = Some(fields[5].trim().to_string()).filter(|r| !r.is_empty());
            cases.push((
                number,
                int(fields[0]),
                int(fields[1]),
                command,
                int(fields[3]),
                int(fields[4]),
                refused,
            ));
        }
        cases
    }

    #[test]
    fn the_step_cases_table_is_what_the_rules_and_the_model_do() {
        let cases = step_cases();
        assert!(cases.len() >= 40, "the table has {} cases", cases.len());
        for (number, w, var, command, next_w, next_var, refused) in cases {
            let start = Held::new(w, var).unwrap_or_else(|e| panic!("line {number}: {e}"));
            match (start.step(command), &refused) {
                (Ok(next), None) => assert_eq!(
                    (next.setpoint_w(), next.setpoint_var()),
                    (next_w, next_var),
                    "line {number}: {command} from {start}"
                ),
                (Err(why), Some(expected)) => {
                    assert_eq!(&why.to_string(), expected, "line {number}");
                    assert_eq!(
                        (next_w, next_var),
                        (w, var),
                        "line {number}: a refusal changes nothing"
                    );
                }
                (got, _) => panic!("line {number}: {command} from {start} gave {got:?}"),
            }
            let expected = refused.is_none().then_some((next_w, next_var));
            assert_eq!(
                model_step(w, var, command),
                expected,
                "line {number}: the model"
            );
        }
    }

    #[test]
    fn the_step_cases_table_covers_every_command_and_every_kind_of_limit() {
        let cases = step_cases();
        let refusal = |w, var, command| Held::new(w, var).unwrap().step(command).err();
        for command in Command::ALL {
            assert!(
                cases.iter().any(|c| c.3 == command && c.6.is_none()),
                "{command} carried out"
            );
            assert!(
                cases.iter().any(|c| c.3 == command && c.6.is_some()),
                "{command} refused"
            );
        }
        let refusals: Vec<Refused> = cases
            .iter()
            .filter_map(|c| refusal(c.1, c.2, c.3))
            .collect();
        for kind in [
            Refused::RealAtLimit(REAL_LIMIT_W),
            Refused::RealAtLimit(-REAL_LIMIT_W),
            Refused::ReactiveAtLimit(REACTIVE_LIMIT_VAR),
            Refused::ReactiveAtLimit(-REACTIVE_LIMIT_VAR),
        ] {
            assert!(refusals.contains(&kind), "{kind:?}");
        }
        assert!(
            refusals.iter().any(|r| matches!(r, Refused::NoRoom { .. })),
            "the rating refusing a reactive step"
        );
        // Steps cut short: real power by its limit, reactive power by its
        // range and by the rating, and reactive power cut by a real step.
        let carried: Vec<&Case> = cases.iter().filter(|c| c.6.is_none()).collect();
        let real = |c: &&&Case| matches!(c.3, Command::RealUp | Command::RealDown);
        assert!(
            carried
                .iter()
                .any(|c| real(&c) && (c.4 - c.1).abs() < REAL_STEP_W)
        );
        assert!(carried.iter().any(|c| !real(&c)
            && (c.5 - c.2).abs() < REACTIVE_STEP_VAR
            && c.5.abs() == REACTIVE_LIMIT_VAR));
        assert!(carried.iter().any(|c| !real(&c)
            && (c.5 - c.2).abs() < REACTIVE_STEP_VAR
            && c.5.abs() < REACTIVE_LIMIT_VAR));
        assert!(carried.iter().any(|c| real(&c) && c.5.abs() < c.2.abs()));
    }

    // The model: the rules as plainly as they can be put, with the rating's
    // room from a floating-point square root. That's exact here: every
    // number is far below 2^52, and the root of a whole number that isn't a
    // square is never within rounding of the next whole number.

    fn model_room(setpoint_w: i32) -> i32 {
        let left = f64::from(RATING_VA).powi(2) - f64::from(setpoint_w).powi(2);
        (left.max(0.0).sqrt().floor() as i32).min(REACTIVE_LIMIT_VAR)
    }

    /// The setpoints after a command, or `None` if it changes nothing.
    fn model_step(setpoint_w: i32, setpoint_var: i32, command: Command) -> Option<(i32, i32)> {
        let (w, var) = match command {
            Command::RealUp => {
                let w = (setpoint_w + 500).min(5000);
                let room = model_room(w);
                (w, setpoint_var.signum() * setpoint_var.abs().min(room))
            }
            Command::RealDown => {
                let w = (setpoint_w - 500).max(-5000);
                let room = model_room(w);
                (w, setpoint_var.signum() * setpoint_var.abs().min(room))
            }
            Command::ReactiveUp => (setpoint_w, (setpoint_var + 550).min(model_room(setpoint_w))),
            Command::ReactiveDown => (
                setpoint_w,
                (setpoint_var - 550).max(-model_room(setpoint_w)),
            ),
        };
        ((w, var) != (setpoint_w, setpoint_var)).then_some((w, var))
    }

    fn command() -> impl Strategy<Value = Command> {
        prop_oneof![
            Just(Command::RealUp),
            Just(Command::RealDown),
            Just(Command::ReactiveUp),
            Just(Command::ReactiveDown),
        ]
    }

    /// Any held setpoints: real power anywhere in its range, and reactive
    /// power anywhere within the room beside it, its ends included.
    fn start() -> impl Strategy<Value = Held> {
        (-REAL_LIMIT_W..=REAL_LIMIT_W, 0.0..=1.0f64, any::<bool>()).prop_map(
            |(setpoint_w, share, absorb)| {
                let room = reactive_room_var(setpoint_w);
                let mut setpoint_var = (f64::from(room) * share).round() as i32;
                if absorb {
                    setpoint_var = -setpoint_var;
                }
                Held::new(setpoint_w, setpoint_var).unwrap()
            },
        )
    }

    fn config() -> ProptestConfig {
        ProptestConfig {
            cases: 2_000,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn stepping_keeps_to_the_ranges_and_the_rating_and_matches_the_model(
            start in start(),
            commands in prop::collection::vec(command(), 0..100),
        ) {
            let mut now = start;
            for command in commands {
                let (w, var) = (now.setpoint_w(), now.setpoint_var());
                let result = now.step(command);
                let expected = model_step(w, var, command);
                prop_assert_eq!(
                    result.ok().map(|next| (next.setpoint_w(), next.setpoint_var())),
                    expected,
                    "{} from {}", command, now
                );
                let Ok(next) = result else { continue };

                // Within the ranges and the rating.
                prop_assert!(next.setpoint_w().abs() <= REAL_LIMIT_W);
                prop_assert!(next.setpoint_var().abs() <= REACTIVE_LIMIT_VAR);
                let apparent = i64::from(next.setpoint_w()).pow(2)
                    + i64::from(next.setpoint_var()).pow(2);
                prop_assert!(apparent <= i64::from(RATING_VA).pow(2));

                // Its own setpoint moves one step its way, or as far as a
                // limit lets it.
                match command {
                    Command::RealUp | Command::RealDown => {
                        let step = if command == Command::RealUp { 500 } else { -500 };
                        let moved = next.setpoint_w() - w;
                        prop_assert!(
                            moved == step
                                || (moved.signum() == step.signum()
                                    && next.setpoint_w().abs() == REAL_LIMIT_W)
                        );
                        // Reactive power only ever gives way to it.
                        prop_assert!(next.setpoint_var().abs() <= var.abs());
                        prop_assert!(next.setpoint_var() * var >= 0);
                    }
                    Command::ReactiveUp | Command::ReactiveDown => {
                        let step = if command == Command::ReactiveUp { 550 } else { -550 };
                        let moved = next.setpoint_var() - var;
                        prop_assert!(
                            moved == step
                                || (moved.signum() == step.signum()
                                    && next.setpoint_var().abs() == reactive_room_var(w))
                        );
                        prop_assert_eq!(next.setpoint_w(), w, "a reactive command moved real power");
                    }
                }

                // The opposite command undoes a step no limit cut.
                let uncut = match command {
                    Command::RealUp | Command::RealDown => {
                        (next.setpoint_w() - w).abs() == REAL_STEP_W && next.setpoint_var() == var
                    }
                    Command::ReactiveUp | Command::ReactiveDown => {
                        (next.setpoint_var() - var).abs() == REACTIVE_STEP_VAR
                    }
                };
                if uncut {
                    prop_assert_eq!(next.step(opposite(command)), Ok(now));
                }
                now = next;
            }
        }
    }
}
