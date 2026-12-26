//! The page map and the table of segments at one segment, so that opening does not have to
//! read every segment header there ever was.
//!
//! A checkpoint has nothing that the segments up to it do not have: it can always be made
//! again from them. So a lost or damaged one only makes opening slower.
//!
//! ```text
//! magic, format version, database, sequence, log, time, last change, next page ID, branches
//! segments: count, then for each the difference to the sequence before, the difference to
//!           the time before, the number of pages, the length of its header in units of
//!           PAGE_SIZE, the length of its pages, and when it died
//! page map: count, then for each the difference to the page ID before, the difference to
//!           the segment before, the difference to where the page before ends, and the length
//! CRC-32 of all of the above
//! ```
//!
//! Both lists are sorted, and their numbers are close to each other, so most take one or two
//! bytes. A page map of 1 GB of pages takes about 1–2 MB.
//!
//! Version 1 is from before pages were compressed. It has the slot of a page instead of where
//! it starts and its length, and no length of the pages. Version 2 did not have the last change.

use std::collections::BTreeMap;

use super::encoding::{DatabaseId, Reader, Writer, check_kind, checked};
use crate::store::{Error, PAGE_SIZE, PageId, Result, Root};

const MAGIC: &[u8; 8] = b"vdbchkp\0";
const FORMAT_VERSION: u32 = 3;

/// Where a page is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub segment: u64,
    /// From the end of the header.
    pub start: u32,
    /// Less than a page if it is compressed.
    pub length: u16,
}

impl Location {
    /// Where a page is that was written before pages were compressed.
    pub fn of_slot(segment: u64, slot: u64) -> Result<Self> {
        let start = slot.checked_mul(PAGE_SIZE as u64);
        let start = start.and_then(|start| u32::try_from(start).ok());
        Ok(Self {
            segment,
            start: start.ok_or(Error::CorruptObject("a slot is too large"))?,
            length: PAGE_SIZE as u16,
        })
    }

    pub fn end(&self) -> u64 {
        u64::from(self.start) + u64::from(self.length)
    }
}

/// A segment that is still in S3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentInfo {
    pub sequence: u64,
    /// Milliseconds since 1970, from its header.
    pub time: u64,
    /// How many pages it has, live or not.
    pub page_count: u32,
    /// Where its pages start, which is a multiple of the page size.
    pub header_length: u32,
    /// How many bytes its pages take.
    pub pages_length: u32,
    /// The segment after whose flush none of its pages was live any more. A segment cannot
    /// die before it was written.
    pub died_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub database: DatabaseId,
    /// The last segment that this has.
    pub sequence: u64,
    /// The log of the writer of that segment, as in its header.
    pub log: u64,
    pub time: u64,
    /// The time of the segment that brought the branches to what they are. Others after it may
    /// only have moved pages, or been written when the database was opened. Before version 3,
    /// this is the time of the last segment.
    pub changed: u64,
    pub next_page_id: u64,
    pub branches: BTreeMap<String, Root>,
    /// In increasing order of sequence.
    pub segments: Vec<SegmentInfo>,
    /// In increasing order of page ID. Each is in one of `segments`.
    pub pages: Vec<(PageId, Location)>,
}

impl Checkpoint {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut writer = Writer::default();
        writer.bytes(MAGIC);
        writer.u32(FORMAT_VERSION);
        writer.bytes(&self.database.0);
        writer.u64(self.sequence);
        writer.u64(self.log);
        writer.u64(self.time);
        writer.u64(self.changed);
        writer.u64(self.next_page_id);
        writer.branches(&self.branches)?;

        writer.varint(self.segments.len() as u64);
        let (mut sequence, mut time) = (None, 0);
        for segment in &self.segments {
            if sequence.is_some_and(|sequence| segment.sequence <= sequence) {
                return Err(Error::InvalidCommit("segments must be in increasing order"));
            }
            let died = match segment.died_at {
                None => 0,
                Some(died_at) if died_at >= segment.sequence => died_at - segment.sequence + 1,
                Some(_) => {
                    return Err(Error::InvalidCommit("a segment died before it was written"));
                }
            };
            writer.varint(segment.sequence - sequence.unwrap_or(0));
            // Clocks of different machines can go back.
            writer.signed(segment.time.wrapping_sub(time) as i64);
            writer.varint(segment.page_count.into());
            if segment.header_length == 0
                || !(segment.header_length as usize).is_multiple_of(PAGE_SIZE)
            {
                return Err(Error::InvalidCommit(
                    "the header of a segment has a wrong length",
                ));
            }
            writer.varint(u64::from(segment.header_length) / PAGE_SIZE as u64);
            writer.varint(segment.pages_length.into());
            writer.varint(died);
            (sequence, time) = (Some(segment.sequence), segment.time);
        }

        write_places(&mut writer, &self.pages)?;
        writer.checksum();
        Ok(writer.0)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader(bytes);
        let version = check_kind(&mut reader, MAGIC, FORMAT_VERSION)?;
        let mut reader = Reader(&checked(bytes)?[12..]);
        let database = DatabaseId(reader.array()?);
        let sequence = reader.u64()?;
        let log = reader.u64()?;
        let time = reader.u64()?;
        let changed = match version {
            1 | 2 => None,
            _ => Some(reader.u64()?),
        };
        let next_page_id = reader.u64()?;
        let branches = reader.branches()?;
        let malformed = Error::CorruptObject("malformed, although its checksum is right");

        let count = reader.count()?;
        let mut segments: Vec<SegmentInfo> = Vec::with_capacity(count);
        for _ in 0..count {
            let previous = segments.last();
            let step = reader.varint()?;
            if step == 0 && previous.is_some() {
                return Err(malformed);
            }
            let sequence = previous
                .map_or(0, |previous| previous.sequence)
                .checked_add(step)
                .ok_or(Error::CorruptObject("a sequence is too large"))?;
            let time = previous
                .map_or(0, |previous| previous.time)
                .wrapping_add(reader.signed()? as u64);
            let page_count = u32::try_from(reader.varint()?)
                .map_err(|_| Error::CorruptObject("a segment has too many pages"))?;
            let header_length = reader
                .varint()?
                .checked_mul(PAGE_SIZE as u64)
                .and_then(|length| u32::try_from(length).ok())
                .filter(|length| *length > 0)
                .ok_or(Error::CorruptObject(
                    "the header of a segment has a wrong length",
                ))?;
            let pages_length = match version {
                1 => u64::from(page_count) * PAGE_SIZE as u64,
                _ => reader.varint()?,
            };
            let pages_length = u32::try_from(pages_length)
                .map_err(|_| Error::CorruptObject("the pages of a segment are too long"))?;
            let died_at = match reader.varint()? {
                0 => None,
                died => Some(
                    sequence
                        .checked_add(died - 1)
                        .ok_or(Error::CorruptObject("a sequence is too large"))?,
                ),
            };
            segments.push(SegmentInfo {
                sequence,
                time,
                page_count,
                header_length,
                pages_length,
                died_at,
            });
        }

        let pages = read_places(&mut reader, version)?;
        for (_, location) in &pages {
            // Every page must be in a segment that it knows, and inside of it.
            let index = segments
                .binary_search_by_key(&location.segment, |info| info.sequence)
                .map_err(|_| {
                    Error::CorruptObject("a page is in a segment that it does not know")
                })?;
            if location.end() > segments[index].pages_length.into() {
                return Err(Error::CorruptObject(
                    "a page is after the end of its segment",
                ));
            }
        }
        reader.end()?;
        // Its segment can be deleted.
        let last = segments.last().filter(|info| info.sequence == sequence);
        let changed = changed.unwrap_or(last.map_or(time, |info| info.time));
        Ok(Self {
            database,
            sequence,
            log,
            time,
            changed,
            next_page_id,
            branches,
            segments,
            pages,
        })
    }
}

/// Writes where pages are, in increasing order of their IDs.
pub fn write_places(writer: &mut Writer, pages: &[(PageId, Location)]) -> Result<()> {
    writer.varint(pages.len() as u64);
    let (mut id, mut segment, mut end) = (None, 0, 0);
    for (page, location) in pages {
        if id.is_some_and(|id| page.0 <= id) {
            return Err(Error::InvalidCommit("pages must be in increasing order"));
        }
        writer.varint(page.0 - id.unwrap_or(0));
        writer.signed(location.segment.wrapping_sub(segment) as i64);
        // Pages that were made together are next to each other, so this is often 0.
        writer.signed(i64::from(location.start) - end);
        writer.varint(location.length.into());
        (id, segment, end) = (Some(page.0), location.segment, location.end() as i64);
    }
    Ok(())
}

/// Reads what [`write_places`] wrote. `version` is that of a checkpoint or a segment: both have
/// slots in version 1, and what [`write_places`] writes after that.
pub fn read_places(reader: &mut Reader, version: u32) -> Result<Vec<(PageId, Location)>> {
    let count = reader.count()?;
    let mut pages: Vec<(PageId, Location)> = Vec::with_capacity(count);
    for _ in 0..count {
        let previous = pages.last();
        let step = reader.varint()?;
        if step == 0 && previous.is_some() {
            return Err(Error::CorruptObject("its pages are not in order"));
        }
        let id = previous
            .map_or(0, |previous| previous.0.0)
            .checked_add(step)
            .ok_or(Error::CorruptObject("a page ID is too large"))?;
        let segment = previous
            .map_or(0, |previous| previous.1.segment)
            .wrapping_add(reader.signed()? as u64);
        let location = if version == 1 {
            Location::of_slot(segment, reader.varint()?)?
        } else {
            let end = previous.map_or(0, |previous| previous.1.end() as i64);
            let start = end.checked_add(reader.signed()?);
            let start = start.and_then(|start| u32::try_from(start).ok());
            let length = u16::try_from(reader.varint()?).ok();
            Location {
                segment,
                start: start.ok_or(Error::CorruptObject("a page starts at a wrong place"))?,
                length: length
                    .filter(|length| (1..=PAGE_SIZE as u16).contains(length))
                    .ok_or(Error::CorruptObject("a page has a wrong length"))?,
            }
        };
        pages.push((PageId(id), location));
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::Version, test_util::Random};

    fn checkpoint(segments: Vec<SegmentInfo>, pages: Vec<(PageId, Location)>) -> Checkpoint {
        Checkpoint {
            database: DatabaseId([3; 16]),
            sequence: segments.last().map_or(0, |segment| segment.sequence),
            log: 0xabcd,
            time: 1_766_000_000_000,
            changed: 1_765_000_000_000,
            next_page_id: 1 << 20,
            branches: BTreeMap::from([(
                "main".to_owned(),
                Root {
                    version: Version(12),
                    page: Some(PageId(77)),
                },
            )]),
            segments,
            pages,
        }
    }

    fn segment(sequence: u64, time: u64, slots: u32, died_at: Option<u64>) -> SegmentInfo {
        SegmentInfo {
            sequence,
            time,
            page_count: slots,
            header_length: PAGE_SIZE as u32 * (1 + slots % 3),
            pages_length: slots * PAGE_SIZE as u32,
            died_at,
        }
    }

    fn at(segment: u64, slot: u32) -> Location {
        Location {
            segment,
            start: slot * PAGE_SIZE as u32,
            length: PAGE_SIZE as u16,
        }
    }

    /// Segments 1 to `count`, each with `slots` slots, about 10 seconds apart.
    fn segments(random: &mut Random, count: u64, slots: u32) -> Vec<SegmentInfo> {
        let mut time = 1_766_000_000_000;
        (1..=count)
            .map(|sequence| {
                // Sometimes the clock goes back.
                time = time + 10_000 - random.below(20) as u64 * 600;
                let died_at = (random.below(4) == 0).then(|| sequence + random.below(1000) as u64);
                segment(sequence, time, slots, died_at)
            })
            .collect()
    }

    #[test]
    fn comes_back_the_same() {
        let mut random = Random::from_seed(3);
        let segments = segments(&mut random, 500, 300);
        let mut id = 0;
        let pages = (0..20_000)
            .map(|_| {
                id += 1 + random.below(3) as u64;
                let location = at(1 + random.below(500) as u64, random.below(300) as u32);
                let length = 1 + random.below(PAGE_SIZE) as u16;
                (PageId(id), Location { length, ..location })
            })
            .collect();
        let checkpoint = checkpoint(segments, pages);
        let bytes = checkpoint.encode().unwrap();
        assert_eq!(Checkpoint::decode(&bytes).unwrap(), checkpoint);
    }

    #[test]
    fn may_be_empty() {
        let checkpoint = checkpoint(Vec::new(), Vec::new());
        assert_eq!(
            Checkpoint::decode(&checkpoint.encode().unwrap()).unwrap(),
            checkpoint
        );
    }

    /// The estimate in docs/internals/03-segments.md: about 1–2 MB for the page map of 1 GB.
    #[test]
    fn a_gigabyte_of_scattered_pages_takes_about_two_megabytes() {
        let mut random = Random::from_seed(4);
        let segments = segments(&mut random, 1000, 4096);
        // The worst case: every page in another segment and slot than the one before.
        let pages = (1..=262_144)
            .map(|id| {
                let location = at(1 + random.below(1000) as u64, random.below(4096) as u32);
                (PageId(id), location)
            })
            .collect();
        let bytes = checkpoint(segments, pages).encode().unwrap();
        assert!(bytes.len() < 2_500_000, "{} bytes", bytes.len());
    }

    #[test]
    fn refuses_what_it_could_not_read_back() {
        let unordered = checkpoint(
            vec![segment(1, 0, 9, None)],
            vec![(PageId(5), at(1, 0)), (PageId(4), at(1, 1))],
        );
        assert!(unordered.encode().is_err());
        let segments = checkpoint(vec![segment(2, 0, 9, None), segment(2, 0, 9, None)], vec![]);
        assert!(segments.encode().is_err());
        let early = checkpoint(vec![segment(5, 0, 9, Some(4))], vec![]);
        assert!(early.encode().is_err());
    }

    #[test]
    fn refuses_pages_where_no_segment_is() {
        let missing = checkpoint(vec![segment(1, 0, 9, None)], vec![(PageId(1), at(2, 0))]);
        let bytes = missing.encode().unwrap();
        assert!(Checkpoint::decode(&bytes).is_err());
        let slot = checkpoint(vec![segment(1, 0, 9, None)], vec![(PageId(1), at(1, 9))]);
        assert!(Checkpoint::decode(&slot.encode().unwrap()).is_err());
    }

    #[test]
    fn finds_any_damage() {
        let mut random = Random::from_seed(5);
        let segments = segments(&mut random, 20, 10);
        let pages = (1..=50).map(|id| (PageId(id), at(1 + id % 20, (id % 10) as u32)));
        let bytes = checkpoint(segments, pages.collect()).encode().unwrap();
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x01;
            assert!(Checkpoint::decode(&damaged).is_err(), "damage at byte {at}");
        }
        for length in 0..bytes.len() {
            assert!(
                Checkpoint::decode(&bytes[..length]).is_err(),
                "cut at {length}"
            );
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut random = Random::from_seed(6);
        for _ in 0..10_000 {
            let mut bytes = random.bytes(200);
            if bytes.len() >= 12 {
                bytes[..8].copy_from_slice(MAGIC);
                bytes[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
                // A right checksum, so that the rest is read too.
                let at = bytes.len() - 4;
                let checksum = crc32fast::hash(&bytes[..at]);
                bytes[at..].copy_from_slice(&checksum.to_le_bytes());
            }
            let _ = Checkpoint::decode(&bytes);
        }
    }

    /// Version 2 was the same without the last change.
    #[test]
    fn reads_a_checkpoint_that_does_not_know_the_last_change() {
        let segments = vec![segment(1, 5, 9, None), segment(3, 9, 2, Some(4))];
        let mut expected = checkpoint(segments, vec![(PageId(4), at(1, 8))]);
        let mut bytes = expected.encode().unwrap();
        // After the magic, the version, the database, the sequence, the log and the time.
        let start = 8 + 4 + 16 + 3 * 8;
        assert_eq!(bytes[start..start + 8], expected.changed.to_le_bytes());
        bytes.drain(start..start + 8);
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        let end = bytes.len() - 4;
        let checksum = crc32fast::hash(&bytes[..end]);
        bytes[end..].copy_from_slice(&checksum.to_le_bytes());
        expected.changed = 9; // The time of segment 3.
        assert_eq!(Checkpoint::decode(&bytes).unwrap(), expected);
    }

    /// As version 1 of the format wrote it.
    #[test]
    fn reads_a_checkpoint_from_before_pages_were_compressed() {
        let mut expected = checkpoint(
            vec![segment(1, 5, 9, None), segment(3, 9, 2, Some(4))],
            vec![(PageId(4), at(1, 8)), (PageId(9), at(1, 0))],
        );
        expected.changed = 9; // The time of segment 3.
        let mut writer = Writer::default();
        writer.bytes(MAGIC);
        writer.u32(1);
        writer.bytes(&expected.database.0);
        for number in [3, expected.log, expected.time, expected.next_page_id] {
            writer.u64(number);
        }
        writer.branches(&expected.branches).unwrap();
        // Two segments: sequence, time, slots, pages of the header, and when it died.
        writer.varint(2);
        writer.varint(1);
        writer.signed(5);
        [9, 1, 0, 2]
            .into_iter()
            .for_each(|number| writer.varint(number));
        writer.signed(4);
        [2, 3, 2, 2]
            .into_iter()
            .for_each(|number| writer.varint(number));
        // Two pages: ID, segment and slot.
        writer.varint(4);
        writer.signed(1);
        writer.varint(8);
        writer.varint(5);
        writer.signed(0);
        writer.varint(0);
        writer.checksum();
        assert_eq!(Checkpoint::decode(&writer.0).unwrap(), expected);
    }
}
