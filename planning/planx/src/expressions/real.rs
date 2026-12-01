use std::{
    fmt::{Debug, Display},
    ops::{Add, DivAssign, Mul, MulAssign, Neg, Sub},
    str::FromStr,
};

use num_rational::Rational64;
use num_traits::{CheckedAdd, CheckedDiv, CheckedMul, ToPrimitive};
use smallvec::{SmallVec, smallvec};

/// A real-numbered value, internally represented as a rational.
///
/// It mostly exist to hide implementation details from the underlying implementation (that may change in the future)
/// and customize the parsing and printing.
#[derive(Copy, Clone, Hash, PartialEq, PartialOrd, Ord, Eq)]
pub struct RealValue(Rational64);

impl RealValue {
    pub const ZERO: RealValue = RealValue(Rational64::ZERO);
    pub const ONE: RealValue = RealValue(Rational64::ONE);

    pub fn new(numer: i64, denom: i64) -> Self {
        RealValue(Rational64::new(numer, denom))
    }

    pub fn from_integer(int: i64) -> Self {
        RealValue(Rational64::from_integer(int))
    }
    pub fn is_integer(&self) -> bool {
        self.0.is_integer()
    }

    pub fn as_integer(&self) -> Option<i64> {
        self.is_integer().then_some(self.numer())
    }

    pub fn numer(&self) -> i64 {
        *self.0.numer()
    }
    pub fn denom(&self) -> i64 {
        *self.0.denom()
    }

    /// Sum, or `None` on overflow.
    pub fn checked_add(self, other: RealValue) -> Option<RealValue> {
        self.0.checked_add(&other.0).map(RealValue)
    }
    /// Product, or `None` on overflow.
    pub fn checked_mul(self, other: RealValue) -> Option<RealValue> {
        self.0.checked_mul(&other.0).map(RealValue)
    }
    /// Quotient, or `None` on overflow or division by zero.
    pub fn checked_div(self, other: RealValue) -> Option<RealValue> {
        self.0.checked_div(&other.0).map(RealValue)
    }

    pub fn to_f64(self) -> Option<f64> {
        self.0.to_f64()
    }

    /// Returns true if the value can be written exactly as a decimal number,
    /// i.e., if the prime factors of its denominator are only 2 and 5.
    pub fn is_decimal(&self) -> bool {
        let mut denom = self.denom();
        while denom % 2 == 0 {
            denom /= 2;
        }
        while denom % 5 == 0 {
            denom /= 5;
        }
        denom == 1
    }

    /// Returns the closest value with at most `decimals` digits after the decimal point
    /// (ties are rounded up, so the rounding is monotone: `a <= b` implies `round(a) <= round(b)`).
    ///
    /// Returns `None` if the result is not representable (overflow).
    pub fn round_to_decimals(self, decimals: u32) -> Option<RealValue> {
        let scale = 10i128.checked_pow(decimals)?;
        let numer = (self.numer() as i128).checked_mul(scale)?;
        let denom = self.denom() as i128; // always strictly positive
        let floor = numer.div_euclid(denom);
        let rem = numer.rem_euclid(denom);
        let rounded = if 2 * rem >= denom { floor + 1 } else { floor };
        Some(RealValue::new(i64::try_from(rounded).ok()?, i64::try_from(scale).ok()?))
    }
}
impl Display for RealValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut numer = self.numer();
        let mut denom = self.denom();

        if denom == 1 {
            // happy fast path: just an integer
            return write!(f, "{numer}");
        }

        // that's a rational, we can represent it with a decimal point if the denominator
        // is composed only of 2 and 5 factors
        let mut num_2_factors = 0;
        let mut num_5_factors = 0;
        while denom % 2 == 0 {
            denom /= 2;
            num_2_factors += 1;
        }
        while denom % 5 == 0 {
            denom /= 5;
            num_5_factors += 1;
        }
        if denom != 1 {
            // denominator's decomposition includes factor that are neither 2 nor 5
            // cannot be represented as a decimal number, print it as a rational
            return write!(f, "{}", self.0);
        }
        // we have only 2 and 5 factors
        while num_2_factors < num_5_factors {
            // more 5 than 2, multiply by 2
            num_2_factors += 1;
            numer *= 2;
        }
        while num_5_factors < num_2_factors {
            // more 2 than 5, multiply by 5
            num_5_factors += 1;
            numer *= 5;
        }

        debug_assert_eq!(num_2_factors, num_5_factors);
        debug_assert_eq!(self, &RealValue::new(numer, 10i64.pow(num_5_factors)));

        let mut post_dot_digits = num_2_factors as i32;

        // write the digits's ASCII code in reverse order here
        let mut digits: SmallVec<[u8; 30]> = smallvec![];

        let positive = numer > 0;
        numer = numer.abs();

        // continue until we have written the dot, to write the leading zeros of values smaller than 0.1 (e.g. `0.002`)
        while numer > 0 || post_dot_digits > 0 {
            let digit = (numer % 10) as u8;
            numer /= 10;
            digits.push(b'0' + digit); // digit 0 is 48 in ASCII
            post_dot_digits -= 1;
            if post_dot_digits == 0 {
                digits.push(b'.');
                if numer == 0 {
                    digits.push(b'0'); // add 0 if we have nothing on the integer part
                }
            }
        }
        if !positive {
            digits.push(b'-');
        }

        for ascii_digit in digits.into_iter().rev() {
            write!(f, "{}", ascii_digit as char)?;
        }
        Ok(())
    }
}

impl Debug for RealValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}
impl<T> MulAssign<T> for RealValue
where
    Rational64: MulAssign<T>,
{
    fn mul_assign(&mut self, rhs: T) {
        self.0 *= rhs
    }
}

impl<T> DivAssign<T> for RealValue
where
    Rational64: DivAssign<T>,
{
    fn div_assign(&mut self, rhs: T) {
        self.0 /= rhs
    }
}

impl Neg for RealValue {
    type Output = RealValue;

    fn neg(self) -> Self::Output {
        RealValue(-self.0)
    }
}

impl Sub for RealValue {
    type Output = RealValue;

    fn sub(self, rhs: Self) -> Self::Output {
        RealValue(self.0 - rhs.0)
    }
}

impl Add for RealValue {
    type Output = RealValue;

    fn add(self, rhs: Self) -> Self::Output {
        RealValue(self.0 + rhs.0)
    }
}

impl Mul for RealValue {
    type Output = RealValue;

    fn mul(self, rhs: Self) -> Self::Output {
        RealValue(self.0 * rhs.0)
    }
}
impl Mul<i64> for RealValue {
    type Output = RealValue;

    fn mul(self, rhs: i64) -> Self::Output {
        RealValue(self.0 * rhs)
    }
}
impl Mul<RealValue> for i64 {
    type Output = RealValue;

    fn mul(self, rhs: RealValue) -> Self::Output {
        rhs * self
    }
}

impl From<i64> for RealValue {
    fn from(value: i64) -> Self {
        RealValue(value.into())
    }
}

impl FromStr for RealValue {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // TODO: this is a very practical implementation but brings a dependency on `regex` just for this function
        num_rational_parse::RationalParse::from_str_flex(s)
            .map(RealValue)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod test {
    use std::str::FromStr;

    use crate::expressions::real::RealValue;

    fn check(numer: i64, denom: i64) {
        let r = RealValue::new(numer, denom);
        let serialized = r.to_string();
        println!("{} / {} => {}", r.numer(), r.denom(), serialized);
        let deserialized = RealValue::from_str(&serialized).unwrap();

        assert_eq!(
            r, deserialized,
            "{numer} / {denom} fails round trip. String : {serialized}"
        );
    }

    #[test]
    fn printing() {
        check(2, 5);
        check(232, 10);
        check(0, 12);
        check(-1, 1);
        check(-10, 100);
        check(123, 1212);
        check(-123, 1212);
        check(1, 500);
        check(1, 20);
        check(-3, 1000);
        check(100001, 1000);
    }

    #[test]
    fn printing_small_values() {
        let s = |numer: i64, denom: i64| RealValue::new(numer, denom).to_string();
        assert_eq!(s(1, 500), "0.002");
        assert_eq!(s(1, 20), "0.05");
        assert_eq!(s(1, 10), "0.1");
        assert_eq!(s(-3, 1000), "-0.003");
        assert_eq!(s(100001, 1000), "100.001");
        assert_eq!(s(232, 10), "23.2");
        assert_eq!(s(-1, 10), "-0.1");
    }

    #[test]
    fn decimals() {
        let r = RealValue::new;
        assert!(r(3, 1).is_decimal());
        assert!(r(1, 500).is_decimal());
        assert!(r(-3, 40).is_decimal());
        assert!(!r(1, 3).is_decimal());
        assert!(!r(1615, 36).is_decimal());
        assert!(!r(-11, 9).is_decimal());
    }

    #[test]
    fn rounding_to_decimals() {
        let r = RealValue::new;
        let round = |numer, denom, decimals| r(numer, denom).round_to_decimals(decimals).unwrap();
        assert_eq!(round(1, 3, 3), r(333, 1000));
        assert_eq!(round(2, 3, 3), r(667, 1000));
        assert_eq!(round(1615, 36, 9), r(44_861_111_111, 1_000_000_000));
        assert_eq!(round(-1, 3, 3), r(-333, 1000));
        assert_eq!(round(-2, 3, 3), r(-667, 1000));
        // ties are rounded up
        assert_eq!(round(1, 2, 0), r(1, 1));
        assert_eq!(round(-1, 2, 0), r(0, 1));
        // decimal values with few enough digits are unchanged
        assert_eq!(round(1, 500, 9), r(1, 500));
        assert_eq!(round(7, 1, 0), r(7, 1));
        assert_eq!(round(0, 1, 5), r(0, 1));
        // the result is printed exactly
        assert_eq!(round(1615, 36, 9).to_string(), "44.861111111");
        // overflow
        assert!(r(i64::MAX, 3).round_to_decimals(9).is_none());
        assert!(r(1, 3).round_to_decimals(19).is_none());
    }

    #[test]
    fn rounding_is_monotone() {
        let values: Vec<RealValue> = (-60..=60)
            .flat_map(|n| [3, 7, 9, 12, 36, 72].map(|d| RealValue::new(n, d)))
            .collect();
        for decimals in 0..4 {
            for &a in &values {
                for &b in &values {
                    if a <= b {
                        assert!(a.round_to_decimals(decimals).unwrap() <= b.round_to_decimals(decimals).unwrap());
                    }
                }
            }
        }
    }
}
