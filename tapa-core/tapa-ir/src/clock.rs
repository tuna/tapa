//! Clock period as a typed quantity.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A clock period, held as whole picoseconds.
///
/// Every producer and consumer spells this as decimal nanoseconds: the
/// `--clock-period` flag, the device default, the HLS report, the published
/// report. Round once on input, then compare and report whole picoseconds.
/// An unmeasured task can be absent (`None`) or contribute zero.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(transparent)]
pub struct ClockPeriod(u64);

/// Why a nanosecond quantity could not become a [`ClockPeriod`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClockPeriodError {
    /// The text was not a number at all.
    #[error("clock period `{0}` is not a number")]
    NotANumber(String),
    /// The number was negative, non-finite or too large for whole picoseconds.
    #[error("clock period must be a finite, non-negative number of nanoseconds, got `{0}`")]
    OutOfRange(String),
    /// Rounding to picoseconds left no period for a target clock.
    #[error("target clock period must be greater than zero")]
    ZeroTarget,
}

impl ClockPeriod {
    /// A zero-length period: what an unmeasured task contributes.
    pub const ZERO: Self = Self(0);

    /// Build from whole picoseconds.
    #[must_use]
    pub const fn from_picoseconds(picoseconds: u64) -> Self {
        Self(picoseconds)
    }

    /// Whole picoseconds.
    #[must_use]
    pub const fn picoseconds(self) -> u64 {
        self.0
    }

    /// A measured period can be zero, a synthesis target cannot.
    pub fn require_target(self) -> Result<Self, ClockPeriodError> {
        match self {
            Self::ZERO => Err(ClockPeriodError::ZeroTarget),
            period => Ok(period),
        }
    }

    /// Nanoseconds, for vendor tools that want a float.
    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        reason = "any period a tool reports is far inside f64's exact integer range"
    )]
    pub fn nanoseconds(self) -> f64 {
        self.0 as f64 / 1000.0
    }

    /// Parse decimal nanoseconds, the form every vendor tool writes.
    pub fn from_nanoseconds_str(text: &str) -> Result<Self, ClockPeriodError> {
        let range_error = || ClockPeriodError::OutOfRange(text.to_owned());
        let number = text.trim();
        // Keep Rust's numeric syntax (including exponents) and non-finite
        // checks. A binary float cannot decide decimal ties: 2.0035 * 1000
        // lands just below 2003.5. Round from the decimal digits instead.
        let ns = number
            .parse::<f64>()
            .map_err(|_| ClockPeriodError::NotANumber(text.to_owned()))?;
        let (significand, exponent) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
        // A negative value can underflow to -0.0. Accept only a literal zero.
        if !ns.is_finite()
            || (ns.is_sign_negative() && significand.bytes().any(|b| matches!(b, b'1'..=b'9')))
        {
            return Err(range_error());
        }
        if ns == 0.0 {
            return Ok(Self::ZERO);
        }
        let exponent = exponent.parse::<isize>().map_err(|_| range_error())?;
        let significand = significand.trim_start_matches('+');
        let (whole, fraction) = significand.split_once('.').unwrap_or((significand, ""));
        let Some(places) = (whole.len() + 3).checked_add_signed(exponent) else {
            return Ok(Self::ZERO);
        };
        let mut digits = whole
            .bytes()
            .chain(fraction.bytes())
            .chain(std::iter::repeat(b'0'));
        let ps = digits
            .by_ref()
            .take(places)
            .try_fold(0_u64, |n, digit| {
                n.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
            })
            .ok_or_else(range_error)?;
        ps.checked_add(u64::from(digits.next().is_some_and(|digit| digit >= b'5')))
            .map(Self)
            .ok_or_else(range_error)
    }
}

impl fmt::Display for ClockPeriod {
    /// Decimal nanoseconds with trailing zeros trimmed: `3330` ps reads
    /// `3.33`, `4000` ps reads `4`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / 1000;
        let mut fraction = self.0 % 1000;
        if fraction == 0 {
            return write!(f, "{whole}");
        }
        let mut digits = 3;
        while fraction.is_multiple_of(10) {
            fraction /= 10;
            digits -= 1;
        }
        write!(f, "{whole}.{fraction:0digits$}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nanosecond_text_becomes_whole_picoseconds() {
        for (text, ps) in [
            ("3.33", 3330),
            (" 2.871 ", 2871),
            ("0", 0),
            ("-0e1", 0),
            ("2.0035", 2004),
            ("2.00349999999999999999", 2003),
            ("+.5005e0", 501),
            ("5e-4", 1),
            ("5e-5", 0),
        ] {
            assert_eq!(
                ClockPeriod::from_nanoseconds_str(text)
                    .unwrap()
                    .picoseconds(),
                ps,
                "{text}"
            );
        }
    }

    #[test]
    fn a_period_that_is_not_a_finite_nonnegative_number_is_rejected() {
        assert!(matches!(
            ClockPeriod::from_nanoseconds_str("abc"),
            Err(ClockPeriodError::NotANumber(_))
        ));
        for text in ["-1", "-1e-400", "NaN", "inf", "18446744073709551.6155"] {
            assert!(
                matches!(
                    ClockPeriod::from_nanoseconds_str(text),
                    Err(ClockPeriodError::OutOfRange(_))
                ),
                "{text} must be rejected"
            );
        }
    }

    /// The published report prints nanoseconds, so the round trip through
    /// picoseconds has to come back to the same reading.
    #[test]
    fn display_reads_back_as_nanoseconds() {
        for (picoseconds, text) in [
            (3330, "3.33"),
            (4000, "4"),
            (2871, "2.871"),
            (0, "0"),
            (1, "0.001"),
            (u64::MAX, "18446744073709551.615"),
        ] {
            let period = ClockPeriod::from_picoseconds(picoseconds);
            assert_eq!(period.to_string(), text);
            assert_eq!(
                ClockPeriod::from_nanoseconds_str(text).expect("reparse"),
                period
            );
        }
    }

    /// Ordering is what the report's critical path is built on.
    #[test]
    fn periods_order_by_length() {
        assert!(ClockPeriod::from_picoseconds(3330) > ClockPeriod::from_picoseconds(2871));
        assert_eq!(
            [ClockPeriod::from_picoseconds(1), ClockPeriod::ZERO]
                .into_iter()
                .max(),
            Some(ClockPeriod::from_picoseconds(1))
        );
    }

    #[test]
    fn serde_carries_bare_picoseconds() {
        let period = ClockPeriod::from_picoseconds(2871);
        let json = serde_json::to_string(&period).expect("serialize");
        assert_eq!(json, "2871");
        assert_eq!(
            serde_json::from_str::<ClockPeriod>(&json).expect("parse"),
            period
        );
    }
}
