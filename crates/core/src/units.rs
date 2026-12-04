//! The units the core works in.

/// Power at the battery's terminals, in watts. Positive discharges the
/// battery into the site; negative charges it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Watts(pub i32);

impl Watts {
    pub const ZERO: Self = Self(0);
}

/// Reactive power at the inverter's terminals, in vars. Positive injects
/// reactive power into the site, which raises its voltage; negative absorbs
/// it, which lowers it. Losses aside, it moves no energy in or out of the
/// battery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Vars(pub i32);

impl Vars {
    pub const ZERO: Self = Self(0);
}

/// A battery's state of charge, in tenths of a percent: 0 is empty, 1000 is
/// full.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Soc(u16);

impl Soc {
    pub const EMPTY: Self = Self(0);
    pub const FULL: Self = Self(1000);

    /// Values above 1000 count as full.
    pub const fn from_permille(permille: u16) -> Self {
        if permille > 1000 {
            Self::FULL
        } else {
            Self(permille)
        }
    }

    pub const fn permille(self) -> u16 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_soc_over_1000_permille_reads_as_full_and_any_other_as_given() {
        assert_eq!(Soc::from_permille(1_001), Soc::FULL);
        assert_eq!(Soc::from_permille(u16::MAX), Soc::FULL);
        assert_eq!(Soc::from_permille(1_000).permille(), 1_000);
        assert_eq!(Soc::from_permille(537).permille(), 537);
        assert_eq!(Soc::from_permille(0), Soc::EMPTY);
    }
}
