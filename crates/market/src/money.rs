//! Checked money arithmetic: `rust_decimal` panics on overflow and on a zero
//! divisor, and a panic under a state lock poisons the engine for the
//! process's life. Every step an input can reach goes through these, and a
//! fault names the figure it was computing.
use crate::{Error, Result};
use rust_decimal::Decimal;

/// Checked money arithmetic: rust_decimal panics on overflow (and on
/// division by zero), and a panic under the state lock poisons the account
/// plane for the process's life. Every step an input can reach goes through
/// these.
pub fn add(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_add(b).ok_or(Error::Overflow { what })
}

pub fn sub(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_sub(b).ok_or(Error::Overflow { what })
}

pub fn mul(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_mul(b).ok_or(Error::Overflow { what })
}

/// Checked division: `Decimal`'s `/` panics on a zero divisor, so the
/// divisor is named when it refuses.
pub fn div(a: Decimal, b: Decimal, what: &'static str) -> Result<Decimal> {
    a.checked_div(b).ok_or(Error::DivideByZero { what })
}

/// `a / b`, or `fallback` when the divisor is zero: the sim's shape for a
/// ratio whose denominator may legitimately be absent (a position with no
/// margin, a notional with no fill, a mark not yet polled). The fallback is
/// the domain's reading of "absent" — the one place a raw `/` is allowed,
/// because the guard is right here.
pub fn ratio_or(a: Decimal, b: Decimal, fallback: Decimal) -> Decimal {
    if b.is_zero() {
        fallback
    } else {
        a / b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An overflow and a zero divisor are named faults, never panics; a
    /// ratio with an absent denominator reads its fallback.
    #[test]
    fn a_fault_names_what_it_was_computing() {
        assert_eq!(
            add(Decimal::MAX, Decimal::ONE, "position size"),
            Err(Error::Overflow {
                what: "position size"
            })
        );
        assert_eq!(
            div(Decimal::ONE, Decimal::ZERO, "entry price"),
            Err(Error::DivideByZero {
                what: "entry price"
            })
        );
        assert_eq!(
            ratio_or(Decimal::ONE, Decimal::ZERO, Decimal::TWO),
            Decimal::TWO
        );
        assert_eq!(
            ratio_or(Decimal::from(6), Decimal::from(3), Decimal::ZERO),
            Decimal::TWO
        );
    }
}
