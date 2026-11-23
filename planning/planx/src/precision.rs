use num_integer::Integer;

use crate::RealValue;

/// Above this value, the least common multiple of the numerators is considered unknown.
///
/// This keeps the scaling factors induced by divisions reasonable and guarantees that iterative analyses terminate.
const MAX_NUMER_LCM: u64 = 1 << 20;

/// Over-approximation of the set of values that a numeric expression may take, in rational form.
///
/// It is used to determine by how much the expression should be scaled for all its values to be integers.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct NumericPrecision {
    /// All values are integer multiples of this (non-negative) unit.
    /// It is zero if the only possible value is zero (or if there is no possible value).
    /// `None` if the unit is not representable (overflow).
    unit: Option<RealValue>,
    /// Least common multiple of the (absolute value of) numerators of all non-zero values,
    /// or `None` if we have no idea.
    ///
    /// It is required to characterize the values of the inverse of the expression (e.g., when it appears as a denominator).
    numer_lcm: Option<u64>,
}
impl NumericPrecision {
    /// Precision required to represent integer number.
    pub const INTEGER: NumericPrecision = NumericPrecision {
        unit: Some(RealValue::ONE),
        numer_lcm: None,
    };

    /// Precision of an expression that has no possible values (identity element of [`Self::union`]).
    pub const EMPTY: NumericPrecision = NumericPrecision {
        unit: Some(RealValue::ZERO),
        numer_lcm: Some(1),
    };

    /// Precision required to represent the given constant.
    pub fn from_constant(value: RealValue) -> Self {
        let numer = value.numer().unsigned_abs();
        Self {
            unit: i64::try_from(numer).ok().map(|n| RealValue::new(n, value.denom())),
            // zero is ignored, as it cannot be inverted
            numer_lcm: Some(if numer == 0 { 1 } else { numer }).filter(|&n| n <= MAX_NUMER_LCM),
        }
    }

    /// Smallest positive integer `s` such that `s * v` is an integer for all possible values `v`.
    ///
    /// Returns `None` if it is not representable.
    pub fn scaling(&self) -> Option<u64> {
        self.unit.map(|u| u.denom().unsigned_abs())
    }

    /// Updates the current precision to ensure it can also represent the other one (set union).
    pub fn union(&mut self, other: NumericPrecision) {
        self.unit = gcd_units(self.unit, other.unit);
        self.numer_lcm = match (self.numer_lcm, other.numer_lcm) {
            (Some(x), Some(y)) => checked_lcm(x, y).filter(|&l| l <= MAX_NUMER_LCM),
            _ => None,
        };
    }

    /// Updates the current precision to represent the sum of a value of `self` and a value of `other`.
    pub fn combine_additive(&mut self, other: NumericPrecision) {
        self.unit = gcd_units(self.unit, other.unit);
        // we give up finding out what are the possible numerators there
        self.numer_lcm = None;
    }

    /// Updates the current precision to represent the product of a value of `self` and a value of `other`.
    pub fn combine_mul(&mut self, other: NumericPrecision) {
        self.unit = match (self.unit, other.unit) {
            (Some(x), Some(y)) => x.checked_mul(y),
            _ => None,
        };
        self.numer_lcm = match (self.numer_lcm, other.numer_lcm) {
            (Some(x), Some(y)) => x.checked_mul(y).filter(|&p| p <= MAX_NUMER_LCM),
            _ => None,
        };
    }

    /// Precision of the quotient of a value of `self` by a (non-zero) value of `denom`.
    ///
    /// Returns `None` if the values of the denominator are not sufficiently characterized.
    pub fn divide(&self, denom: &NumericPrecision) -> Option<NumericPrecision> {
        // Consider `n / d` where `n` is a multiple of `unit(n)` and `d = p/q` (in lowest terms) with `p | L`.
        // Then `n / d = (n * q) / p = (n * q * L/p) / L` is a multiple of `unit(n) / L`.
        let l = denom.numer_lcm?;
        if denom.unit == Some(RealValue::ZERO) {
            // the denominator can only be zero, the division is never defined
            return Some(Self::EMPTY);
        }
        let unit = match self.unit {
            Some(u) => i64::try_from(l)
                .ok()
                .and_then(|l| u.checked_div(RealValue::from_integer(l))),
            None => None,
        };
        // the numerator of `(n * q) / p` divides `numer(n) * q`, where `q` divides the scaling of the denominator
        let numer_lcm = match (self.numer_lcm, denom.scaling()) {
            (Some(x), Some(y)) => x.checked_mul(y).filter(|&p| p <= MAX_NUMER_LCM),
            _ => None,
        };
        Some(Self { unit, numer_lcm })
    }
}
impl Default for NumericPrecision {
    fn default() -> Self {
        Self::EMPTY
    }
}
impl From<RealValue> for NumericPrecision {
    fn from(value: RealValue) -> Self {
        Self::from_constant(value)
    }
}

/// Greatest common divisor of two non-negative units: the largest unit of which both are integer multiples.
/// Zero is the identity element.
fn gcd_units(a: Option<RealValue>, b: Option<RealValue>) -> Option<RealValue> {
    let (a, b) = (a?, b?);
    if a == RealValue::ZERO {
        return Some(b);
    }
    if b == RealValue::ZERO {
        return Some(a);
    }
    // for fractions in lowest terms: gcd(a/b, c/d) = gcd(a, c) / lcm(b, d)
    let numer = a.numer().gcd(&b.numer());
    let denom = checked_lcm(a.denom().unsigned_abs(), b.denom().unsigned_abs())?;
    Some(RealValue::new(numer, i64::try_from(denom).ok()?))
}

fn checked_lcm(x: u64, y: u64) -> Option<u64> {
    if x == 0 || y == 0 {
        return Some(0);
    }
    (x / x.gcd(&y)).checked_mul(y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(n: i64, d: i64) -> RealValue {
        RealValue::new(n, d)
    }
    fn cst(n: i64, d: i64) -> NumericPrecision {
        NumericPrecision::from_constant(r(n, d))
    }
    fn union(values: &[(i64, i64)]) -> NumericPrecision {
        let mut acc = NumericPrecision::EMPTY;
        for &(n, d) in values {
            acc.union(cst(n, d));
        }
        acc
    }

    #[test]
    fn scaling() {
        assert_eq!(cst(3, 1).scaling(), Some(1));
        assert_eq!(cst(-3, 4).scaling(), Some(4));
        assert_eq!(cst(0, 1).scaling(), Some(1));
        assert_eq!(union(&[(1, 2), (1, 3)]).scaling(), Some(6));
        assert_eq!(union(&[(1, 2), (3, 2)]).scaling(), Some(2));
        assert_eq!(NumericPrecision::EMPTY.scaling(), Some(1));
    }

    #[test]
    fn units() {
        assert_eq!(union(&[(4, 1), (6, 1)]).unit, Some(r(2, 1)));
        assert_eq!(union(&[(1, 2), (3, 4)]).unit, Some(r(1, 4)));
        assert_eq!(union(&[(0, 1), (3, 4)]).unit, Some(r(3, 4)));
        let mut prod = cst(2, 1);
        prod.combine_mul(cst(1, 2));
        assert_eq!(prod.unit, Some(r(1, 1)));
        let mut sum = cst(1, 2);
        sum.combine_additive(cst(1, 3));
        assert_eq!(sum.unit, Some(r(1, 6)));
        assert_eq!(sum.numer_lcm, None);
    }

    #[test]
    fn division() {
        // x / 2 with x integer
        assert_eq!(NumericPrecision::INTEGER.divide(&cst(2, 1)).unwrap().scaling(), Some(2));
        // (2 * x) / 2 with x integer
        let mut two_x = cst(2, 1);
        two_x.combine_mul(NumericPrecision::INTEGER);
        assert_eq!(two_x.divide(&cst(2, 1)).unwrap().scaling(), Some(1));
        // x / y with y in {2, 3}
        let y = union(&[(2, 1), (3, 1)]);
        assert_eq!(NumericPrecision::INTEGER.divide(&y).unwrap().scaling(), Some(6));
        // 7 / y with y in {1/2, 3/2}  -> {14, 14/3}
        let y = union(&[(1, 2), (3, 2)]);
        assert_eq!(cst(7, 1).divide(&y).unwrap().scaling(), Some(3));
        // denominator with unknown values
        assert_eq!(NumericPrecision::INTEGER.divide(&NumericPrecision::INTEGER), None);
        // division by zero only
        assert_eq!(cst(7, 1).divide(&cst(0, 1)), Some(NumericPrecision::EMPTY));
    }

    #[test]
    fn bounded_numerators() {
        // numerators beyond the limit are considered unknown
        let mut x = cst(1 << 15, 1);
        x.combine_mul(cst(1 << 15, 1));
        assert_eq!(x.numer_lcm, None);
        assert_eq!(NumericPrecision::INTEGER.divide(&x), None);
    }
}
