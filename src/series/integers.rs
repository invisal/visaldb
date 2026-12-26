//! Encodings of whole numbers. Times, dates and decimal numbers with a scale are whole
//! numbers too.
//!
//! ```text
//! PLAIN     8 bytes for each number, little-endian
//! CONSTANT  one number, as a zigzag varint: all are the same
//! FRAMES    the numbers in frames
//! DELTA     the starts, then in frames: the difference of each number to the one before
//!
//! frames    for each 128 numbers: the least one as a varint, a byte with the bits that the
//!           largest difference to it needs, and those differences with that many bits each
//! starts    their count, then for each: how far it is after the start before, and the
//!           number that is there, as its difference to the number of the start before
//! ```
//!
//! A start is where a new series begins. Its number is not a difference to the one before,
//! which belongs to another series and can be far away. One such difference would make the
//! whole frame as wide as it is. The frames still have a difference for each start, which is
//! not read, so that a start is at the same place in both.

use super::{
    Starts,
    bits::{BitReader, BitWriter, Reader, unzigzag, write_varint, zigzag},
    damaged,
};
use crate::Result;

const PLAIN: u8 = 0;
const CONSTANT: u8 = 1;
const FRAMES: u8 = 2;
const DELTA: u8 = 3;

const FRAME: usize = 128;

/// Appends the encoding that is smallest, after a byte that says which one it is.
pub fn encode(numbers: &[i64], starts: &Starts, out: &mut Vec<u8>) {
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
        && numbers.iter().all(|number| number == first)
    {
        let mut encoded = vec![CONSTANT];
        write_varint(&mut encoded, zigzag(*first));
        consider(encoded);
    }
    if !numbers.is_empty() {
        let mut encoded = vec![FRAMES];
        for frame in numbers.chunks(FRAME) {
            let least = *frame.iter().min().expect("chunks are not empty");
            write_varint(&mut encoded, zigzag(least));
            let above = frame.iter().map(|number| number.wrapping_sub(least) as u64);
            pack_frame(&above.collect::<Vec<_>>(), &mut encoded);
        }
        consider(encoded);

        let mut encoded = vec![DELTA];
        write_starts(numbers, starts, &mut encoded);
        let difference = |index: usize| zigzag(numbers[index].wrapping_sub(numbers[index - 1]));
        let is_start = |index: usize| starts.0.binary_search(&index).is_ok();
        let mut differences: Vec<u64> = Vec::with_capacity(numbers.len());
        for index in 0..numbers.len() {
            differences.push(match is_start(index) {
                false => difference(index),
                // Nobody reads the difference at a start. So it is one that costs nothing:
                // the next one, or else the last one. A zero would make the frame as wide
                // as the other differences are large.
                true if index + 1 < numbers.len() && !is_start(index + 1) => difference(index + 1),
                true => differences.last().copied().unwrap_or(0),
            });
        }
        pack(&differences, &mut encoded);
        consider(encoded);
    }
    out.extend_from_slice(&best);
}

/// Reads `count` numbers.
pub fn decode(reader: &mut Reader, count: usize) -> Result<Vec<i64>> {
    match reader.u8()? {
        PLAIN => {
            let bytes = reader.take(count.checked_mul(8).ok_or_else(damaged)?)?;
            let (numbers, _) = bytes.as_chunks::<8>();
            Ok(numbers
                .iter()
                .map(|bytes| i64::from_le_bytes(*bytes))
                .collect())
        }
        CONSTANT => Ok(vec![unzigzag(reader.varint()?); count]),
        FRAMES => {
            let mut numbers = Vec::with_capacity(count);
            while numbers.len() < count {
                let least = unzigzag(reader.varint()?);
                let above = unpack_frame(reader, (count - numbers.len()).min(FRAME))?;
                numbers.extend(above.map(|above| least.wrapping_add(above as i64)));
            }
            Ok(numbers)
        }
        DELTA => {
            let starts = read_starts(reader, count)?;
            let differences = unpack(reader, count)?;
            let mut numbers = Vec::with_capacity(count);
            let mut next_start = starts.iter().peekable();
            let mut before = 0i64;
            for (index, difference) in differences.into_iter().enumerate() {
                before = match next_start.next_if(|start| start.0 == index) {
                    Some(start) => start.1,
                    None => before.wrapping_add(unzigzag(difference)),
                };
                numbers.push(before);
            }
            Ok(numbers)
        }
        _ => Err(damaged()),
    }
}

fn write_starts(numbers: &[i64], starts: &Starts, out: &mut Vec<u8>) {
    write_varint(out, starts.0.len() as u64);
    let (mut last_start, mut last_number) = (0, 0i64);
    for start in &starts.0 {
        write_varint(out, (start - last_start) as u64);
        write_varint(out, zigzag(numbers[*start].wrapping_sub(last_number)));
        (last_start, last_number) = (*start, numbers[*start]);
    }
}

/// Returns each start with the number that is there. The first one is at 0, and each is
/// after the one before.
fn read_starts(reader: &mut Reader, count: usize) -> Result<Vec<(usize, i64)>> {
    let length = reader.count(count)?;
    let mut starts = Vec::with_capacity(length);
    let (mut last_start, mut last_number) = (0, 0i64);
    for index in 0..length {
        let step = reader.count(count)?;
        let start = last_start + step;
        if start >= count || (step == 0) != (index == 0) {
            return Err(damaged());
        }
        let number = last_number.wrapping_add(unzigzag(reader.varint()?));
        starts.push((start, number));
        (last_start, last_number) = (start, number);
    }
    if count > 0 && starts.is_empty() {
        return Err(damaged());
    }
    Ok(starts)
}

/// Writes numbers that are not below zero in frames, see the top of this file.
pub fn pack(numbers: &[u64], out: &mut Vec<u8>) {
    for frame in numbers.chunks(FRAME) {
        let least = *frame.iter().min().expect("chunks are not empty");
        write_varint(out, least);
        let above = frame.iter().map(|number| number - least);
        pack_frame(&above.collect::<Vec<_>>(), out);
    }
}

pub fn unpack(reader: &mut Reader, count: usize) -> Result<Vec<u64>> {
    let mut numbers = Vec::with_capacity(count);
    while numbers.len() < count {
        let least = reader.varint()?;
        let above = unpack_frame(reader, (count - numbers.len()).min(FRAME))?;
        numbers.extend(above.map(|above| least.wrapping_add(above)));
    }
    Ok(numbers)
}

/// Writes how many bits the largest number needs, and then each number with that many.
fn pack_frame(numbers: &[u64], out: &mut Vec<u8>) {
    let most = numbers.iter().max().copied().unwrap_or(0);
    let width = u64::BITS - most.leading_zeros();
    out.push(width as u8);
    let mut bits = BitWriter::default();
    for number in numbers {
        bits.bits(*number, width);
    }
    out.extend_from_slice(&bits.finish());
}

fn unpack_frame(reader: &mut Reader, length: usize) -> Result<std::vec::IntoIter<u64>> {
    let width = u32::from(reader.u8()?);
    if width > u64::BITS {
        return Err(damaged());
    }
    let mut bits = BitReader::new(reader.take((length * width as usize).div_ceil(8))?);
    let numbers: Result<Vec<u64>> = (0..length).map(|_| bits.bits(width)).collect();
    Ok(numbers?.into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(numbers: &[i64], starts: &[usize]) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode(numbers, &Starts(starts.to_vec()), &mut bytes);
        let mut reader = Reader(&bytes);
        assert_eq!(decode(&mut reader, numbers.len()).unwrap(), numbers);
        assert!(reader.is_empty());
        bytes
    }

    #[test]
    fn each_encoding_is_chosen_where_it_is_smallest() {
        assert_eq!(encoded(&[], &[]), [PLAIN]);
        assert_eq!(encoded(&[5; 1000], &[0])[0], CONSTANT);
        // A time every 10 seconds, in microseconds.
        let times: Vec<i64> = (0..1000)
            .map(|i| 1_767_225_600_000_000 + i * 10_000_000)
            .collect();
        let bytes = encoded(&times, &[0]);
        assert_eq!(bytes[0], DELTA);
        assert!(bytes.len() < 60, "{} bytes", bytes.len());
        // Small numbers without an order.
        let codes: Vec<i64> = (0..1000).map(|i| [200, 404, 500, 201][i * 7 % 4]).collect();
        let bytes = encoded(&codes, &[0]);
        assert_eq!(bytes[0], FRAMES);
        assert!(bytes.len() < 1000 * 9 / 8 + 40, "{} bytes", bytes.len());
        // Nothing helps.
        let wild = [i64::MIN, i64::MAX, 0, -1, i64::MAX, i64::MIN];
        assert_eq!(encoded(&wild, &[0])[0], PLAIN);
    }

    #[test]
    fn a_start_does_not_widen_its_frame() {
        // Three series of times that are far from each other.
        let times: Vec<i64> = (0..300)
            .map(|i| (i / 100) * 1_000_000_000_000 + i % 100)
            .collect();
        let with_starts = encoded(&times, &[0, 100, 200]);
        let without = encoded(&times, &[0]);
        assert!(with_starts.len() * 4 < without.len());
    }

    #[test]
    fn differences_that_overflow_come_back() {
        encoded(&[i64::MIN, i64::MAX, i64::MIN, 0, i64::MAX], &[0, 3]);
        encoded(&[i64::MAX; 3], &[0, 1, 2]);
    }
}
