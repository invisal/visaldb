//! Writing and reading the numbers of segment headers and checkpoints.
//!
//! Fixed numbers are little-endian. Lists of numbers that are close to each other store the
//! difference to the one before as a varint (LEB128), which takes one byte below 128.

use std::collections::BTreeMap;

use crate::store::{Error, PageId, Result, Root, Version};

/// Identifies a database, so that objects of another one are never taken for its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DatabaseId(pub [u8; 16]);

#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    pub fn u16(&mut self, value: u16) {
        self.bytes(&value.to_le_bytes());
    }

    pub fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }

    pub fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }

    pub fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.u8(value as u8 | 0x80);
            value >>= 7;
        }
        self.u8(value as u8);
    }

    /// A number that can also be below zero, such as a difference that can go back.
    pub fn signed(&mut self, value: i64) {
        self.varint(((value << 1) ^ (value >> 63)) as u64);
    }

    pub fn branches(&mut self, branches: &BTreeMap<String, Root>) -> Result<()> {
        self.u32(u32::try_from(branches.len()).map_err(|_| Error::BranchTableFull)?);
        for (name, root) in branches {
            let length = u16::try_from(name.len())
                .map_err(|_| Error::InvalidCommit("the name of a branch is too long"))?;
            self.u16(length);
            self.bytes(name.as_bytes());
            self.u64(root.version.0);
            match root.page {
                Some(page) => {
                    self.u8(1);
                    self.u64(page.0);
                }
                None => self.u8(0),
            }
        }
        Ok(())
    }

    /// Appends the CRC-32 of everything written so far.
    pub fn checksum(&mut self) {
        let checksum = crc32fast::hash(&self.0);
        self.u32(checksum);
    }
}

/// Reads what [`Writer`] wrote. Every method fails instead of reading past the end, so that
/// damaged bytes cannot make it panic.
pub struct Reader<'a>(pub &'a [u8]);

/// Bytes that do not fit the format, although their checksum is right. Only a bug writes them.
const MALFORMED: Error = Error::CorruptObject("malformed, although its checksum is right");

impl<'a> Reader<'a> {
    pub fn bytes(&mut self, length: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(MALFORMED)?;
        self.0 = rest;
        Ok(taken)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.bytes(N)?.try_into().expect("N bytes"))
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            let bits = u64::from(byte & 0x7f);
            // The last byte has room for one bit only.
            if shift == 63 && bits > 1 {
                return Err(MALFORMED);
            }
            value |= bits << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(MALFORMED)
    }

    pub fn signed(&mut self) -> Result<i64> {
        let value = self.varint()?;
        Ok((value >> 1) as i64 ^ -((value & 1) as i64))
    }

    /// A varint that is a count of things that each take at least one byte, so that a damaged
    /// count cannot make us reserve memory for more than there can be.
    pub fn count(&mut self) -> Result<usize> {
        let count = usize::try_from(self.varint()?).map_err(|_| MALFORMED)?;
        if count > self.0.len() {
            return Err(MALFORMED);
        }
        Ok(count)
    }

    pub fn branches(&mut self) -> Result<BTreeMap<String, Root>> {
        let mut branches = BTreeMap::new();
        for _ in 0..self.u32()? {
            let length = self.u16()?.into();
            let name = std::str::from_utf8(self.bytes(length)?).map_err(|_| MALFORMED)?;
            let version = Version(self.u64()?);
            let page = match self.u8()? {
                0 => None,
                1 => Some(PageId(self.u64()?)),
                _ => return Err(MALFORMED),
            };
            if branches
                .insert(name.to_owned(), Root { version, page })
                .is_some()
            {
                return Err(MALFORMED);
            }
        }
        Ok(branches)
    }

    pub fn end(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(MALFORMED)
        }
    }
}

/// Checks the CRC-32 at the end of `bytes`, and returns what is before it.
pub fn checked(bytes: &[u8]) -> Result<&[u8]> {
    let damaged = Error::CorruptObject("its checksum does not match");
    let at = bytes.len().checked_sub(4).ok_or(damaged)?;
    let (content, checksum) = bytes.split_at(at);
    if crc32fast::hash(content).to_le_bytes() != checksum {
        return Err(Error::CorruptObject("its checksum does not match"));
    }
    Ok(content)
}

/// Checks the start of an object: what it is, and that it has the one version of its format
/// that this program reads. The numbers below it were never in a release.
pub fn check_kind(reader: &mut Reader, magic: &[u8; 8], version: u32) -> Result<()> {
    if reader.bytes(8).ok() != Some(magic.as_slice()) {
        return Err(Error::CorruptObject(
            "not the kind of object that was expected",
        ));
    }
    match reader.u32() {
        Ok(found) if found == version => Ok(()),
        Ok(found) if found > version => {
            Err(Error::CorruptObject("made by a newer version of visaldb"))
        }
        _ => Err(Error::CorruptObject("in a format that is no longer known")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Random;

    #[test]
    fn numbers_come_back() {
        let mut random = Random::from_seed(1);
        let mut values: Vec<u64> = vec![0, 1, 127, 128, 16383, 16384, u64::MAX, u64::MAX - 1];
        values.extend((0..1000).map(|_| random.next() >> random.below(64)));
        let mut writer = Writer::default();
        for value in &values {
            writer.varint(*value);
            writer.signed(*value as i64);
        }
        let mut reader = Reader(&writer.0);
        for value in &values {
            assert_eq!(reader.varint().unwrap(), *value);
            assert_eq!(reader.signed().unwrap(), *value as i64);
        }
        reader.end().unwrap();
    }

    #[test]
    fn small_numbers_take_one_byte() {
        let mut writer = Writer::default();
        writer.varint(127);
        writer.signed(-64);
        writer.signed(63);
        assert_eq!(writer.0.len(), 3);
    }

    #[test]
    fn refuses_varints_that_are_too_long() {
        // Eleven bytes, or a tenth byte with more than one bit.
        let mut reader = Reader(&[0xff; 11]);
        assert!(reader.varint().is_err());
        let mut bytes = [0xff; 10];
        bytes[9] = 0x02;
        assert!(Reader(&bytes).varint().is_err());
        assert!(Reader(&[0x80]).varint().is_err());
    }

    #[test]
    fn a_count_cannot_be_more_than_the_bytes_left() {
        let mut writer = Writer::default();
        writer.varint(1 << 40);
        assert!(Reader(&writer.0).count().is_err());
    }
}
