//! The object of one flush: a header, and then the pages.
//!
//! ```text
//! header, padded with zeros to a multiple of PAGE_SIZE
//!   magic, format version, length of the header without padding
//!   database, sequence, writer, log, time, next page ID, branches
//!   sections: kind, length, content
//!   CRC-32 of all of the above
//! pages, one after the other
//!   whole, or if that is shorter: 1 (u8), LZ4 of the page
//! ```
//!
//! The header has the length of each page, so where one starts is the sum of those before. It
//! comes first and is padded, so that it can be read without the pages. A page has a checksum of
//! its own, with its ID, so one that is read from the wrong place is found, and there is no
//! other checksum here.
//!
//! The header has everything after the flush, with the root of every branch. So a segment
//! stands alone: it is the commit point of what is in it.
//!
//! In version 1, every page is whole, and there are no lengths.

use std::collections::BTreeMap;

use lz4_flex::block::{compress, decompress_into};

use super::checkpoint::{Location, read_places, write_places};
use super::encoding::{DatabaseId, Reader, Writer, check_kind, checked};
use crate::store::{Error, PAGE_SIZE, Page, PageId, Result, Root};

const MAGIC: &[u8; 8] = b"vdbsegm\0";
const FORMAT_VERSION: u32 = 2;

/// Magic, version and length, which is enough to know how much to read.
pub const PREFIX_LENGTH: usize = 16;

/// Longer headers are damaged. They grow with the number of pages and branches, and a flush
/// has some thousands of pages.
const MAX_HEADER_LENGTH: usize = 16 << 20;

/// What a section has. A version that does not know a kind refuses the segment, as it would
/// misunderstand it.
const PAGE_IDS: u32 = 1;
/// Pages of older segments that a restore brings back, and where they are.
const RESTORED: u32 = 2;
/// The length of each page. Not in version 1.
const LENGTHS: u32 = 3;

/// How a page is compressed, before what is compressed. There is only this way.
const LZ4: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentHeader {
    pub database: DatabaseId,
    pub sequence: u64,
    /// Random, and different for each time the database is opened. A writer knows its own
    /// segment by its bytes, so another writer must never make the same ones.
    pub writer: u64,
    /// The random ID of the local log of the writer, or 0 if it has none. With it, a log
    /// knows on the next start whether another writer wrote after it.
    pub log: u64,
    /// Milliseconds since 1970, when the flush began. Only for finding the segment of a time.
    pub time: u64,
    /// No page of any branch has this ID or a higher one.
    pub next_page_id: u64,
    pub branches: BTreeMap<String, Root>,
    /// In increasing order.
    pub pages: Vec<PageId>,
    /// How many bytes each of `pages` takes. [`encode`] sets this.
    pub lengths: Vec<u16>,
    /// Pages in other segments that GC had forgotten, and that are needed again, in increasing
    /// order of their IDs.
    pub restored: Vec<(PageId, Location)>,
}

impl SegmentHeader {
    /// Returns the header, already padded.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut writer = Writer::default();
        writer.bytes(MAGIC);
        writer.u32(FORMAT_VERSION);
        // The length, once it is known.
        writer.u32(0);
        writer.bytes(&self.database.0);
        writer.u64(self.sequence);
        writer.u64(self.writer);
        writer.u64(self.log);
        writer.u64(self.time);
        writer.u64(self.next_page_id);
        writer.branches(&self.branches)?;

        let mut page_list = Writer::default();
        page_ids(&mut page_list, &self.pages)?;
        let mut lengths = Writer::default();
        for length in &self.lengths {
            lengths.varint((*length).into());
        }
        let mut sections = vec![(PAGE_IDS, page_list), (LENGTHS, lengths)];
        if !self.restored.is_empty() {
            let mut places = Writer::default();
            write_places(&mut places, &self.restored)?;
            sections.push((RESTORED, places));
        }
        writer.u32(sections.len() as u32);
        for (kind, section) in sections {
            writer.u32(kind);
            writer.u32(section.0.len() as u32);
            writer.bytes(&section.0);
        }

        let length = writer.0.len() + 4;
        if length > MAX_HEADER_LENGTH {
            return Err(Error::InvalidCommit(
                "too many pages or branches for one segment",
            ));
        }
        writer.0[12..16].copy_from_slice(&(length as u32).to_le_bytes());
        writer.checksum();
        writer.0.resize(padded(length), 0);
        Ok(writer.0)
    }

    /// Returns the length of the header with its padding, from the first [`PREFIX_LENGTH`]
    /// bytes of the segment. The pages start there.
    pub fn length(prefix: &[u8]) -> Result<usize> {
        let mut reader = Reader(prefix);
        check_kind(&mut reader, MAGIC, FORMAT_VERSION)?;
        let length = reader.u32()? as usize;
        if !(PREFIX_LENGTH + 4..=MAX_HEADER_LENGTH).contains(&length) {
            return Err(Error::CorruptObject("the length of its header is wrong"));
        }
        Ok(padded(length))
    }

    /// Reads the header from the start of the segment, which must be at least as long as its
    /// [`length`](Self::length). Bytes after it are not looked at.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let prefix = bytes
            .get(..PREFIX_LENGTH)
            .ok_or(Error::CorruptObject("too short for a segment"))?;
        let padded_length = Self::length(prefix)?;
        let length = u32::from_le_bytes(prefix[12..16].try_into().expect("4 bytes")) as usize;
        let header = bytes
            .get(..padded_length)
            .ok_or(Error::CorruptObject("too short for its header"))?;
        if header[length..].iter().any(|byte| *byte != 0) {
            return Err(Error::CorruptObject(
                "the padding of its header is not zero",
            ));
        }
        let mut reader = Reader(checked(&header[..length])?);
        reader.bytes(8)?;
        let version = reader.u32()?;
        reader.u32()?;
        let database = DatabaseId(reader.array()?);
        let sequence = reader.u64()?;
        let writer = reader.u64()?;
        let log = reader.u64()?;
        let time = reader.u64()?;
        let next_page_id = reader.u64()?;
        let branches = reader.branches()?;
        let (mut pages, mut lengths, mut restored) = (None, None, None);
        for _ in 0..reader.u32()? {
            let kind = reader.u32()?;
            let length = reader.u32()? as usize;
            let mut section = Reader(reader.bytes(length)?);
            match kind {
                PAGE_IDS if pages.is_none() => pages = Some(read_page_ids(&mut section)?),
                PAGE_IDS => return Err(Error::CorruptObject("two lists of pages")),
                LENGTHS if lengths.is_none() && version > 1 => {
                    lengths = Some(read_lengths(&mut section)?);
                }
                RESTORED if restored.is_none() => {
                    restored = Some(read_places(&mut section, version)?);
                }
                RESTORED => return Err(Error::CorruptObject("two lists of restored pages")),
                _ => {
                    return Err(Error::CorruptObject(
                        "it has a section that this version does not know",
                    ));
                }
            }
            section.end()?;
        }
        reader.end()?;
        let pages: Vec<_> = pages.ok_or(Error::CorruptObject("it has no list of pages"))?;
        let lengths = match version {
            1 => vec![PAGE_SIZE as u16; pages.len()],
            _ => lengths.unwrap_or_default(),
        };
        if lengths.len() != pages.len() {
            return Err(Error::CorruptObject("not every page has a length"));
        }
        if total(&lengths) > u32::MAX.into() {
            return Err(Error::CorruptObject("its pages are too long"));
        }
        Ok(Self {
            database,
            sequence,
            writer,
            log,
            time,
            next_page_id,
            branches,
            pages,
            lengths,
            restored: restored.unwrap_or_default(),
        })
    }
}

impl SegmentHeader {
    /// Each page, and where it is.
    pub fn places(&self) -> impl Iterator<Item = (PageId, Location)> {
        let mut start = 0;
        self.pages
            .iter()
            .zip(&self.lengths)
            .map(move |(id, length)| {
                let location = Location {
                    segment: self.sequence,
                    start,
                    length: *length,
                };
                // Without an overflow, as the total is checked.
                start += u32::from(*length);
                (*id, location)
            })
    }

    /// How many bytes the pages take.
    pub fn pages_length(&self) -> u32 {
        total(&self.lengths) as u32
    }
}

fn total(lengths: &[u16]) -> u64 {
    lengths.iter().copied().map(u64::from).sum()
}

/// Returns the whole segment: the header and then `pages`, which are those of `header.pages`
/// in the same order. Sets `header.lengths`.
pub fn encode(header: &mut SegmentHeader, pages: &[Page]) -> Result<Vec<u8>> {
    if pages.len() != header.pages.len() {
        return Err(Error::InvalidCommit("each page of a segment needs its ID"));
    }
    let mut packed = Vec::with_capacity(pages.len() * PAGE_SIZE / 2);
    header.lengths = pages.iter().map(|page| pack(page, &mut packed)).collect();
    if u32::try_from(packed.len()).is_err() {
        return Err(Error::InvalidCommit("too many pages for one segment"));
    }
    let mut bytes = header.encode()?;
    bytes.extend_from_slice(&packed);
    Ok(bytes)
}

/// Adds a page to `bytes`, compressed if that is shorter. Returns how long it is there.
fn pack(page: &Page, bytes: &mut Vec<u8>) -> u16 {
    let start = bytes.len();
    bytes.push(LZ4);
    bytes.extend_from_slice(&compress(page.bytes()));
    // The page is never in memory again in the same way, so a mistake must be found now.
    let is_right = || unpack(&bytes[start..]).is_ok_and(|unpacked| unpacked == *page);
    if bytes.len() - start >= PAGE_SIZE || !is_right() {
        bytes.truncate(start);
        bytes.extend_from_slice(page.bytes());
    }
    (bytes.len() - start) as u16
}

/// Reads a page of a segment. Whether it is the right one, only its own checksum says.
pub fn unpack(bytes: &[u8]) -> Result<Page> {
    const DAMAGED: Error = Error::CorruptObject("a page cannot be decompressed");
    if let Ok(page) = bytes.try_into() {
        return Ok(Page::new(page));
    }
    let Some((&LZ4, packed)) = bytes.split_first() else {
        return Err(DAMAGED);
    };
    let mut page = [0; PAGE_SIZE];
    match decompress_into(packed, &mut page) {
        Ok(PAGE_SIZE) => Ok(Page::new(&page)),
        _ => Err(DAMAGED),
    }
}

/// Reads a whole segment. Only tests need it.
#[cfg(test)]
pub fn decode(bytes: &[u8]) -> Result<(SegmentHeader, Vec<Page>)> {
    let header = SegmentHeader::decode(bytes)?;
    let packed = &bytes[SegmentHeader::length(bytes)?..];
    if packed.len() != header.pages_length() as usize {
        return Err(Error::CorruptObject("its pages do not match its header"));
    }
    let page = |(_, at): (_, Location)| unpack(&packed[at.start as usize..at.end() as usize]);
    let pages = header.places().map(page).collect::<Result<_>>()?;
    Ok((header, pages))
}

fn padded(length: usize) -> usize {
    length.div_ceil(PAGE_SIZE) * PAGE_SIZE
}

/// The count, the first ID, and then each difference to the one before, which is at least
/// one.
fn page_ids(writer: &mut Writer, ids: &[PageId]) -> Result<()> {
    writer.varint(ids.len() as u64);
    let mut previous = None;
    for id in ids {
        match previous {
            None => writer.varint(id.0),
            Some(previous) if id.0 > previous => writer.varint(id.0 - previous),
            Some(_) => {
                return Err(Error::InvalidCommit(
                    "the pages of a segment must be in increasing order",
                ));
            }
        }
        previous = Some(id.0);
    }
    Ok(())
}

fn read_page_ids(reader: &mut Reader) -> Result<Vec<PageId>> {
    let count = reader.count()?;
    let mut ids = Vec::with_capacity(count);
    let mut previous: Option<u64> = None;
    for _ in 0..count {
        let id = match previous {
            None => reader.varint()?,
            Some(previous) => match reader.varint()? {
                0 => return Err(Error::CorruptObject("its pages are not in order")),
                step => previous
                    .checked_add(step)
                    .ok_or(Error::CorruptObject("a page ID is too large"))?,
            },
        };
        ids.push(PageId(id));
        previous = Some(id);
    }
    Ok(ids)
}

/// As many as there are until the end.
fn read_lengths(section: &mut Reader) -> Result<Vec<u16>> {
    let mut lengths = Vec::new();
    while !section.0.is_empty() {
        let length = section.varint()?;
        if !(1..=PAGE_SIZE as u64).contains(&length) {
            return Err(Error::CorruptObject("a page has a wrong length"));
        }
        lengths.push(length as u16);
    }
    Ok(lengths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::Version, test_util::Random};

    fn header(pages: Vec<PageId>) -> SegmentHeader {
        let root = |version, page| Root {
            version: Version(version),
            page,
        };
        SegmentHeader {
            database: DatabaseId([7; 16]),
            sequence: 42,
            writer: 0x1234_5678_9abc_def0,
            log: 0x0fed_cba9_8765_4321,
            time: 1_766_000_000_000,
            next_page_id: 1 << 40,
            branches: BTreeMap::from([
                ("main".to_owned(), root(9, Some(PageId(1 << 33)))),
                ("empty".to_owned(), root(0, None)),
                ("ស្រុក".to_owned(), root(u64::MAX, Some(PageId(0)))),
            ]),
            pages,
            lengths: Vec::new(),
            restored: Vec::new(),
        }
    }

    #[test]
    fn restored_pages_round_trip() {
        let place = |segment, start| Location {
            segment,
            start,
            length: 77,
        };
        let mut header = SegmentHeader {
            restored: vec![
                (PageId(3), place(40, 7)),
                (PageId(4), place(2, 0)),
                (PageId(1 << 33), place(41, u32::MAX)),
            ],
            ..header(vec![PageId(9)])
        };
        let bytes = encode(&mut header, &[page(1)]).unwrap();
        assert_eq!(SegmentHeader::decode(&bytes).unwrap(), header);
    }

    fn page(fill: u8) -> Page {
        Page::new(&[fill; PAGE_SIZE])
    }

    #[test]
    fn comes_back_the_same() {
        let ids = vec![PageId(1), PageId(2), PageId(300), PageId(1 << 50)];
        let mut random = Random::from_seed(1);
        let noise = Page::new(&std::array::from_fn(|_| random.below(256) as u8));
        // One of them cannot be compressed.
        let pages = vec![page(1), noise, page(3), page(4)];
        let mut header = header(ids);
        let bytes = encode(&mut header, &pages).unwrap();
        assert_eq!(decode(&bytes).unwrap(), (header.clone(), pages));

        let length = SegmentHeader::length(&bytes[..PREFIX_LENGTH]).unwrap();
        assert_eq!(length % PAGE_SIZE, 0);
        assert!(bytes.len() < length + PAGE_SIZE + 200, "{}", bytes.len());
        assert_eq!(usize::from(header.lengths[1]), PAGE_SIZE);
        // Each page is where it should be, and the header alone is enough.
        let at = header.places().nth(2).unwrap().1;
        let found = &bytes[length + at.start as usize..length + at.end() as usize];
        assert_eq!(unpack(found).unwrap(), page(3));
        assert_eq!(SegmentHeader::decode(&bytes[..length]).unwrap(), header);
    }

    #[test]
    fn may_have_no_pages() {
        let mut header = header(Vec::new());
        let bytes = encode(&mut header, &[]).unwrap();
        assert_eq!(bytes.len(), PAGE_SIZE);
        assert_eq!(decode(&bytes).unwrap(), (header, Vec::new()));
    }

    #[test]
    fn a_large_header_is_still_padded() {
        let ids: Vec<_> = (0..20_000).map(|i| PageId(i * 1000)).collect();
        let mut header = header(ids.clone());
        header.lengths = vec![9; ids.len()];
        let bytes = header.encode().unwrap();
        assert!(bytes.len() > PAGE_SIZE);
        assert_eq!(bytes.len() % PAGE_SIZE, 0);
        assert_eq!(SegmentHeader::decode(&bytes).unwrap().pages, ids);
    }

    #[test]
    fn refuses_pages_out_of_order_or_without_ids() {
        let unordered = header(vec![PageId(2), PageId(1)]);
        assert!(unordered.encode().is_err());
        let twice = header(vec![PageId(2), PageId(2)]);
        assert!(twice.encode().is_err());
        assert!(encode(&mut header(vec![PageId(1)]), &[]).is_err());
    }

    #[test]
    fn finds_any_damage_to_the_header() {
        let mut header = header(vec![PageId(5), PageId(6)]);
        let bytes = encode(&mut header, &[page(1), page(2)]).unwrap();
        let length = SegmentHeader::length(&bytes).unwrap();
        for at in 0..length {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x10;
            assert!(decode(&damaged).is_err(), "damage at byte {at}");
        }
    }

    #[test]
    fn finds_a_segment_that_was_cut() {
        let bytes = encode(&mut header(vec![PageId(5)]), &[page(1)]).unwrap();
        for length in 0..bytes.len() {
            assert!(decode(&bytes[..length]).is_err(), "cut at {length}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(&longer).is_err());
    }

    #[test]
    fn says_what_is_wrong() {
        let bytes = header(Vec::new()).encode().unwrap();
        let reason = |bytes: &[u8]| match SegmentHeader::decode(bytes) {
            Err(Error::CorruptObject(reason)) => reason,
            other => panic!("{other:?}"),
        };
        let mut newer = bytes.clone();
        newer[8] = FORMAT_VERSION as u8 + 1;
        assert_eq!(reason(&newer), "made by a newer version of visaldb");
        let mut other = bytes.clone();
        other[0] = b'x';
        assert_eq!(reason(&other), "not the kind of object that was expected");
    }

    #[test]
    fn refuses_a_section_it_does_not_know() {
        let mut header = header(vec![PageId(1)]);
        header.lengths = vec![9];
        let mut bytes = header.encode().unwrap();
        let length = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        // Turn the kind of the first section into an unknown one, and fix the checksum.
        let pages = {
            let mut writer = Writer::default();
            page_ids(&mut writer, &header.pages).unwrap();
            writer.0.len()
        };
        // The other section has one byte.
        let kind_at = length - 4 - (8 + 1) - pages - 8;
        assert_eq!(bytes[kind_at..kind_at + 4], PAGE_IDS.to_le_bytes());
        bytes[kind_at..kind_at + 4].copy_from_slice(&99u32.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[..length - 4]);
        bytes[length - 4..length].copy_from_slice(&checksum.to_le_bytes());
        match SegmentHeader::decode(&bytes) {
            Err(Error::CorruptObject(reason)) => assert!(reason.contains("section")),
            other => panic!("{other:?}"),
        }
    }

    /// Random content behind a right magic, length, padding and checksum, so that the parser
    /// itself gets it, not only the checks in front of it.
    #[test]
    fn random_headers_never_panic() {
        let mut random = Random::from_seed(2);
        let mut good = header(vec![PageId(3), PageId(9)]);
        good.lengths = vec![100, 4096];
        let good = good.encode().unwrap();
        let good_length = u32::from_le_bytes(good[12..16].try_into().unwrap()) as usize;
        let mut read = 0;
        for _ in 0..10_000 {
            // Either a good header with a few bytes changed, or random bytes.
            let mut content = if random.below(2) == 0 {
                good[PREFIX_LENGTH..good_length - 4].to_vec()
            } else {
                random.bytes(300)
            };
            for _ in 0..=random.below(4) {
                if !content.is_empty() {
                    let at = random.below(content.len());
                    content[at] = random.next() as u8;
                }
            }
            let length = PREFIX_LENGTH + content.len() + 4;
            let mut bytes = Vec::new();
            bytes.extend_from_slice(MAGIC);
            bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
            bytes.extend_from_slice(&(length as u32).to_le_bytes());
            bytes.extend_from_slice(&content);
            bytes.extend_from_slice(&crc32fast::hash(&bytes).to_le_bytes());
            bytes.resize(padded(length), 0);
            match SegmentHeader::decode(&bytes) {
                Err(Error::CorruptObject("its checksum does not match")) => {
                    panic!("the test should get past the checksum")
                }
                Ok(_) => read += 1,
                Err(_) => {}
            }
            let _ = decode(&bytes);
        }
        // Changes to numbers such as the sequence still make a header, so some are read
        // whole: the parser was really reached.
        assert!(read > 100, "{read}");
    }

    /// As version 1 of the format wrote it.
    #[test]
    fn reads_a_segment_from_before_pages_were_compressed() {
        let mut expected = header(vec![PageId(5), PageId(8)]);
        expected.lengths = vec![PAGE_SIZE as u16; 2];
        let place = Location::of_slot(40, 7).unwrap();
        expected.restored = vec![(PageId(3), place)];
        let mut writer = Writer::default();
        writer.bytes(MAGIC);
        writer.u32(1);
        writer.u32(0);
        writer.bytes(&expected.database.0);
        let numbers = [
            expected.sequence,
            expected.writer,
            expected.log,
            expected.time,
        ];
        numbers.into_iter().for_each(|number| writer.u64(number));
        writer.u64(expected.next_page_id);
        writer.branches(&expected.branches).unwrap();
        writer.u32(2);
        // The count, the first ID, and the difference to it.
        writer.u32(PAGE_IDS);
        writer.u32(3);
        writer.bytes(&[2, 5, 3]);
        // The count, the ID, the segment as a signed number, and the slot.
        writer.u32(RESTORED);
        writer.u32(4);
        writer.bytes(&[1, 3, 80, 7]);
        let length = writer.0.len() + 4;
        writer.0[12..16].copy_from_slice(&(length as u32).to_le_bytes());
        writer.checksum();
        writer.0.resize(PAGE_SIZE, 0);
        let pages = vec![page(1), page(2)];
        for page in &pages {
            writer.bytes(page.bytes());
        }
        assert_eq!(decode(&writer.0).unwrap(), (expected, pages));
    }

    #[test]
    fn damaged_pages_never_panic() {
        let mut random = Random::from_seed(3);
        let mut packed = Vec::new();
        pack(&page(7), &mut packed);
        assert!(packed.len() < 100);
        for _ in 0..10_000 {
            let mut damaged = packed.clone();
            let at = random.below(damaged.len());
            damaged[at] = random.below(256) as u8;
            damaged.truncate(random.below(damaged.len() + 1));
            let _ = unpack(&damaged);
        }
        assert!(unpack(&[]).is_err());
        assert!(unpack(&[2, 0]).is_err());
    }
}
