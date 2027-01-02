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
//! That is too much to write after every 100 segments of a large database. So most checkpoints
//! only have what changed since a **full** one, their `base`, and are read on top of it:
//!
//! ```text
//! ... next page ID, the sequence of the base, branches
//! segments: all of them, as above
//! page map: only the pages that are somewhere else than the base says
//! forgotten: count, then for each page of the base that is no longer in use, the difference
//!            to the page ID before
//! CRC-32 of all of the above
//! ```
//!
//! Each of them has everything since the base, and not since the checkpoint before it. So two
//! objects are enough for any of them, and no checkpoint needs another one of its kind.

use std::collections::BTreeMap;

use super::encoding::{DatabaseId, Reader, Writer, check_kind, checked};
use crate::store::{Error, PAGE_SIZE, PageId, Result, Root};

const MAGIC: &[u8; 8] = b"vdbchkp\0";
/// Of a full one, which has every page.
const FORMAT_VERSION: u32 = 3;
/// Of one that is read on top of a full one.
const ON_A_BASE: u32 = 4;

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
    /// only have moved pages, or been written when the database was opened.
    pub changed: u64,
    pub next_page_id: u64,
    pub branches: BTreeMap<String, Root>,
    /// In increasing order of sequence.
    pub segments: Vec<SegmentInfo>,
    /// In increasing order of page ID. Each is in one of `segments`.
    pub pages: Vec<(PageId, Location)>,
    /// The full checkpoint that this one is read on top of, or 0 if it is full itself. Then
    /// `pages` only has those that the base does not have at the same place.
    pub base: u64,
    /// The pages of the base that are no longer in use, in increasing order. None if full.
    pub forgotten: Vec<PageId>,
}

impl Checkpoint {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut writer = Writer::default();
        writer.bytes(MAGIC);
        let is_after = self.base != 0 && self.base >= self.sequence;
        if is_after || self.base == 0 && !self.forgotten.is_empty() {
            return Err(Error::InvalidCommit("a checkpoint has a wrong base"));
        }
        // A full one is what it always was, so that older versions can read it.
        writer.u32(if self.base == 0 {
            FORMAT_VERSION
        } else {
            ON_A_BASE
        });
        writer.bytes(&self.database.0);
        writer.u64(self.sequence);
        writer.u64(self.log);
        writer.u64(self.time);
        writer.u64(self.changed);
        writer.u64(self.next_page_id);
        if self.base != 0 {
            writer.u64(self.base);
        }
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
        if self.base != 0 {
            writer.varint(self.forgotten.len() as u64);
            let mut before = None;
            for page in &self.forgotten {
                if before.is_some_and(|before| page.0 <= before) {
                    return Err(Error::InvalidCommit("pages must be in increasing order"));
                }
                writer.varint(page.0 - before.unwrap_or(0));
                before = Some(page.0);
            }
        }
        writer.checksum();
        Ok(writer.0)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let is_full = bytes.get(8..12) == Some(FORMAT_VERSION.to_le_bytes().as_slice());
        let version = if is_full { FORMAT_VERSION } else { ON_A_BASE };
        check_kind(&mut Reader(bytes), MAGIC, version)?;
        let mut reader = Reader(&checked(bytes)?[12..]);
        let database = DatabaseId(reader.array()?);
        let sequence = reader.u64()?;
        let log = reader.u64()?;
        let time = reader.u64()?;
        let changed = reader.u64()?;
        let next_page_id = reader.u64()?;
        let malformed = Error::CorruptObject("malformed, although its checksum is right");
        let base = if is_full { 0 } else { reader.u64()? };
        if !is_full && (base == 0 || base >= sequence) {
            return Err(malformed);
        }
        let branches = reader.branches()?;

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
            let pages_length = u32::try_from(reader.varint()?)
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

        let pages = read_places(&mut reader)?;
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
        let mut forgotten: Vec<PageId> = Vec::new();
        if !is_full {
            let count = reader.count()?;
            forgotten.reserve(count);
            for _ in 0..count {
                let step = reader.varint()?;
                let before = forgotten.last().map(|page| page.0);
                if step == 0 && before.is_some() {
                    return Err(Error::CorruptObject("its pages are not in order"));
                }
                let id = before.unwrap_or(0).checked_add(step);
                forgotten.push(PageId(
                    id.ok_or(Error::CorruptObject("a page ID is too large"))?,
                ));
            }
        }
        reader.end()?;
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
            base,
            forgotten,
        })
    }

    /// Puts this one on top of its base, which gives the page map of this one. `base` and
    /// `forgotten` stay as they are, for whoever writes the next one on the same base.
    pub fn on(mut self, base: Checkpoint) -> Result<Self> {
        if self.base != base.sequence || base.base != 0 || self.database != base.database {
            return Err(Error::CorruptObject(
                "a checkpoint is not on top of the one that it names",
            ));
        }
        let is_known = |location: &Location| {
            let by_sequence = |info: &SegmentInfo| info.sequence;
            (self.segments)
                .binary_search_by_key(&location.segment, by_sequence)
                .is_ok()
        };
        let mut pages = Vec::with_capacity(base.pages.len() + self.pages.len());
        let mut changed = std::mem::take(&mut self.pages).into_iter().peekable();
        let mut forgotten = self.forgotten.iter().peekable();
        for (id, location) in base.pages {
            while let Some(page) = changed.next_if(|(changed, _)| *changed < id) {
                pages.push(page);
            }
            while forgotten.next_if(|forgotten| **forgotten < id).is_some() {}
            if let Some(page) = changed.next_if(|(changed, _)| *changed == id) {
                pages.push(page);
            // A segment that is gone had no page in use: what the base has of it is garbage
            // that nobody said, as after a crash.
            } else if forgotten.peek() != Some(&&id) && is_known(&location) {
                pages.push((id, location));
            }
        }
        pages.extend(changed);
        self.pages = pages;
        Ok(self)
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

/// Reads what [`write_places`] wrote.
pub fn read_places(reader: &mut Reader) -> Result<Vec<(PageId, Location)>> {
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
        let end = previous.map_or(0, |previous| previous.1.end() as i64);
        let start = end.checked_add(reader.signed()?);
        let start = start.and_then(|start| u32::try_from(start).ok());
        let length = u16::try_from(reader.varint()?).ok();
        let location = Location {
            segment,
            start: start.ok_or(Error::CorruptObject("a page starts at a wrong place"))?,
            length: length
                .filter(|length| (1..=PAGE_SIZE as u16).contains(length))
                .ok_or(Error::CorruptObject("a page has a wrong length"))?,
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
            base: 0,
            forgotten: Vec::new(),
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
    fn one_on_a_base_comes_back_and_gives_the_page_map_with_it() {
        let list = |count| (1..=count).map(|sequence| segment(sequence, sequence, 9, None));
        let base = checkpoint(
            list(3).collect(),
            vec![
                (PageId(1), at(1, 0)),
                (PageId(2), at(1, 1)),
                (PageId(4), at(2, 0)),
                (PageId(5), at(3, 0)),
                (PageId(6), at(3, 1)),
            ],
        );
        // Without segment 2, which reclaim has deleted: page 4 was garbage that nobody said.
        let segments: Vec<_> = list(5).filter(|info| info.sequence != 2).collect();
        let mut changed = checkpoint(
            segments,
            // Page 2 was moved, page 3 was brought back, and 7 and 9 are new.
            vec![
                (PageId(2), at(4, 0)),
                (PageId(3), at(1, 2)),
                (PageId(7), at(4, 1)),
                (PageId(9), at(5, 0)),
            ],
        );
        changed.base = 3;
        changed.forgotten = vec![PageId(5), PageId(8)];
        let bytes = changed.encode().unwrap();
        assert_eq!(Checkpoint::decode(&bytes).unwrap(), changed);
        // A full one is what it always was.
        assert_eq!(base.encode().unwrap()[8..12], FORMAT_VERSION.to_le_bytes());
        assert_eq!(bytes[8..12], ON_A_BASE.to_le_bytes());

        let whole = changed.clone().on(base.clone()).unwrap();
        assert_eq!(
            whole.pages,
            vec![
                (PageId(1), at(1, 0)),
                (PageId(2), at(4, 0)),
                (PageId(3), at(1, 2)),
                (PageId(6), at(3, 1)),
                (PageId(7), at(4, 1)),
                (PageId(9), at(5, 0)),
            ]
        );
        assert_eq!((whole.sequence, whole.base), (5, 3));
        assert_eq!(whole.segments, changed.segments);

        // Only on the one that it names, and never on one that is not full.
        let mut other = base.clone();
        other.segments.pop();
        other.pages.truncate(3);
        other.sequence = 2;
        assert!(changed.clone().on(other).is_err());
        assert!(changed.clone().on(changed.clone()).is_err());
        // The base is before it, and a full one has nothing that was forgotten.
        let mut wrong = changed.clone();
        wrong.base = 5;
        assert!(wrong.encode().is_err());
        let mut wrong = base;
        wrong.forgotten = vec![PageId(1)];
        assert!(wrong.encode().is_err());
        changed.forgotten = vec![PageId(8), PageId(5)];
        assert!(changed.encode().is_err());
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

    /// Versions 1 and 2 were never in a release, and nothing reads them.
    #[test]
    fn refuses_other_versions_of_the_format() {
        let bytes = checkpoint(vec![segment(1, 5, 9, None)], Vec::new())
            .encode()
            .unwrap();
        let reason = |version: u32| {
            let mut bytes = bytes.clone();
            bytes[8..12].copy_from_slice(&version.to_le_bytes());
            match Checkpoint::decode(&bytes) {
                Err(Error::CorruptObject(reason)) => reason,
                other => panic!("{other:?}"),
            }
        };
        for older in 0..FORMAT_VERSION {
            assert_eq!(reason(older), "in a format that is no longer known");
        }
        assert_eq!(reason(ON_A_BASE + 1), "made by a newer version of visaldb");
    }
}
