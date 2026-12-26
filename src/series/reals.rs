//! Encodings of numbers with a point, which are 64 bits each.
//!
//! ```text
//! PLAIN     8 bytes for each number, little-endian
//! CONSTANT  one number of 8 bytes: all are the same
//! XOR       the starts, then bits for each number, see below
//! DECIMAL   a byte with a scale, then whole numbers as `integers` encodes them. Each number
//!           is its whole number divided by 10 to the power of the scale
//!
//! starts    their count, then for each: how far it is after the start before
//! ```
//!
//! XOR is from the Gorilla paper. A number at a start is written with its 64 bits. Every
//! other one is compared with the one before, bit by bit (XOR). The window stays as it is
//! at a start: the numbers of a series cannot be read without those before anyway, as
//! nothing says at which bit they begin.
//!
//! ```text
//! 0                    the same as before
//! 1 0 bits             the bits that differ are inside the window of the last one
//! 1 1 zeros length bits   a new window: 5 bits for the zeros before it, 6 bits for its
//!                         length less one, and then the bits that differ
//! ```
//!
//! It is good for numbers that change slowly and have few digits in binary. A sensor
//! gives numbers with few digits in decimal, such as 21.5, and those have many in binary.
//! For them DECIMAL is much smaller. It is only chosen if every number comes back with
//! exactly the same bits.

use super::{
    Starts,
    bits::{BitReader, BitWriter, Reader, write_varint},
    damaged, integers,
};
use crate::Result;

const PLAIN: u8 = 0;
const CONSTANT: u8 = 1;
const XOR: u8 = 2;
const DECIMAL: u8 = 3;

/// Powers of ten that a 64-bit number holds exactly. More digits after the point than this
/// are rare in what is measured.
const POWERS: [f64; 10] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9];

/// Whole numbers up to this one are exact in 64 bits with a point.
const EXACT: f64 = 9_007_199_254_740_992.0;

/// Appends the encoding that is smallest, after a byte that says which one it is.
pub fn encode(numbers: &[f64], starts: &Starts, out: &mut Vec<u8>) {
    let mut best = vec![PLAIN];
    for number in numbers {
        best.extend_from_slice(&number.to_le_bytes());
    }
    let mut consider = |encoded: Vec<u8>| {
        if encoded.len() < best.len() {
            best = encoded;
        }
    };
    if let Some(first) = numbers.first()
        && numbers
            .iter()
            .all(|number| number.to_bits() == first.to_bits())
    {
        let mut encoded = vec![CONSTANT];
        encoded.extend_from_slice(&first.to_le_bytes());
        consider(encoded);
    }
    if !numbers.is_empty() {
        let mut encoded = vec![XOR];
        write_varint(&mut encoded, starts.0.len() as u64);
        let mut last = 0;
        for start in &starts.0 {
            write_varint(&mut encoded, (start - last) as u64);
            last = *start;
        }
        encoded.extend_from_slice(&xor(numbers, starts));
        consider(encoded);

        if let Some((scale, whole)) = as_decimals(numbers) {
            let mut encoded = vec![DECIMAL, scale];
            integers::encode(&whole, starts, &mut encoded);
            consider(encoded);
        }
    }
    out.extend_from_slice(&best);
}

/// Reads `count` numbers.
pub fn decode(reader: &mut Reader, count: usize) -> Result<Vec<f64>> {
    match reader.u8()? {
        PLAIN => {
            let bytes = reader.take(count.checked_mul(8).ok_or_else(damaged)?)?;
            let (numbers, _) = bytes.as_chunks::<8>();
            Ok(numbers
                .iter()
                .map(|bytes| f64::from_le_bytes(*bytes))
                .collect())
        }
        CONSTANT => {
            let bytes = reader.take(8)?;
            Ok(vec![
                f64::from_le_bytes(bytes.try_into().expect("8 bytes"));
                count
            ])
        }
        XOR => {
            let length = reader.count(count)?;
            let mut starts = Vec::with_capacity(length);
            let mut last = 0;
            for index in 0..length {
                let step = reader.count(count)?;
                last += step;
                if last >= count || (step == 0) != (index == 0) {
                    return Err(damaged());
                }
                starts.push(last);
            }
            if count > 0 && starts.is_empty() {
                return Err(damaged());
            }
            // The bits are the rest of the column.
            let bits = reader.take(reader.0.len())?;
            unxor(bits, &starts, count)
        }
        DECIMAL => {
            let scale = POWERS.get(usize::from(reader.u8()?)).ok_or_else(damaged)?;
            let whole = integers::decode(reader, count)?;
            Ok(whole
                .into_iter()
                .map(|whole| whole as f64 / scale)
                .collect())
        }
        _ => Err(damaged()),
    }
}

/// Returns the least scale with which every number is a whole number divided by 10 to the
/// power of the scale, and those whole numbers. `None` if there is no such scale, which is
/// also so for -0, infinity and what is not a number.
fn as_decimals(numbers: &[f64]) -> Option<(u8, Vec<i64>)> {
    let mut whole = Vec::with_capacity(numbers.len());
    'scales: for (scale, power) in POWERS.iter().enumerate() {
        whole.clear();
        for number in numbers {
            let scaled = (number * power).round();
            // What is not a number is not below anything.
            if scaled.is_nan() || scaled.abs() >= EXACT {
                continue 'scales;
            }
            // As `decode` calculates it. -0 does not come back, as a whole number has no -0.
            let as_whole = scaled as i64;
            if (as_whole as f64 / power).to_bits() != number.to_bits() {
                continue 'scales;
            }
            whole.push(as_whole);
        }
        return Some((scale as u8, whole));
    }
    None
}

fn xor(numbers: &[f64], starts: &Starts) -> Vec<u8> {
    let mut bits = BitWriter::default();
    let mut next_start = starts.0.iter().peekable();
    let mut before = 0u64;
    // The zeros before and after the bits that differed last time.
    let mut window: Option<(u32, u32)> = None;
    for (index, number) in numbers.iter().enumerate() {
        let number = number.to_bits();
        if next_start.next_if_eq(&&index).is_some() {
            bits.bits(number, 64);
        } else if number == before {
            bits.bits(0, 1);
        } else {
            let differing = number ^ before;
            // Five bits hold at most 31.
            let leading = differing.leading_zeros().min(31);
            let trailing = differing.trailing_zeros();
            bits.bits(1, 1);
            match window {
                Some((before, after)) if leading >= before && trailing >= after => {
                    bits.bits(0, 1);
                    bits.bits(differing >> after, 64 - before - after);
                }
                _ => {
                    let length = 64 - leading - trailing;
                    bits.bits(1, 1);
                    bits.bits(u64::from(leading), 5);
                    bits.bits(u64::from(length - 1), 6);
                    bits.bits(differing >> trailing, length);
                    window = Some((leading, trailing));
                }
            }
        }
        before = number;
    }
    bits.finish()
}

fn unxor(bytes: &[u8], starts: &[usize], count: usize) -> Result<Vec<f64>> {
    let mut bits = BitReader::new(bytes);
    let mut numbers = Vec::with_capacity(count);
    let mut next_start = starts.iter().peekable();
    let mut before = 0u64;
    let mut window: Option<(u32, u32)> = None;
    for index in 0..count {
        if next_start.next_if_eq(&&index).is_some() {
            before = bits.bits(64)?;
        } else if bits.bits(1)? == 1 {
            if bits.bits(1)? == 1 {
                let leading = bits.bits(5)? as u32;
                let length = bits.bits(6)? as u32 + 1;
                let trailing = 64u32.checked_sub(leading + length).ok_or_else(damaged)?;
                window = Some((leading, trailing));
            }
            let (leading, trailing) = window.ok_or_else(damaged)?;
            before ^= bits.bits(64 - leading - trailing)? << trailing;
        }
        numbers.push(f64::from_bits(before));
    }
    Ok(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(numbers: &[f64], starts: &[usize]) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode(numbers, &Starts(starts.to_vec()), &mut bytes);
        let mut reader = Reader(&bytes);
        let decoded = decode(&mut reader, numbers.len()).unwrap();
        let bits = |numbers: &[f64]| numbers.iter().map(|n| n.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&decoded), bits(numbers));
        assert!(reader.is_empty());
        bytes
    }

    #[test]
    fn each_encoding_is_chosen_where_it_is_smallest() {
        assert_eq!(encoded(&[], &[]), [PLAIN]);
        assert_eq!(encoded(&[1.0 / 3.0; 1000], &[0])[0], CONSTANT);
        // As a whole number it is shorter than its 8 bytes.
        assert_eq!(encoded(&[21.5; 1000], &[0])[..2], [DECIMAL, 1]);
        // What a sensor gives: one digit after the point, and near the one before.
        let temps: Vec<f64> = (0..1000)
            .map(|i| (200 + i * 7 % 13) as f64 / 10.0)
            .collect();
        let bytes = encoded(&temps, &[0]);
        assert_eq!((bytes[0], bytes[1]), (DECIMAL, 1));
        assert!(bytes.len() < 1000 * 5 / 8 + 40, "{} bytes", bytes.len());
        // Numbers with all their digits, which change slowly.
        let waves: Vec<f64> = (0..1000).map(|i| (f64::from(i) / 300.0).sin()).collect();
        assert_eq!(encoded(&waves, &[0])[0], XOR);
        let random: Vec<f64> = (0..100u64)
            .map(|i| f64::from_bits(i.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
            .collect();
        assert_eq!(encoded(&random, &[0])[0], PLAIN);
    }

    #[test]
    fn numbers_that_are_no_decimals_come_back_with_their_bits() {
        let odd = [
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
        ];
        encoded(&odd, &[0]);
        encoded(&[-0.0; 5], &[0]);
        // 0.1 + 0.2 is not 0.3, and must not become it.
        encoded(&[0.1 + 0.2, 0.3], &[0]);
        encoded(&[1e300, 1e-300, 123_456_789.123_456_79], &[0, 2]);
        assert!(as_decimals(&[0.1 + 0.2]).is_none());
        assert_eq!(as_decimals(&[21.5, -3.0]), Some((1, vec![215, -30])));
    }

    #[test]
    fn xor_comes_back_with_starts_and_windows() {
        let numbers: Vec<f64> = (0..500)
            .map(|i| match i % 5 {
                0 => 1.0,
                1 => 1.0,
                2 => f64::from(i).sqrt(),
                3 => -f64::from(i) * 1e-7,
                _ => f64::from_bits(u64::MAX >> (i % 64)),
            })
            .collect();
        let bits = |numbers: &[f64]| numbers.iter().map(|n| n.to_bits()).collect::<Vec<_>>();
        for starts in [vec![0], vec![0, 1, 2, 499], (0..500).collect()] {
            let bytes = xor(&numbers, &Starts(starts.clone()));
            let decoded = unxor(&bytes, &starts, numbers.len()).unwrap();
            assert_eq!(bits(&decoded), bits(&numbers));
        }
    }
}
