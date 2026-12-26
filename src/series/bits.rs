//! Writing and reading numbers that take less than a byte, or a number of bytes that
//! depends on the number.
//!
//! Bits fill each byte from its lowest bit. A varint is LEB128, as in
//! `store/s3/encoding.rs`. Every read checks that the bytes are there, so damaged input is
//! an error and never a panic.

use super::damaged;
use crate::Result;

/// Collects bits into bytes.
#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    /// Bits that do not fill a byte yet, from the lowest bit.
    waiting: u64,
    /// How many of them. Below 8 between calls.
    count: u32,
}

impl BitWriter {
    /// Writes the lowest `width` bits of `value`. The other bits must be 0.
    pub fn bits(&mut self, value: u64, width: u32) {
        debug_assert!(width == 64 || value >> width == 0);
        if width > 32 {
            self.bits(value & 0xFFFF_FFFF, 32);
            self.bits(value >> 32, width - 32);
            return;
        }
        self.waiting |= value << self.count;
        self.count += width;
        while self.count >= 8 {
            self.bytes.push(self.waiting as u8);
            self.waiting >>= 8;
            self.count -= 8;
        }
    }

    /// The last byte is filled with zeros.
    pub fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.bytes.push(self.waiting as u8);
        }
        self.bytes
    }
}

/// Reads what a [`BitWriter`] wrote.
pub struct BitReader<'a> {
    bytes: &'a [u8],
    /// The next bit, counted from the start of `bytes`.
    position: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub fn bits(&mut self, width: u32) -> Result<u64> {
        if width > 32 {
            let low = self.bits(32)?;
            return Ok(low | self.bits(width - 32)? << 32);
        }
        let end = self.position + width as usize;
        if end > self.bytes.len() * 8 {
            return Err(damaged());
        }
        let mut value = 0;
        // At most 7 bits to skip and 32 to take, so 5 bytes.
        let first = self.position / 8;
        for (index, byte) in self.bytes[first..end.div_ceil(8)].iter().enumerate() {
            value |= u64::from(*byte) << (index * 8);
        }
        value >>= self.position % 8;
        self.position = end;
        Ok(value & ((1 << width) - 1))
    }
}

pub fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// For a number that can be below zero: small ones of both signs become small numbers.
pub fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

pub fn unzigzag(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

/// Reads bytes from the start of a slice.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        if length > self.0.len() {
            return Err(damaged());
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(taken)
    }

    pub fn varint(&mut self) -> Result<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            let part = u64::from(byte & 0x7F);
            // The tenth byte has room for one bit only.
            if shift == 63 && part > 1 {
                return Err(damaged());
            }
            value |= part << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(damaged())
    }

    /// A varint that must be a length or a position, and at most `limit`.
    pub fn count(&mut self, limit: usize) -> Result<usize> {
        let count = self.varint()?;
        match usize::try_from(count) {
            Ok(count) if count <= limit => Ok(count),
            _ => Err(damaged()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Random;

    #[test]
    fn bits_come_back_with_any_width() {
        let mut random = Random(7);
        let numbers: Vec<(u64, u32)> = (0..2000)
            .map(|_| {
                let width = random.below(65) as u32;
                let value = match width {
                    0 => 0,
                    64 => random.next(),
                    _ => random.next() & ((1 << width) - 1),
                };
                (value, width)
            })
            .collect();
        let mut writer = BitWriter::default();
        for (value, width) in &numbers {
            writer.bits(*value, *width);
        }
        let bytes = writer.finish();
        let mut reader = BitReader::new(&bytes);
        for (value, width) in &numbers {
            assert_eq!(reader.bits(*width).unwrap(), *value);
        }
        // Only the zeros that fill the last byte are left.
        assert!(reader.bits(8).is_err());
    }

    #[test]
    fn varints_come_back_and_too_long_ones_are_refused() {
        for value in [
            0,
            1,
            127,
            128,
            300,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ] {
            let mut bytes = Vec::new();
            write_varint(&mut bytes, value);
            let mut reader = Reader(&bytes);
            assert_eq!(reader.varint().unwrap(), value);
            assert!(reader.is_empty());
        }
        assert!(Reader(&[0x80; 11]).varint().is_err());
        assert!(Reader(&[0xFF; 9]).varint().is_err(), "it ends too early");
        let too_large = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x02];
        assert!(Reader(&too_large).varint().is_err());
    }

    #[test]
    fn zigzag_keeps_small_numbers_small() {
        for value in [0, -1, 1, -2, 63, -64, i64::MAX, i64::MIN] {
            assert_eq!(unzigzag(zigzag(value)), value);
        }
        assert_eq!(zigzag(-1), 1);
        assert_eq!(zigzag(1), 2);
    }
}
