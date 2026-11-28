//! The units the core works in.

/// Power at the battery's terminals, in watts. Positive discharges the
/// battery into the site; negative charges it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Watts(pub i32);

impl Watts {
    pub const ZERO: Self = Self(0);
}
