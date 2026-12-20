//! Exact numbers with digits after the point, such as 12.34.

use std::{cmp::Ordering, fmt};

/// The most digits that a number can have, before and after the point together.
pub const MAX_DIGITS: u8 = 18;

/// The first number that has too many digits.
const LIMIT: i128 = power(MAX_DIGITS as u32);

/// A number of at most `MAX_DIGITS` digits. It remembers how many of them are after the
/// point, so 1.5 and 1.50 are shown differently. `compare` finds them equal, but `==` does
/// not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decimal {
    /// The number without the point: 1234 for 12.34.
    digits: i64,
    /// How many of the digits are after the point.
    scale: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rounding {
    /// To the closest number, and away from zero if two are equally close.
    Nearest,
    /// To the next smaller number.
    Down,
    /// To the next larger number.
    Up,
}

const fn power(exponent: u32) -> i128 {
    10_i128.pow(exponent)
}

impl Decimal {
    /// `scale` must not be above `MAX_DIGITS`.
    pub fn new(digits: i64, scale: u8) -> Self {
        debug_assert!(scale <= MAX_DIGITS);
        Self { digits, scale }
    }

    pub fn digits(self) -> i64 {
        self.digits
    }

    pub fn scale(self) -> u8 {
        self.scale
    }

    /// Returns `None` if this has too many digits. Zeros at the end are left out if they are
    /// what is too much.
    fn fit(mut digits: i128, mut scale: u32) -> Option<Self> {
        while scale > 0
            && (scale > u32::from(MAX_DIGITS) || digits.abs() >= LIMIT)
            && digits % 10 == 0
        {
            (digits, scale) = (digits / 10, scale - 1);
        }
        let is_fitting = scale <= u32::from(MAX_DIGITS) && digits.abs() < LIMIT;
        is_fitting.then(|| Self::new(digits as i64, scale as u8))
    }

    /// Reads a number such as `12.34` or `-1.5e3`, if all of its digits can be kept.
    pub fn parse_exact(text: &str) -> Option<Self> {
        let number = Number::parse(text)?;
        let scale = number.scale.max(0);
        if number.is_cut || scale > 38 {
            return None;
        }
        Self::fit(
            number.at_scale(scale as u8, Rounding::Nearest),
            scale as u32,
        )
    }

    /// Returns the digits of a number with this scale, however many these are.
    pub fn parse(text: &str, scale: u8) -> Option<i128> {
        Some(Number::parse(text)?.at_scale(scale, Rounding::Nearest))
    }

    /// Returns the closest number that fits. A real stands for the shortest number that is
    /// closer to it than to any other real, so 0.1 gives exactly that.
    pub fn from_real(value: f64) -> Option<Self> {
        let number = Number::from_real(value)?;
        let most = number.scale.clamp(0, MAX_DIGITS.into()) as u8;
        (0..=most).rev().find_map(|scale| {
            let digits = number.at_scale(scale, Rounding::Nearest);
            (digits.abs() < LIMIT).then(|| Self::new(digits as i64, scale))
        })
    }

    /// Returns the digits of what `from_real` says that a real stands for, or `None` for NaN.
    pub fn round_real(value: f64, scale: u8, rounding: Rounding) -> Option<i128> {
        Some(Number::from_real(value)?.at_scale(scale, rounding))
    }

    pub fn to_real(self) -> f64 {
        // Both are exact then, so the result is only rounded once.
        if self.digits.unsigned_abs() < 1 << 53 {
            return self.digits as f64 / power(self.scale.into()) as f64;
        }
        self.to_string().parse().expect("is a number")
    }

    /// Returns the digits that the number has with another scale, however many these are.
    pub fn at_scale(self, scale: u8, rounding: Rounding) -> i128 {
        self.number().at_scale(scale, rounding)
    }

    /// Returns the same number with another scale, or `None` if this would change it.
    pub fn with_scale(self, scale: u8) -> Option<Self> {
        if scale == self.scale {
            return Some(self);
        }
        let digits = i64::try_from(self.at_scale(scale, Rounding::Down)).ok()?;
        let changed = Self::new(digits, scale);
        changed.compare(self).is_eq().then_some(changed)
    }

    /// Returns the same number without zeros at the end.
    pub fn shortest(mut self) -> Self {
        while self.scale > 0 && self.digits % 10 == 0 {
            (self.digits, self.scale) = (self.digits / 10, self.scale - 1);
        }
        self
    }

    fn number(self) -> Number {
        Number {
            digits: self.digits.into(),
            scale: self.scale.into(),
            is_cut: false,
        }
    }

    pub fn compare(self, other: Self) -> Ordering {
        let (left, right, _) = aligned(self, other);
        left.cmp(&right)
    }

    /// Compares with what `from_real` says that a real stands for.
    pub fn compare_real(self, other: f64) -> Ordering {
        let close = self.to_real();
        // Rounding never moves a number past another one, but can make them equal.
        if close < other || other.is_nan() {
            return Ordering::Less;
        }
        if close > other {
            return Ordering::Greater;
        }
        let Some(number) = Number::from_real(other) else {
            return Ordering::Equal;
        };
        let digits = self.at_scale(MAX_DIGITS, Rounding::Down);
        let order = digits.cmp(&number.at_scale(MAX_DIGITS, Rounding::Down));
        let is_rounded = number.at_scale(MAX_DIGITS, Rounding::Up)
            != number.at_scale(MAX_DIGITS, Rounding::Down);
        order.then(match is_rounded {
            true => Ordering::Less,
            false => Ordering::Equal,
        })
    }

    pub fn negated(self) -> Option<Self> {
        Some(Self::new(self.digits.checked_neg()?, self.scale))
    }

    pub fn absolute(self) -> Option<Self> {
        Some(Self::new(self.digits.checked_abs()?, self.scale))
    }

    /// Like `fit`, but if there are too many digits, the last ones after the point are rounded
    /// away. At least `LEAST_SCALE` of them must be left.
    fn rounded(digits: i128, scale: u32) -> Option<Self> {
        Self::fit(digits, scale).or_else(|| {
            let scales = (LEAST_SCALE.into()..scale).rev();
            scales.into_iter().find_map(|wanted| {
                let factor = power(scale - wanted);
                let digits = divide_rounded(digits, factor, Rounding::Nearest);
                Self::fit(digits, wanted)
            })
        })
    }

    /// These return `None` if the result has too many digits, even without some of those
    /// after the point.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        let (left, right, scale) = aligned(self, other);
        Self::rounded(left + right, scale.into())
    }

    pub fn checked_subtract(self, other: Self) -> Option<Self> {
        let (left, right, scale) = aligned(self, other);
        Self::rounded(left - right, scale.into())
    }

    pub fn checked_multiply(self, other: Self) -> Option<Self> {
        let digits = i128::from(self.digits) * i128::from(other.digits);
        Self::rounded(digits, u32::from(self.scale) + u32::from(other.scale))
    }

    /// `other` must not be zero, also for `divide`.
    pub fn checked_remainder(self, other: Self) -> Option<Self> {
        let (left, right, scale) = aligned(self, other);
        Self::fit(left % right, scale.into())
    }

    pub fn checked_divide(self, other: Self) -> Option<Self> {
        divide(self.digits.into(), self.scale, other)
    }
}

/// How many digits after the point a calculation keeps, if it cannot have all of them.
const LEAST_SCALE: u8 = 6;

/// Returns the digits of both with the larger one of their scales, and that scale.
fn aligned(left: Decimal, right: Decimal) -> (i128, i128, u8) {
    let scale = left.scale.max(right.scale);
    let digits = |each: Decimal| i128::from(each.digits) * power((scale - each.scale).into());
    (digits(left), digits(right), scale)
}

/// Divides a number by another one, which must not be zero. The result has at least as many
/// digits after the point as both, and at least 6. It has less if that is too many.
fn divide(digits: i128, scale: u8, by: Decimal) -> Option<Decimal> {
    let most = scale.max(by.scale).max(LEAST_SCALE);
    (0..=most).rev().find_map(|wanted| {
        // digits / 10^scale / (by / 10^by.scale) * 10^wanted
        let exponent = i32::from(wanted) + i32::from(by.scale) - i32::from(scale);
        let factor = power(exponent.unsigned_abs());
        let (above, below) = match exponent >= 0 {
            true => (digits.checked_mul(factor)?, by.digits.into()),
            false => (digits, i128::from(by.digits).checked_mul(factor)?),
        };
        let result = divide_rounded(above, below, Rounding::Nearest);
        (result.abs() < LIMIT).then(|| Decimal::new(result as i64, wanted))
    })
}

fn divide_rounded(above: i128, below: i128, rounding: Rounding) -> i128 {
    let (result, rest) = (above / below, above % below);
    let is_negative = (above < 0) != (below < 0);
    let is_away = match rounding {
        Rounding::Nearest => rest.abs() >= below.abs() - rest.abs(),
        Rounding::Down => rest != 0 && is_negative,
        Rounding::Up => rest != 0 && !is_negative,
    };
    match (is_away, is_negative) {
        (false, _) => result,
        (true, false) => result + 1,
        (true, true) => result - 1,
    }
}

/// The exact sum of many numbers.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecimalSum {
    digits: i128,
    scale: u8,
}

impl DecimalSum {
    /// If this gets too large for 128 bits, the result is too large as well, so it does not
    /// matter what it is.
    pub fn add(&mut self, value: Decimal) {
        let mut digits = i128::from(value.digits);
        match self.scale.cmp(&value.scale) {
            Ordering::Equal => {}
            Ordering::Greater => digits *= power((self.scale - value.scale).into()),
            Ordering::Less => {
                let factor = power((value.scale - self.scale).into());
                self.digits = self.digits.saturating_mul(factor);
                self.scale = value.scale;
            }
        }
        self.digits = self.digits.saturating_add(digits);
    }

    pub fn total(self) -> Option<Decimal> {
        Decimal::fit(self.digits, self.scale.into())
    }

    pub fn average(self, count: i64) -> Option<Decimal> {
        divide(self.digits, self.scale, Decimal::new(count, 0))
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.digits < 0 { "-" } else { "" };
        let (digits, scale) = (self.digits.unsigned_abs(), usize::from(self.scale));
        if scale == 0 {
            return write!(f, "{sign}{digits}");
        }
        let text = format!("{digits:0>width$}", width = scale + 1);
        let (before, after) = text.split_at(text.len() - scale);
        write!(f, "{sign}{before}.{after}")
    }
}

/// A number that can be much larger or smaller than a `Decimal`.
#[derive(Clone, Copy)]
struct Number {
    digits: i128,
    /// Negative if there are zeros before the point that are not in `digits`.
    scale: i32,
    /// There were more digits than fit in here.
    is_cut: bool,
}

/// The first number with too many digits for a `Number`. Multiplying one below it by 10 is
/// never too large.
const NUMBER_LIMIT: i128 = power(36);

impl Number {
    fn parse(text: &str) -> Option<Self> {
        let (text, exponent) = match text.split_once(['e', 'E']) {
            // Anything this large or small is the same as any other.
            Some((text, exponent)) => (text, exponent.parse::<i64>().ok()?.clamp(-999, 999)),
            None => (text, 0),
        };
        let (text, is_negative) = match text.strip_prefix(['-', '+']) {
            Some(rest) => (rest, text.starts_with('-')),
            None => (text, false),
        };
        let (mut digits, mut scale, mut is_cut) = (0_i128, 0_i32, false);
        let (mut has_digits, mut has_point) = (false, false);
        for character in text.chars() {
            if character == '.' && !has_point {
                has_point = true;
                continue;
            }
            let digit = character.to_digit(10)?;
            has_digits = true;
            if digits < NUMBER_LIMIT {
                digits = digits * 10 + i128::from(digit);
                scale = scale.saturating_add(has_point.into());
            } else {
                // This can only matter for the direction of rounding, and a digit that is
                // left out is never what decides about it.
                is_cut |= digit != 0;
                scale = scale.saturating_sub((!has_point).into());
            }
        }
        has_digits.then(|| Self {
            digits: if is_negative { -digits } else { digits },
            scale: scale.saturating_sub(exponent as i32),
            is_cut,
        })
    }

    /// Returns `None` for NaN.
    fn from_real(value: f64) -> Option<Self> {
        if value.is_nan() {
            return None;
        }
        if value.fract() == 0.0 || value.is_infinite() {
            let limit = NUMBER_LIMIT as f64;
            return Some(Self {
                digits: value.clamp(-limit, limit) as i128,
                scale: 0,
                is_cut: false,
            });
        }
        Self::parse(&format!("{value:e}"))
    }

    /// Returns the digits with this scale, or the largest number if there are too many.
    fn at_scale(self, scale: u8, rounding: Rounding) -> i128 {
        let change = i32::from(scale).saturating_sub(self.scale);
        if self.digits == 0 || change == 0 {
            return self.digits;
        }
        let factor = (change.unsigned_abs() <= 38).then(|| power(change.unsigned_abs()));
        if change > 0 {
            let digits = factor.and_then(|factor| self.digits.checked_mul(factor));
            return digits.unwrap_or(self.digits.signum() * i128::MAX);
        }
        // Dividing by anything that is much larger gives the same result.
        divide_rounded(self.digits, factor.unwrap_or(i128::MAX), rounding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Random;

    fn decimal(text: &str) -> Decimal {
        Decimal::parse_exact(text).unwrap()
    }

    fn random_decimal(random: &mut Random) -> Decimal {
        let digits = random.below(usize::MAX) as i64 >> random.below(64);
        let scale = [0, 1, 2, 4, 18][random.below(5)];
        Decimal::new(digits % LIMIT as i64, scale)
    }

    #[test]
    fn results_with_too_many_digits_are_rounded() {
        let number = |text| Decimal::parse_exact(text).unwrap();
        let (add, multiply) = (Decimal::checked_add, Decimal::checked_multiply);
        for (calculate, left, right, expected) in [
            (
                add,
                "300000.00",
                "12.34000015258789",
                Some("300012.340000152588"),
            ),
            (
                add,
                "-300000.00",
                "-12.34000015258789",
                Some("-300012.340000152588"),
            ),
            (
                add,
                "999999999999.0",
                "0.12345678",
                Some("999999999999.123457"),
            ),
            (
                add,
                "999999999999.0",
                "0.99999999",
                Some("1000000000000.00000"),
            ),
            (add, "9999999999999.0", "0.12345678", None),
            (add, "999999999999999999", "1", None),
            (
                multiply,
                "1.23456789012",
                "1.23456789012",
                Some("1.52415787531534839"),
            ),
            (
                multiply,
                "1000000.00001",
                "100000.00001",
                Some("100000000011.000000"),
            ),
            (multiply, "1234567890123.5", "1.1234567", None),
        ]
            as [(fn(Decimal, Decimal) -> Option<Decimal>, _, _, _); 9]
        {
            let result = calculate(number(left), number(right)).map(|each| each.to_string());
            assert_eq!(result.as_deref(), expected, "{left} {right}");
        }
    }

    #[test]
    fn texts_round_trip() {
        for text in [
            "0",
            "0.00",
            "-0.05",
            "12.34",
            "999999999999999999",
            "0.000000000000000001",
        ] {
            assert_eq!(decimal(text).to_string(), text);
        }
        for (text, expected) in [
            ("+1.5", "1.5"),
            (".5", "0.5"),
            ("5.", "5"),
            ("1.5e3", "1500"),
            ("12e-3", "0.012"),
            ("1.0000000000000000000000", "1.00000000000000000"),
        ] {
            assert_eq!(decimal(text).to_string(), expected, "{text}");
        }
        for text in [
            "",
            ".",
            "-",
            "1.2.3",
            "1x",
            "1e",
            "0.1234567890123456789",
            "1e18",
            "1e-19",
            "1000000000000000000000000000000000000000000000000000001",
        ] {
            assert_eq!(Decimal::parse_exact(text), None, "{text}");
        }
    }

    #[test]
    fn numbers_are_rounded_away_from_zero() {
        for (text, scale, expected) in [
            ("1.005", 2, 101),
            ("-1.005", 2, -101),
            (
                "1.00499999999999999999999999999999999999999999999999",
                2,
                100,
            ),
            ("2.5", 0, 3),
            ("1e-900", 2, 0),
            ("99.995", 2, 10_000),
            ("12", 3, 12_000),
        ] {
            assert_eq!(Decimal::parse(text, scale), Some(expected), "{text}");
        }
        assert!(Decimal::parse("1e900", 2).unwrap() >= LIMIT);
        let number = decimal("-1.25");
        assert_eq!(number.at_scale(1, Rounding::Down), -13);
        assert_eq!(number.at_scale(1, Rounding::Up), -12);
    }

    #[test]
    fn calculating_is_exact() {
        let check = |result: Option<Decimal>, expected: &str| {
            assert_eq!(
                result.map_or("too large".into(), |r| r.to_string()),
                expected
            );
        };
        check(decimal("0.1").checked_add(decimal("0.20")), "0.30");
        check(decimal("1").checked_subtract(decimal("0.07")), "0.93");
        check(
            decimal("12.50").checked_multiply(decimal("0.0825")),
            "1.031250",
        );
        check(decimal("10.00").checked_divide(decimal("3")), "3.333333");
        check(decimal("-2").checked_divide(decimal("3")), "-0.666667");
        check(
            decimal("1").checked_divide(decimal("0.00000001")),
            "100000000.00000000",
        );
        check(
            decimal("123456789012345.5").checked_divide(decimal("2")),
            "61728394506172.7500",
        );
        check(decimal("-7.5").checked_remainder(decimal("2")), "-1.5");
        check(
            decimal("999999999999999999").checked_add(decimal("1")),
            "too large",
        );
        check(
            decimal("999999999999999999").checked_add(decimal("0.1")),
            "too large",
        );
        check(
            decimal("0.000000001").checked_multiply(decimal("0.0000000001")),
            "0.000000000000000000",
        );
        check(
            decimal("500000000000000000").checked_multiply(decimal("0.10")),
            "50000000000000000.0",
        );
        let mut sum = DecimalSum::default();
        for text in ["1.5", "2.25", "-0.125"] {
            sum.add(decimal(text));
        }
        check(sum.total(), "3.625");
        check(sum.average(3), "1.208333");
    }

    #[test]
    fn the_order_is_the_same_for_all_kinds_of_numbers() {
        let mut random = Random(1);
        for _ in 0..200_000 {
            let (a, b) = (random_decimal(&mut random), random_decimal(&mut random));
            let scaled = |each: Decimal| i128::from(each.digits) * power(18 - each.scale as u32);
            assert_eq!(a.compare(b), scaled(a).cmp(&scaled(b)), "{a} {b}");
            assert_eq!(a.shortest().compare(a), Ordering::Equal);
            assert_eq!(decimal(&a.to_string()), a);

            let real = a.to_real();
            assert_eq!(real, a.to_string().parse::<f64>().unwrap(), "{a}");
            // A real has at least 15 digits.
            if a.digits.abs() < 1_000_000_000_000_000 {
                assert_eq!(a.compare_real(real), Ordering::Equal, "{a}");
                assert_eq!(
                    Decimal::from_real(real).unwrap().compare(a),
                    Ordering::Equal
                );
                let closest = Decimal::from_real(real).unwrap();
                assert_eq!(b.compare_real(real), b.compare(closest), "{b} {a}");
            }
        }
        let number = decimal("0.1");
        assert_eq!(number.compare_real(f64::NAN), Ordering::Less);
        assert_eq!(number.compare_real(f64::INFINITY), Ordering::Less);
        assert_eq!(number.compare_real(f64::NEG_INFINITY), Ordering::Greater);
        assert_eq!(number.compare_real(0.1), Ordering::Equal);
        assert_eq!(number.compare_real(0.1_f64.next_up()), Ordering::Less);
        assert_eq!(decimal("0").compare_real(5e-324), Ordering::Less);
        assert_eq!(decimal("0").compare_real(-0.0), Ordering::Equal);
    }
}
