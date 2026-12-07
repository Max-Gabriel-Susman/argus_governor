//! Which kernel the loader boots: the A/B choice and the security floor,
//! with no I/O.
//!
//! A boot medium (the bench's TFTP root, or a stick) can carry two slots of
//! signed kernels and a file naming the one to try:
//!
//! ```text
//! governor/try             "a" or "b", the slot to try first
//! governor/a/kernel.elf    slot a's kernel
//! governor/a/kernel.sig    its detached signature
//! governor/a/confirmed     present once the updater has confirmed slot a
//! governor/b/...           the same for slot b
//! ```
//!
//! The loader tries the slot `try` names, then the other slot, then the
//! kernel built into the loader itself, and boots the first that is signed
//! by the node release key and at or above the security floor. A medium
//! without `try` boots the built-in kernel, under the same two checks.
//!
//! The floor is the lowest security version the node will boot. It only
//! ever rises: when the loader boots a slot the updater has confirmed, it
//! raises the floor to that kernel's security version, so no kernel below a
//! confirmed release boots again (docs/ota.md, decision 2).

use core::fmt;

use crate::signature::{Manifest, Refusal};

/// One of the two slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// The slot's directory under `governor/`.
    pub fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }
}

/// Where a kernel comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Slot(Slot),
    /// The kernel built into the loader's own image.
    BuiltIn,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Slot(s) => write!(f, "slot {}", s.name()),
            Self::BuiltIn => write!(f, "the built-in kernel"),
        }
    }
}

/// What the medium's `governor/try` file says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Try {
    /// There's no such file: the medium has no slots.
    Absent,
    /// It names a slot.
    Slot(Slot),
    /// It holds something else, or couldn't be read whole.
    Unreadable,
}

/// Reads the `try` file: one slot's name, with or without a line ending.
pub fn parse_try(file: &[u8]) -> Try {
    let name = file
        .strip_suffix(b"\n")
        .map(|f| f.strip_suffix(b"\r").unwrap_or(f))
        .unwrap_or(file);
    match name {
        b"a" => Try::Slot(Slot::A),
        b"b" => Try::Slot(Slot::B),
        _ => Try::Unreadable,
    }
}

/// The kernels to try, in order. An unreadable `try` file still leaves
/// both slots to try, in a fixed order, so a damaged file costs the choice,
/// not the boot.
pub fn order(t: Try) -> &'static [Source] {
    use Slot::{A, B};
    use Source::{BuiltIn, Slot as S};
    match t {
        Try::Absent => &[BuiltIn],
        Try::Slot(A) | Try::Unreadable => &[S(A), S(B), BuiltIn],
        Try::Slot(B) => &[S(B), S(A), BuiltIn],
    }
}

/// What the loader found for one candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked {
    pub source: Source,
    pub outcome: Outcome,
    /// Whether the updater has confirmed this slot (`confirmed` beside it).
    /// Always false for the built-in kernel.
    pub confirmed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The kernel or its signature isn't on the medium, or couldn't be read.
    Missing,
    /// The signature was refused.
    Refused(Refusal),
    /// The signature holds, by the node release key.
    Verified(Manifest),
}

/// Whether a candidate may boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Boots(Manifest),
    Missing,
    Refused(Refusal),
    /// Signed, but below the floor.
    BelowFloor {
        security_version: u32,
        floor: u32,
    },
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boots(m) => write!(
                f,
                "boots: version {}, security version {}",
                m.version(),
                m.security_version
            ),
            Self::Missing => write!(f, "not there"),
            Self::Refused(r) => write!(f, "refused: {r}"),
            Self::BelowFloor {
                security_version,
                floor,
            } => write!(
                f,
                "refused: security version {security_version} is below the floor, {floor}"
            ),
        }
    }
}

pub fn verdict(floor: u32, checked: &Checked) -> Verdict {
    match checked.outcome {
        Outcome::Missing => Verdict::Missing,
        Outcome::Refused(r) => Verdict::Refused(r),
        Outcome::Verified(m) if m.security_version < floor => Verdict::BelowFloor {
            security_version: m.security_version,
            floor,
        },
        Outcome::Verified(m) => Verdict::Boots(m),
    }
}

/// The floor to keep once `chosen` boots: raised to its security version
/// when it's a confirmed slot above the floor, otherwise unchanged.
pub fn floor_after(floor: u32, chosen: &Checked) -> u32 {
    match (chosen.source, chosen.outcome) {
        (Source::Slot(_), Outcome::Verified(m)) if chosen.confirmed => {
            floor.max(m.security_version)
        }
        _ => floor,
    }
}

/// Whether `chosen` boots on trial: a slot the updater hasn't confirmed.
/// The loader arms the node's watchdog before it jumps to such a kernel, for
/// [`TRIAL_WATCHDOG_S`] seconds, so one that never takes the watchdog over (a kernel
/// that hangs before its node starts, or never starts it) is reset, and the
/// updater's rollback can take effect. A confirmed slot or the built-in
/// kernel boots without it, as a bench build that only boots and halts must.
pub fn on_trial(chosen: &Checked) -> bool {
    matches!(chosen.source, Source::Slot(_)) && !chosen.confirmed
}

/// The watchdog's timeout for a kernel on trial: far longer than a kernel
/// takes to arm the watchdog itself, which sets its own.
pub const TRIAL_WATCHDOG_S: u8 = 60;

/// The whole choice, for candidates already checked in [`order`]: which one
/// boots, if any, and the floor afterwards. The loader stops checking at the
/// first that boots, so it needn't fetch the rest.
pub fn decide(floor: u32, checked: &[Checked]) -> (Option<usize>, u32) {
    for (i, c) in checked.iter().enumerate() {
        if let Verdict::Boots(_) = verdict(floor, c) {
            return (Some(i), floor_after(floor, c));
        }
    }
    (None, floor)
}

/// The floor's UEFI variable: its name, the vendor GUID it's under (this
/// project's own, 2996c15f-c67d-4495-ab64-7606d0930020) and its attributes.
pub mod variable {
    /// The variable's name.
    pub const NAME: &str = "GovernorSecurityFloor";
    /// The vendor GUID, as text.
    pub const GUID: &str = "2996c15f-c67d-4495-ab64-7606d0930020";
    /// EFI_VARIABLE_NON_VOLATILE.
    pub const NON_VOLATILE: u32 = 0x1;
    /// EFI_VARIABLE_BOOTSERVICE_ACCESS.
    pub const BOOTSERVICE_ACCESS: u32 = 0x2;
    /// EFI_VARIABLE_RUNTIME_ACCESS.
    pub const RUNTIME_ACCESS: u32 = 0x4;
    /// What the loader writes: kept across power cycles, and visible only
    /// while boot services run, so nothing that runs after the handoff (the
    /// kernel, or an OS booted another day) can read or change it.
    pub const ATTRIBUTES: u32 = NON_VOLATILE | BOOTSERVICE_ACCESS;
}

/// What the floor variable says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Floor {
    /// The floor to use.
    At(u32),
    /// The variable has runtime access, so something after a handoff made
    /// it: an OS on the box, before this loader had ever run there (once
    /// the loader has made it, nothing at runtime can make another of that
    /// name). Its value can't be trusted, and it can only have been made
    /// where the floor was still 0, so the loader deletes it and starts
    /// again from 0.
    Untrusted,
    /// Boot-services code wrote something that isn't a floor. Nothing
    /// boots until it's cleared by hand (docs/signed-boot.md), since any
    /// floor the loader picked could be a downgrade.
    Damaged,
}

/// Reads the floor from the variable's attributes and data. None for a
/// variable that doesn't exist yet: the floor is then 0.
pub fn read_floor(found: Option<(u32, &[u8])>) -> Floor {
    let Some((attributes, data)) = found else {
        return Floor::At(0);
    };
    if attributes & variable::RUNTIME_ACCESS != 0 {
        return Floor::Untrusted;
    }
    if attributes != variable::ATTRIBUTES {
        return Floor::Damaged;
    }
    match <[u8; 4]>::try_from(data) {
        Ok(bytes) => Floor::At(u32::from_le_bytes(bytes)),
        Err(_) => Floor::Damaged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::Manifest;
    use proptest::prelude::*;
    use std::vec::Vec;

    fn verified(sv: u32) -> Outcome {
        Outcome::Verified(Manifest::new("v", sv, 1).unwrap())
    }

    fn slot(s: Slot, outcome: Outcome, confirmed: bool) -> Checked {
        Checked {
            source: Source::Slot(s),
            outcome,
            confirmed,
        }
    }

    fn builtin(outcome: Outcome) -> Checked {
        Checked {
            source: Source::BuiltIn,
            outcome,
            confirmed: false,
        }
    }

    #[test]
    fn the_try_file_names_one_slot() {
        assert_eq!(parse_try(b"a"), Try::Slot(Slot::A));
        assert_eq!(parse_try(b"b\n"), Try::Slot(Slot::B));
        assert_eq!(parse_try(b"b\r\n"), Try::Slot(Slot::B));
        assert_eq!(parse_try(b""), Try::Unreadable);
        assert_eq!(parse_try(b"c"), Try::Unreadable);
        assert_eq!(parse_try(b"ab"), Try::Unreadable);
        assert_eq!(parse_try(b"a\n\n"), Try::Unreadable);
        assert_eq!(parse_try(b"A"), Try::Unreadable);
    }

    #[test]
    fn the_slot_to_try_goes_first_then_the_other_then_the_built_in_kernel() {
        let (a, b) = (Source::Slot(Slot::A), Source::Slot(Slot::B));
        assert_eq!(order(Try::Absent), &[Source::BuiltIn]);
        assert_eq!(order(Try::Slot(Slot::B)), &[b, a, Source::BuiltIn]);
        assert_eq!(order(Try::Slot(Slot::A)), &[a, b, Source::BuiltIn]);
        assert_eq!(order(Try::Unreadable), order(Try::Slot(Slot::A)));
    }

    #[test]
    fn a_bad_slot_falls_back_to_the_other() {
        let checked = [
            slot(Slot::B, Outcome::Refused(Refusal::Signature), false),
            slot(Slot::A, verified(2), true),
        ];
        assert_eq!(decide(2, &checked), (Some(1), 2));
    }

    #[test]
    fn booting_a_confirmed_slot_raises_the_floor_and_an_unconfirmed_one_doesnt() {
        assert_eq!(decide(1, &[slot(Slot::A, verified(4), true)]), (Some(0), 4));
        assert_eq!(
            decide(1, &[slot(Slot::A, verified(4), false)]),
            (Some(0), 1)
        );
        // Never lowered, even by a confirmed slot below it.
        assert_eq!(floor_after(5, &slot(Slot::A, verified(4), true)), 5);
        // The built-in kernel never raises it: nothing confirms it.
        let mut b = builtin(verified(9));
        b.confirmed = true;
        assert_eq!(decide(1, &[b]), (Some(0), 1));
    }

    #[test]
    fn only_an_unconfirmed_slot_boots_on_trial() {
        assert!(on_trial(&slot(Slot::A, verified(2), false)));
        assert!(on_trial(&slot(Slot::B, verified(2), false)));
        assert!(!on_trial(&slot(Slot::A, verified(2), true)));
        assert!(!on_trial(&builtin(verified(1))));
    }

    #[test]
    fn below_the_floor_never_boots_however_it_is_signed() {
        let checked = [
            slot(Slot::A, verified(1), true),
            slot(Slot::B, verified(2), true),
            builtin(verified(0)),
        ];
        assert_eq!(decide(3, &checked), (None, 3));
        assert_eq!(
            verdict(3, &checked[0]),
            Verdict::BelowFloor {
                security_version: 1,
                floor: 3
            }
        );
    }

    #[test]
    fn the_floor_variable() {
        use variable::*;
        assert_eq!(read_floor(None), Floor::At(0));
        assert_eq!(
            read_floor(Some((ATTRIBUTES, &7_u32.to_le_bytes()))),
            Floor::At(7)
        );
        assert_eq!(
            read_floor(Some((ATTRIBUTES | RUNTIME_ACCESS, &0_u32.to_le_bytes()))),
            Floor::Untrusted
        );
        assert_eq!(read_floor(Some((ATTRIBUTES, &[1, 2, 3]))), Floor::Damaged);
        assert_eq!(
            read_floor(Some((BOOTSERVICE_ACCESS, &[1, 0, 0, 0]))),
            Floor::Damaged
        );
        // Authenticated-write and other bits aren't what the loader writes.
        assert_eq!(
            read_floor(Some((ATTRIBUTES | 0x20, &[1, 0, 0, 0]))),
            Floor::Damaged
        );
    }

    fn any_outcome() -> impl Strategy<Value = Outcome> {
        prop_oneof![
            Just(Outcome::Missing),
            Just(Outcome::Refused(Refusal::Signature)),
            Just(Outcome::Refused(Refusal::OtherKey)),
            (0..6_u32).prop_map(verified),
        ]
    }

    proptest! {
        #[test]
        fn the_choice_keeps_its_promises(
            floor in 0..6_u32,
            t in prop_oneof![
                Just(Try::Absent),
                Just(Try::Slot(Slot::A)),
                Just(Try::Slot(Slot::B)),
                Just(Try::Unreadable)
            ],
            outcomes in proptest::collection::vec((any_outcome(), any::<bool>()), 3),
        ) {
            let checked: Vec<Checked> = order(t)
                .iter()
                .zip(&outcomes)
                .map(|(&source, &(outcome, confirmed))| Checked {
                    source,
                    outcome,
                    confirmed: confirmed && source != Source::BuiltIn,
                })
                .collect();
            let (boot, after) = decide(floor, &checked);
            // The floor never goes down.
            prop_assert!(after >= floor);
            match boot {
                Some(i) => {
                    // What boots is signed and at or above the floor...
                    let Outcome::Verified(m) = checked[i].outcome else {
                        return Err(TestCaseError::fail("booted an unverified kernel"));
                    };
                    prop_assert!(m.security_version >= floor);
                    // ...and is the first such in order.
                    for c in &checked[..i] {
                        prop_assert!(!matches!(verdict(floor, c), Verdict::Boots(_)));
                    }
                    // The floor rises only to a confirmed slot's version.
                    if after > floor {
                        prop_assert!(checked[i].confirmed);
                        prop_assert_eq!(after, m.security_version);
                    }
                }
                None => {
                    prop_assert_eq!(after, floor);
                    for c in &checked {
                        prop_assert!(!matches!(verdict(floor, c), Verdict::Boots(_)));
                    }
                }
            }
        }
    }
}
