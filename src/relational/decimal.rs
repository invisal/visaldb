//! Exact numbers with digits after the point, such as 12.34.

use std::{cmp::Ordering, fmt};

/// The most digits that a number can have, before and after the point together. With one
/// more, they and the scale would not fit into 16 bytes.
pub const MAX_DIGITS: u8 = 36;

/// Columns with at most this many digits store them like an integer.
pub const MAX_SMALL_DIGITS: u8 = 18;

/// The first number that has too many digits.
const LIMIT: i128 = power(MAX_DIGITS as u32);

/// A number of at most `MAX_DIGITS` digits. It remembers how many of them are after the
/// point, so 1.5 and 1.50 are shown differently. `compare` finds them equal, but `==` does
/// not.
///
/// The highest 121 bits are the number without the point: 1234 for 12.34. The next one is
/// for `is_free`, and the last 6 are the scale, which is how many of the digits are after
/// the point. This is packed so that it does not make every `Value` larger.
#[derive(Clone, Copy)]
#[repr(Rust, packed(8))]
pub struct Decimal(i128);

const SCALE_BITS: u32 = 6;
const FREE: i128 = 1 << SCALE_BITS;

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        // How it is stored makes no difference.
        self.0 | FREE == other.0 | FREE
    }
}

impl fmt::Debug for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Decimal({self})")
    }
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

/// The powers of ten, as calculating them takes longer than all the rest.
const POWERS: [i128; 39] = {
    let mut powers = [1; 39];
    let mut exponent = 1;
    while exponent < powers.len() {
        powers[exponent] = 10 * powers[exponent - 1];
        exponent += 1;
    }
    powers
};

#[inline]
const fn power(exponent: u32) -> i128 {
    POWERS[exponent as usize]
}

impl Decimal {
    /// The number must not have more than `MAX_DIGITS` digits, and `scale` not be above that.
    #[inline]
    pub fn new(digits: impl Into<i128>, scale: u8) -> Self {
        let digits = digits.into();
        debug_assert!(scale <= MAX_DIGITS && digits.abs() < LIMIT);
        Self(digits << (SCALE_BITS + 1) | i128::from(scale))
    }

    #[inline]
    pub fn digits(self) -> i128 {
        self.0 >> (SCALE_BITS + 1)
    }

    #[inline]
    pub fn scale(self) -> u8 {
        (self.0 & (FREE - 1)) as u8
    }

    /// Returns whether this is for a column whose numbers can have different scales, or more
    /// than `MAX_SMALL_DIGITS` digits. Rows and keys store these in another way, so all
    /// numbers of such a column must have this mark, also those to look for.
    #[inline]
    pub(super) fn is_free(self) -> bool {
        self.0 & FREE != 0
    }

    pub(super) fn as_free(self) -> Self {
        Self(self.0 | FREE)
    }

    /// Returns the digits, if this can be stored like an integer.
    #[inline]
    pub(super) fn small_digits(self) -> Option<i64> {
        let is_small = !self.is_free() && self.scale() <= MAX_SMALL_DIGITS;
        let digits = is_small.then(|| self.digits());
        digits.and_then(|digits| digits.try_into().ok())
    }

    /// Returns `None` if this has too many digits. Zeros at the end are left out if they are
    /// what is too much.
    fn fit(digits: i128, scale: u32) -> Option<Self> {
        if scale <= MAX_DIGITS.into() && digits.abs() < LIMIT {
            return Some(Self::new(digits, scale as u8));
        }
        Wide::new(digits.unsigned_abs()).reduced(digits < 0, scale, false)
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
            (digits.abs() < LIMIT).then(|| Self::new(digits, scale))
        })
    }

    /// Returns the digits of what `from_real` says that a real stands for, or `None` for NaN.
    pub fn round_real(value: f64, scale: u8, rounding: Rounding) -> Option<i128> {
        Some(Number::from_real(value)?.at_scale(scale, rounding))
    }

    pub fn to_real(self) -> f64 {
        let (digits, scale) = (self.digits(), self.scale());
        // Both are exact then, so the result is only rounded once.
        if digits.unsigned_abs() < 1 << 53 && scale <= 22 {
            return digits as f64 / power(scale.into()) as f64;
        }
        self.to_string().parse().expect("is a number")
    }

    /// Returns the digits that the number has with another scale, however many these are.
    pub fn at_scale(self, scale: u8, rounding: Rounding) -> i128 {
        self.number().at_scale(scale, rounding)
    }

    /// Returns the same number with another scale, or `None` if this would change it or give
    /// it too many digits.
    pub fn with_scale(self, scale: u8) -> Option<Self> {
        if scale == self.scale() {
            return Some(self);
        }
        let digits = self.at_scale(scale, Rounding::Down);
        if digits.unsigned_abs() >= LIMIT.unsigned_abs() {
            return None;
        }
        let changed = Self::new(digits, scale);
        changed.compare(self).is_eq().then_some(changed)
    }

    /// Returns the same number without zeros at the end.
    pub fn shortest(self) -> Self {
        let (mut digits, mut scale) = (self.digits(), self.scale());
        for count in [16, 16, 8, 4, 2, 1] {
            // Calculating with 64 bits is much faster, and nearly always enough.
            let shorter = match i64::try_from(digits) {
                _ if scale < count => None,
                Ok(small) => {
                    let factor = 10_i64.pow(count.into());
                    (small % factor == 0).then(|| (small / factor).into())
                }
                Err(_) => {
                    let factor = power(count.into());
                    (digits % factor == 0).then(|| digits / factor)
                }
            };
            if let Some(shorter) = shorter {
                (digits, scale) = (shorter, scale - count);
            }
        }
        Self::new(digits, scale)
    }

    fn number(self) -> Number {
        Number {
            digits: self.digits(),
            scale: self.scale().into(),
            is_cut: false,
        }
    }

    #[inline]
    pub fn compare(self, other: Self) -> Ordering {
        if self.scale() == other.scale() {
            return self.digits().cmp(&other.digits());
        }
        let scale = self.scale().max(other.scale());
        match (self.aligned(scale), other.aligned(scale)) {
            (Some(left), Some(right)) => left.cmp(&right),
            _ => self.number().compare(other.number()),
        }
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
        let number = Number::from_real(other);
        number.map_or(Ordering::Equal, |number| self.number().compare(number))
    }

    pub fn negated(self) -> Self {
        Self::new(-self.digits(), self.scale())
    }

    pub fn absolute(self) -> Self {
        Self::new(self.digits().abs(), self.scale())
    }

    /// Like `fit`, but if there are too many digits, the last ones after the point are rounded
    /// away. At least `LEAST_SCALE` of them must be left.
    fn rounded(digits: i128, scale: u32) -> Option<Self> {
        if scale <= MAX_DIGITS.into() && digits.abs() < LIMIT {
            return Some(Self::new(digits, scale as u8));
        }
        Wide::new(digits.unsigned_abs()).reduced(digits < 0, scale, true)
    }

    /// These return `None` if the result has too many digits, even without some of those
    /// after the point.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        let scale = self.scale().max(other.scale());
        if let (Some(left), Some(right)) = (self.aligned(scale), other.aligned(scale))
            && let Some(sum) = left.checked_add(right)
        {
            return Self::rounded(sum, scale.into());
        }
        let wide = |each: Self| {
            let factor = power((scale - each.scale()).into()).unsigned_abs();
            Wide::product(each.digits().unsigned_abs(), factor)
        };
        let (left, right) = (wide(self), wide(other));
        let (left_negative, right_negative) = (self.digits() < 0, other.digits() < 0);
        let (is_negative, sum) = match left.compare(right) {
            _ if left_negative == right_negative => (left_negative, left.plus(right)),
            Ordering::Less => (right_negative, right.minus(left)),
            _ => (left_negative, left.minus(right)),
        };
        sum.reduced(is_negative, scale.into(), true)
    }

    pub fn checked_subtract(self, other: Self) -> Option<Self> {
        self.checked_add(other.negated())
    }

    pub fn checked_multiply(self, other: Self) -> Option<Self> {
        let (left, right) = (self.digits(), other.digits());
        let scale = u32::from(self.scale()) + u32::from(other.scale());
        match left.checked_mul(right) {
            Some(product) => Self::rounded(product, scale),
            None => Wide::product(left.unsigned_abs(), right.unsigned_abs()).reduced(
                (left < 0) != (right < 0),
                scale,
                true,
            ),
        }
    }

    /// `other` must not be zero, also for `divide`.
    pub fn checked_remainder(self, other: Self) -> Option<Self> {
        let scale = self.scale().max(other.scale());
        let rest = match (self.aligned(scale), other.aligned(scale)) {
            (Some(left), Some(right)) => left % right,
            // Then `other` is larger than any number with this scale.
            (_, None) => self.digits(),
            (None, Some(right)) => {
                let added = scale - self.scale();
                (0..added).fold(self.digits() % right, |rest, _| rest * 10 % right)
            }
        };
        Self::fit(rest, scale.into())
    }

    pub fn checked_divide(self, other: Self) -> Option<Self> {
        divide(self.digits(), self.scale(), other)
    }

    /// Returns the digits with a scale that is not smaller, if they fit into 128 bits.
    #[inline]
    fn aligned(self, scale: u8) -> Option<i128> {
        let digits = self.digits();
        let more = scale - self.scale();
        if more == 0 {
            return Some(digits);
        }
        let factor = power(more.into());
        // This is much faster than the check below, and nearly always enough.
        match (i64::try_from(digits), i64::try_from(factor)) {
            (Ok(digits), Ok(factor)) => Some(i128::from(digits) * i128::from(factor)),
            _ => digits.checked_mul(factor),
        }
    }

    /// Returns 16 bytes that sort like the numbers. They are the same for 1.5 and 1.50.
    pub(super) fn to_sorted_bytes(self) -> [u8; 16] {
        let number = self.shortest();
        let digits = number.digits().unsigned_abs();
        if digits == 0 {
            return (ZERO << 120).to_be_bytes();
        }
        // The number is 0.digits * 10^exponent, and the first digit is not zero.
        let count = digits.ilog10() + 1;
        let exponent = i32::from(MAX_DIGITS) + count as i32 - i32::from(number.scale());
        let digits = digits * power(u32::from(MAX_DIGITS) - count).unsigned_abs();
        let bytes = (ZERO + exponent as u128) << 120 | digits;
        match number.digits() < 0 {
            // All bits are flipped, so they sort backwards.
            true => (!bytes).to_be_bytes(),
            false => bytes.to_be_bytes(),
        }
    }

    /// Returns `None` if the bytes are not from `to_sorted_bytes`.
    pub(super) fn from_sorted_bytes(bytes: [u8; 16]) -> Option<Self> {
        let bytes = u128::from_be_bytes(bytes);
        if bytes == ZERO << 120 {
            return Some(Self::new(0, 0).as_free());
        }
        let is_negative = bytes >> 120 < ZERO;
        let bytes = if is_negative { !bytes } else { bytes };
        let exponent = (bytes >> 120) as i32 - ZERO as i32 - i32::from(MAX_DIGITS);
        let digits = (bytes & ((1 << 120) - 1)) as i128;
        let digits = if is_negative { -digits } else { digits };
        let scale = u32::try_from(i32::from(MAX_DIGITS) - exponent).ok()?;
        if digits.abs() >= LIMIT || scale > 2 * u32::from(MAX_DIGITS) {
            return None;
        }
        // The zeros at the end were only added to have all digits.
        let added = scale.saturating_sub(MAX_DIGITS.into());
        if digits % power(added) != 0 {
            return None;
        }
        let number = Self::new(digits / power(added), (scale - added) as u8);
        Some(number.shortest().as_free())
    }

    /// Returns the scale and then the digits in as few bytes as possible, little-endian. The
    /// second value is how many of the bytes are used.
    pub(super) fn to_stored_bytes(self) -> ([u8; 17], usize) {
        let digits = self.digits();
        let repeated = match digits < 0 {
            true => digits.leading_ones(),
            false => digits.leading_zeros(),
        };
        let size = (128 - repeated as usize + 1).div_ceil(8);
        let mut bytes = [0; 17];
        bytes[0] = self.scale();
        bytes[1..].copy_from_slice(&digits.to_le_bytes());
        (bytes, 1 + size)
    }

    /// Returns `None` if the bytes are not from `to_stored_bytes`.
    pub(super) fn from_stored_bytes(bytes: &[u8]) -> Option<Self> {
        let (scale, digits) = bytes.split_first()?;
        let is_negative = digits.last()? & 0x80 != 0;
        let mut all = [if is_negative { 0xff } else { 0 }; 16];
        all.get_mut(..digits.len())?.copy_from_slice(digits);
        let digits = i128::from_le_bytes(all);
        let is_valid = *scale <= MAX_DIGITS && digits.unsigned_abs() < LIMIT.unsigned_abs();
        is_valid.then(|| Self::new(digits, *scale).as_free())
    }
}

/// The first byte of zero in `to_sorted_bytes`. Larger numbers have larger ones.
const ZERO: u128 = 0x80;

/// How many digits after the point a calculation keeps, if it cannot have all of them.
const LEAST_SCALE: u8 = 6;

/// A number with 256 bits and no sign, for results that have too many digits. The lowest
/// bits come first.
#[derive(Clone, Copy)]
struct Wide([u64; 4]);

impl Wide {
    fn new(value: u128) -> Self {
        Self([value as u64, (value >> 64) as u64, 0, 0])
    }

    fn product(left: u128, right: u128) -> Self {
        let mut result = [0; 4];
        for (i, one) in [left as u64, (left >> 64) as u64].into_iter().enumerate() {
            let mut carry = 0;
            for (j, other) in [right as u64, (right >> 64) as u64].into_iter().enumerate() {
                let sum = u128::from(one) * u128::from(other) + u128::from(result[i + j]) + carry;
                result[i + j] = sum as u64;
                carry = sum >> 64;
            }
            result[i + 2] = carry as u64;
        }
        Self(result)
    }

    fn compare(self, other: Self) -> Ordering {
        self.0.iter().rev().cmp(other.0.iter().rev())
    }

    /// Numbers with at most 74 digits are never too large.
    fn plus(mut self, other: Self) -> Self {
        let mut carry = 0;
        for (one, other) in self.0.iter_mut().zip(other.0) {
            let sum = u128::from(*one) + u128::from(other) + carry;
            *one = sum as u64;
            carry = sum >> 64;
        }
        self
    }

    /// `other` must not be larger.
    fn minus(mut self, other: Self) -> Self {
        let mut borrowed = false;
        for (one, other) in self.0.iter_mut().zip(other.0) {
            let (rest, is_below) = one.overflowing_sub(other);
            let (rest, is_still_below) = rest.overflowing_sub(borrowed.into());
            (*one, borrowed) = (rest, is_below || is_still_below);
        }
        self
    }

    /// Removes the last digit and returns it.
    fn pop_digit(&mut self) -> u64 {
        let mut rest = 0;
        for part in self.0.iter_mut().rev() {
            let value = u128::from(rest) << 64 | u128::from(*part);
            (*part, rest) = ((value / 10) as u64, (value % 10) as u64);
        }
        rest
    }

    /// Removes as few digits at the end as needed, but only zeros or, if `can_round` is set,
    /// those after the first `LEAST_SCALE` after the point.
    fn reduced(mut self, is_negative: bool, mut scale: u32, can_round: bool) -> Option<Decimal> {
        let (mut last, mut is_exact) = (0, true);
        loop {
            if scale <= MAX_DIGITS.into() && self.0[2..] == [0, 0] {
                let digits = u128::from(self.0[1]) << 64 | u128::from(self.0[0]);
                // One that is half way is rounded away from zero.
                let digits = digits.saturating_add((last >= 5).into());
                if digits < LIMIT.unsigned_abs() {
                    let digits = digits as i128;
                    let digits = if is_negative { -digits } else { digits };
                    return Some(Decimal::new(digits, scale as u8));
                }
            }
            scale = scale.checked_sub(1)?;
            last = self.pop_digit();
            is_exact &= last == 0;
            if !is_exact && (!can_round || scale < LEAST_SCALE.into()) {
                return None;
            }
        }
    }
}

/// Divides a number by another one, which must not be zero. As in PostgreSQL, the result has
/// at least 16 digits that are not zeros at the start, and at least as many after the point
/// as both. It has less if that is too many.
fn divide(digits: i128, scale: u8, by: Decimal) -> Option<Decimal> {
    let is_negative = (digits < 0) != (by.digits() < 0);
    let (above, below) = (digits.unsigned_abs(), by.digits().unsigned_abs());
    let wanted = i32::from(division_scale(above, scale, below, by.scale()));
    let has_space = |digits: u128, scale: i32| {
        scale < wanted && digits < LIMIT.unsigned_abs() / 10 || scale < 0
    };
    // digits / 10^scale / (by / 10^by.scale) has this scale.
    let mut scale = i32::from(scale) - i32::from(by.scale());
    let missing = (wanted - scale) as u32;
    let (mut result, mut rest) = (above / below, above % below);
    if let Some(above) = (missing <= 38)
        .then(|| above.checked_mul(power(missing).unsigned_abs()))
        .flatten()
        && above / below < LIMIT.unsigned_abs()
    {
        (result, rest, scale) = (above / below, above % below, wanted);
    }
    while has_space(result, scale) {
        // Neither has more than 38 digits, which leaves space for this.
        let more = rest.checked_mul(10)?;
        result = result.checked_mul(10)?.checked_add(more / below)?;
        (rest, scale) = (more % below, scale + 1);
    }
    if rest >= below - rest {
        result = result.checked_add(1)?;
    }
    let result = i128::try_from(result).ok()?;
    Decimal::rounded(if is_negative { -result } else { result }, scale as u32)
}

/// Returns how many digits after the point PostgreSQL gives the result of a division. It
/// calculates with groups of four digits.
fn division_scale(above: u128, scale: u8, below: u128, below_scale: u8) -> u8 {
    // How many groups are before the point, and what the first one is.
    let first_group = |digits: u128, scale: u8| {
        if digits == 0 {
            return (0, 0);
        }
        // This is much faster with 64 bits.
        let small = u64::try_from(digits);
        let count = small.map_or_else(|_| digits.ilog10(), u64::ilog10);
        let weight = (count as i32 - i32::from(scale)).div_euclid(4);
        let shift = 4 * weight + i32::from(scale);
        let factor = power(shift.unsigned_abs()).unsigned_abs();
        let group = match (small, u64::try_from(factor)) {
            _ if shift < 0 => digits * factor,
            (Ok(digits), Ok(factor)) => (digits / factor).into(),
            _ => digits / factor,
        };
        (weight, group)
    };
    let (weight, group) = first_group(above, scale);
    let (below_weight, below_group) = first_group(below, below_scale);
    let weight = weight - below_weight - i32::from(group <= below_group);
    let least = scale.max(below_scale);
    (16 - 4 * weight).clamp(least.into(), MAX_DIGITS.into()) as u8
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
    /// It did not fit into 128 bits, so it is not known.
    is_too_large: bool,
}

impl DecimalSum {
    #[inline]
    pub fn add(&mut self, value: Decimal) {
        if value.scale() > self.scale {
            let factor = power((value.scale() - self.scale).into());
            self.set(self.digits.checked_mul(factor));
            self.scale = value.scale();
        }
        let digits = value.aligned(self.scale);
        self.set(digits.and_then(|digits| self.digits.checked_add(digits)));
    }

    #[inline]
    fn set(&mut self, digits: Option<i128>) {
        match digits {
            Some(digits) => self.digits = digits,
            None => self.is_too_large = true,
        }
    }

    pub fn total(self) -> Option<Decimal> {
        let total = (!self.is_too_large).then(|| Decimal::rounded(self.digits, self.scale.into()));
        total.flatten()
    }

    pub fn average(self, count: i64) -> Option<Decimal> {
        let average =
            (!self.is_too_large).then(|| divide(self.digits, self.scale, Decimal::new(count, 0)));
        average.flatten()
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.digits() < 0 { "-" } else { "" };
        let (digits, scale) = (self.digits().unsigned_abs(), usize::from(self.scale()));
        if scale == 0 {
            return write!(f, "{sign}{digits}");
        }
        let Ok(mut rest) = u64::try_from(digits) else {
            let text = format!("{digits:0>width$}", width = scale + 1);
            let (before, after) = text.split_at(text.len() - scale);
            return write!(f, "{sign}{before}.{after}");
        };
        // Nearly all numbers are small, and this is several times faster. There is room for the
        // 20 digits of the largest one, or for all decimals with a 0 before them.
        let mut text = [b'0'; 64];
        let mut start = text.len();
        let point = text.len() - scale - 1;
        while rest > 0 || start >= point {
            start -= 1;
            if start == point {
                text[start] = b'.';
                continue;
            }
            text[start] = b'0' + (rest % 10) as u8;
            rest /= 10;
        }
        if !sign.is_empty() {
            start -= 1;
            text[start] = b'-';
        }
        f.write_str(str::from_utf8(&text[start..]).expect("only has digits"))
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
        // Above that, not all integers are reals, and the shortest one is meant.
        let is_small = value.abs() < 9_223_372_036_854_775_808.0;
        if value.fract() == 0.0 && is_small || value.is_infinite() {
            let limit = NUMBER_LIMIT as f64;
            return Some(Self {
                digits: match value.is_infinite() {
                    true => value.clamp(-limit, limit) as i128,
                    false => value as i128,
                },
                scale: 0,
                is_cut: false,
            });
        }
        Self::parse(&format!("{value:e}"))
    }

    fn compare(self, other: Self) -> Ordering {
        let order = self.digits.signum().cmp(&other.digits.signum());
        if order.is_ne() || self.digits == 0 {
            return order;
        }
        // The one with fewer digits after the point gets more. If those are too many, it is
        // further away from zero.
        let more = self.scale.abs_diff(other.scale);
        let longer = |digits: i128| {
            let factor = (more <= 38).then(|| power(more));
            let longer = factor.and_then(|factor| digits.checked_mul(factor));
            longer.unwrap_or(digits.signum() * i128::MAX)
        };
        match self.scale < other.scale {
            true => longer(self.digits).cmp(&other.digits),
            false => self.digits.cmp(&longer(other.digits)),
        }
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
        let high = i128::from(random.below(usize::MAX) as i64) << 64;
        let digits = (high | random.below(usize::MAX) as i128) >> random.below(128);
        let scale = [0, 1, 2, 4, 18, 36][random.below(6)];
        Decimal::new(digits % LIMIT, scale)
    }

    /// Calculates with any number of digits, in a slow and simple way.
    mod slow {
        /// Digits from the last one to the first.
        pub fn digits(value: u128, zeros: u32) -> Vec<u8> {
            let text: Vec<u8> = value
                .to_string()
                .bytes()
                .map(|digit| digit - b'0')
                .collect();
            let zeros = std::iter::repeat_n(0, zeros as usize);
            zeros.chain(text.into_iter().rev()).collect()
        }

        pub fn carry(columns: Vec<i64>) -> (bool, Vec<u8>) {
            let mut all = columns.clone();
            all.extend([0; 6]);
            let mut carry = 0;
            for column in &mut all {
                let value = *column + carry;
                (*column, carry) = (value.rem_euclid(10), value.div_euclid(10));
            }
            match carry < 0 {
                true => (
                    true,
                    self::carry(columns.iter().map(|each| -each).collect()).1,
                ),
                false => (false, all.into_iter().map(|digit| digit as u8).collect()),
            }
        }

        /// Returns the text of the number with as many digits as `reduced` must leave.
        pub fn rounded(is_negative: bool, digits: &[u8], scale: usize) -> Option<String> {
            for cut in 0..=scale {
                let left = scale - cut;
                let is_exact = digits.iter().take(cut).all(|digit| *digit == 0);
                if !is_exact && left < 6 {
                    return None;
                }
                let mut columns: Vec<_> = digits.iter().skip(cut).map(|d| i64::from(*d)).collect();
                columns.resize(columns.len().max(1), 0);
                columns[0] += i64::from(cut > 0 && digits.get(cut - 1).is_some_and(|d| *d >= 5));
                let mut digits = carry(columns).1;
                while digits.len() > left + 1 && digits.last() == Some(&0) {
                    digits.pop();
                }
                digits.resize(digits.len().max(left + 1), 0);
                let count = digits.iter().rev().skip_while(|digit| **digit == 0).count();
                if left > 36 || count > 36 {
                    continue;
                }
                let mut text = String::new();
                text.extend((is_negative && count > 0).then_some('-'));
                for (position, digit) in digits.iter().enumerate().rev() {
                    text.push(char::from(b'0' + digit));
                    text.extend((position == left && left > 0).then_some('.'));
                }
                return Some(text);
            }
            None
        }
    }

    #[test]
    fn numbers_are_shown_with_all_their_decimals() {
        for digits in [
            0,
            1,
            9,
            10,
            99,
            100,
            12_345,
            i64::MAX.into(),
            u64::MAX.into(),
            1 << 64,
        ] {
            for scale in 0..=36_u8 {
                let text = format!("{digits:0>width$}", width = usize::from(scale) + 1);
                let (before, after) = text.split_at(text.len() - usize::from(scale));
                let point = if scale == 0 { "" } else { "." };
                let shown = format!("{before}{point}{after}");
                let value: i128 = digits;
                assert_eq!(Decimal::new(value, scale).to_string(), shown);
                let sign = if digits == 0 { "" } else { "-" };
                assert_eq!(
                    Decimal::new(-value, scale).to_string(),
                    format!("{sign}{shown}")
                );
            }
        }
    }

    #[test]
    fn large_results_are_like_calculated_by_hand() {
        let mut random = Random(2);
        let show = |result: Option<Decimal>| result.map(|each| each.to_string());
        let mut counts = [0; 2];
        for _ in 0..30_000 {
            let (a, b) = (random_decimal(&mut random), random_decimal(&mut random));
            let scale = a.scale().max(b.scale());
            let digits = |each: Decimal| {
                let zeros = scale - each.scale();
                slow::digits(each.digits().unsigned_abs(), zeros.into())
            };
            let (left, right) = (digits(a), digits(b));
            let sign = |each: Decimal| if each.digits() < 0 { -1 } else { 1 };
            let mut columns = vec![0; left.len().max(right.len())];
            for (all, sign) in [(&left, sign(a)), (&right, sign(b))] {
                for (column, digit) in columns.iter_mut().zip(all) {
                    *column += sign * i64::from(*digit);
                }
            }
            let (is_negative, sum) = slow::carry(columns);
            let expected = slow::rounded(is_negative, &sum, scale.into());
            counts[usize::from(expected.is_some())] += 1;
            assert_eq!(show(a.checked_add(b)), expected, "{a} + {b}");
            assert_eq!(show(a.checked_subtract(b.negated())), expected, "{a} + {b}");

            let left = slow::digits(a.digits().unsigned_abs(), 0);
            let right = slow::digits(b.digits().unsigned_abs(), 0);
            let mut columns = vec![0; left.len() + right.len()];
            for (i, one) in left.iter().enumerate() {
                for (j, other) in right.iter().enumerate() {
                    columns[i + j] += i64::from(*one) * i64::from(*other);
                }
            }
            let product = slow::carry(columns).1;
            let scale = usize::from(a.scale()) + usize::from(b.scale());
            let expected = slow::rounded(sign(a) != sign(b), &product, scale);
            counts[usize::from(expected.is_some())] += 1;
            assert_eq!(show(a.checked_multiply(b)), expected, "{a} * {b}");
        }
        assert!(counts.iter().all(|count| *count > 5_000), "{counts:?}");
    }

    #[test]
    fn division_and_remainder_fit_together() {
        let mut random = Random(3);
        let mut count = 0;
        for _ in 0..50_000 {
            let (a, b) = (random_decimal(&mut random), random_decimal(&mut random));
            if b.digits() == 0 {
                continue;
            }
            if let Some(rest) = a.checked_remainder(b) {
                assert!(rest.absolute().compare(b.absolute()).is_lt(), "{a} % {b}");
                assert!(rest.digits() == 0 || (rest.digits() < 0) == (a.digits() < 0));
            }
            // Multiplied again, it is off by at most half of the last digit.
            if let Some(result) = a.checked_divide(b)
                && let Some(again) = result.checked_multiply(b)
                && let Some(off) = again.checked_subtract(a)
            {
                let one = Decimal::new(1, result.scale());
                let one = one.checked_multiply(b.absolute()).unwrap_or(one);
                let least = Decimal::new(2, again.scale().min(off.scale()));
                if let Some(most) = one.checked_add(least) {
                    assert!(off.absolute().compare(most).is_le(), "{a} / {b} = {result}");
                    count += 1;
                }
            }
        }
        assert!(count > 10_000, "{count}");
    }

    #[test]
    fn stored_bytes_are_the_same_number_and_order() {
        let mut random = Random(4);
        let bytes = |each: Decimal| {
            let (bytes, size) = each.to_stored_bytes();
            bytes[..size].to_vec()
        };
        for _ in 0..100_000 {
            let (a, mut b) = (random_decimal(&mut random), random_decimal(&mut random));
            if random.below(4) == 0 {
                b = Decimal::new(a.digits() / 10, a.scale().saturating_sub(1));
            }
            let order = a.to_sorted_bytes().cmp(&b.to_sorted_bytes());
            assert_eq!(order, a.compare(b), "{a} {b}");
            let found = Decimal::from_sorted_bytes(a.to_sorted_bytes()).unwrap();
            assert_eq!(found, a.shortest(), "{a}");
            assert!(found.is_free());
            let found = Decimal::from_stored_bytes(&bytes(a)).unwrap();
            assert_eq!(found, a, "{a}");
            assert!(found.is_free() && !a.is_free());
        }
        for (text, size) in [("0", 2), ("-1.28", 2), ("1.28", 3), ("-0.0001", 2)] {
            assert_eq!(bytes(decimal(text)).len(), size, "{text}");
        }
        for _ in 0..100_000 {
            let bytes: [u8; 16] = std::array::from_fn(|_| random.below(256) as u8);
            let _ = Decimal::from_sorted_bytes(bytes);
            let _ = Decimal::from_stored_bytes(&bytes[..random.below(17)]);
        }
        let too_long = [0; 18];
        assert_eq!(Decimal::from_stored_bytes(&too_long), None);
    }

    #[test]
    fn texts_round_trip() {
        for text in [
            "0",
            "0.00",
            "-0.05",
            "12.34",
            "999999999999999999999999999999999999",
            "0.000000000000000000000000000000000001",
            "-123456789012345678.123456789012345678",
        ] {
            assert_eq!(decimal(text).to_string(), text);
        }
        for (text, expected) in [
            ("+1.5", "1.5"),
            (".5", "0.5"),
            ("5.", "5"),
            ("1.5e3", "1500"),
            ("12e-3", "0.012"),
            (
                "1.0000000000000000000000000000000000000",
                "1.00000000000000000000000000000000000",
            ),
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
            "0.1234567890123456789012345678901234567",
            "1e36",
            "1e-37",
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
        check(
            decimal("10.00").checked_divide(decimal("3")),
            "3.3333333333333333",
        );
        check(
            decimal("-2").checked_divide(decimal("3")),
            "-0.66666666666666666667",
        );
        check(
            decimal("1").checked_divide(decimal("0.00000001")),
            "100000000.000000000000",
        );
        check(
            decimal("123456789012345.5").checked_divide(decimal("2")),
            "61728394506172.7500",
        );
        check(decimal("-7.5").checked_remainder(decimal("2")), "-1.5");
        check(
            decimal("999999999999999999999999999999999999").checked_add(decimal("1")),
            "too large",
        );
        check(
            decimal("999999999999999999999999999999999999").checked_add(decimal("0.1")),
            "too large",
        );
        check(
            decimal("0.000000001").checked_multiply(decimal("0.0000000001")),
            "0.0000000000000000001",
        );
        check(
            decimal("500000000000000000").checked_multiply(decimal("0.10")),
            "50000000000000000.00",
        );
        let mut sum = DecimalSum::default();
        for text in ["1.5", "2.25", "-0.125"] {
            sum.add(decimal(text));
        }
        check(sum.total(), "3.625");
        check(sum.average(3), "1.20833333333333333333");
    }

    #[test]
    fn the_order_is_the_same_for_all_kinds_of_numbers() {
        let mut random = Random(1);
        for _ in 0..200_000 {
            let (a, b) = (random_decimal(&mut random), random_decimal(&mut random));
            let is_small = |each: Decimal| each.digits().abs() < power(19) && each.scale() <= 18;
            let scaled = |each: Decimal| each.digits() * power(18 - u32::from(each.scale()));
            if is_small(a) && is_small(b) {
                assert_eq!(a.compare(b), scaled(a).cmp(&scaled(b)), "{a} {b}");
            }
            assert_eq!(a.shortest().compare(a), Ordering::Equal);
            assert_eq!(decimal(&a.to_string()), a);

            let real = a.to_real();
            assert_eq!(real, a.to_string().parse::<f64>().unwrap(), "{a}");
            // A real has at least 15 digits.
            if a.digits().abs() < 1_000_000_000_000_000 {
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
