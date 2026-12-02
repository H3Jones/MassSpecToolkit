/// Module for handling ions in mass spectrometry
///
use std::num::NonZeroU8;

use crate::formula::Formula;

/// Ion charge. A zero magnitude is represented only by [`Charge::Neutral`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Charge {
    Positive(NonZeroU8),
    Negative(NonZeroU8),
    Neutral,
}

impl Charge {
    /// Returns a positive charge, or `None` for a zero magnitude.
    pub const fn positive(magnitude: u8) -> Option<Self> {
        match NonZeroU8::new(magnitude) {
            Some(magnitude) => Some(Self::Positive(magnitude)),
            None => None,
        }
    }

    /// Returns a negative charge, or `None` for a zero magnitude.
    pub const fn negative(magnitude: u8) -> Option<Self> {
        match NonZeroU8::new(magnitude) {
            Some(magnitude) => Some(Self::Negative(magnitude)),
            None => None,
        }
    }

    /// Returns the unsigned charge magnitude; zero for [`Charge::Neutral`].
    pub const fn magnitude(&self) -> u8 {
        match self {
            Self::Positive(magnitude) | Self::Negative(magnitude) => magnitude.get(),
            Self::Neutral => 0,
        }
    }
}

impl TryFrom<i32> for Charge {
    type Error = &'static str;

    fn try_from(charge: i32) -> Result<Self, Self::Error> {
        let magnitude = u8::try_from(charge.unsigned_abs())
            .map_err(|_| "charge magnitude cannot exceed 255")?;
        Ok(match NonZeroU8::new(magnitude) {
            None => Self::Neutral,
            Some(magnitude) if charge > 0 => Self::Positive(magnitude),
            Some(magnitude) => Self::Negative(magnitude),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ion {
    formula: Formula,
    charge: Charge,
}

impl Ion {
    pub fn new(formula: Formula, charge: Charge) -> Self {
        Self { formula, charge }
    }

    pub fn formula(&self) -> &Formula {
        &self.formula
    }

    pub fn charge(&self) -> &Charge {
        &self.charge
    }

    pub fn mass(&self) -> f64 {
        let base_mass = self.formula.mass();
        let electrons = f64::from(self.charge.magnitude()) * crate::ELECTRON_MASS;
        match self.charge {
            Charge::Positive(_) => base_mass - electrons,
            Charge::Negative(_) => base_mass + electrons,
            Charge::Neutral => base_mass,
        }
    }

    pub fn mass_to_charge(&self) -> f64 {
        self.mass() / f64::from(self.charge.magnitude().max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::H2O_MASS;

    #[test]
    fn converts_signed_values_to_charge_types() {
        assert_eq!(Charge::try_from(2), Ok(Charge::positive(2).unwrap()));
        assert_eq!(Charge::try_from(-2), Ok(Charge::negative(2).unwrap()));
        assert_eq!(Charge::try_from(0), Ok(Charge::Neutral));
        assert_eq!(Charge::positive(0), None);
        assert_eq!(Charge::negative(0), None);
    }

    #[test]
    fn rejects_charge_magnitudes_above_supported_range() {
        assert!(Charge::try_from(256).is_err());
        assert!(Charge::try_from(-256).is_err());
        assert!(Charge::try_from(i32::MIN).is_err());
    }

    #[test]
    fn test_ion_mass() {
        let formula = Formula::parse("H2O").unwrap();
        let ion = Ion::new(formula, Charge::positive(1).unwrap());
        assert_eq!(ion.mass(), H2O_MASS - crate::ELECTRON_MASS);
    }

    #[test]
    fn test_mass_to_charge() {
        let formula = Formula::parse("H2O").unwrap();
        let ion = Ion::new(formula, Charge::positive(1).unwrap());
        assert_eq!(
            ion.mass_to_charge(),
            (H2O_MASS - crate::ELECTRON_MASS) / 1.0
        );
    }
}
