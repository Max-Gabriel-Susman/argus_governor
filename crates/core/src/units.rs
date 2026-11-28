//! The units the core works in.

/// Power at the battery's terminals, in watts. Positive discharges the
/// battery into the site; negative charges it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Watts(pub i32);

impl Watts {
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
