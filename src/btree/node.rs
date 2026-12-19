//! How tree nodes are laid out inside a page. All integers are little-endian.
//!
//! ```text
//! | header | offsets, in key order -> |  free space  | <- records |
//!
//! Header:    level(1) | format version(1) | record count(2) | records start(2)
//!            | prefix length(2) | checksum(4)
//! Leaf:      flags(1) | key length(2) | value length(2) | key | value
//! Internal:  child page ID(8) | flags(1 byte) + record count(7 bytes)
//!            | key length(2) | key
//! ```
//!
//! Level 0 is a leaf. An internal record's key is a lower bound for the keys
//! under its child. The first one is empty, which sorts before everything.
//!
//! Prefix length is reserved for prefix compression and is always 0 for now.

use std::ops::Range;

use crate::store::{Error, PAGE_SIZE, Page, PageId, Result};

/// Largest key plus value in a leaf. A page always fits at least three records
/// of this size, which splitting relies on.
pub const MAX_RECORD_SIZE: usize = 1024;

const FORMAT_VERSION: u8 = 1;
const HEADER_SIZE: usize = 12;
const OFFSET_SIZE: usize = 2;
const LEAF_HEAD: usize = 5;
const INTERNAL_HEAD: usize = 18;
const CHECKSUM: Range<usize> = 8..12;

/// Space for records in a page, counted by the `*_record_size` functions.
pub const CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

/// Space a leaf record takes, including its offset.
pub fn leaf_record_size(key: &[u8], value: &[u8]) -> usize {
    OFFSET_SIZE + LEAF_HEAD + key.len() + value.len()
}

/// Space an internal record takes, including its offset.
pub fn internal_record_size(key: &[u8]) -> usize {
    OFFSET_SIZE + INTERNAL_HEAD + key.len()
}

/// What a parent knows about everything under one child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// Number of leaf records.
    pub count: u64,
    /// True only if no leaf record points to overflow pages. GC relies on this
    /// to skip reading leaves, so when unsure it must be false.
    pub no_overflow: bool,
}

impl Summary {
    const MAX_COUNT: u64 = (1 << 56) - 1;
    const NO_OVERFLOW: u64 = 1 << 56;

    fn encode(self) -> u64 {
        assert!(self.count <= Self::MAX_COUNT, "record count overflow");
        self.count
            | if self.no_overflow {
                Self::NO_OVERFLOW
            } else {
                0
            }
    }

    fn decode(bits: u64) -> Self {
        Self {
            count: bits & Self::MAX_COUNT,
            no_overflow: bits & Self::NO_OVERFLOW != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Child {
    pub page: PageId,
    pub summary: Summary,
}

/// A decoded page. Records are read from the page in place, without copying.
#[derive(Debug)]
pub enum Node {
    Leaf(Leaf),
    Internal(Internal),
}

impl Node {
    pub fn open(page: Page) -> Result<Self> {
        let bytes = page.bytes();
        if read_array(bytes, CHECKSUM.start) != checksum(bytes).to_le_bytes() {
            return Err(Error::CorruptPage("checksum does not match"));
        }
        if bytes[1] != FORMAT_VERSION {
            return Err(Error::CorruptPage("unknown format version"));
        }
        if read_u16(bytes, 6) != 0 {
            return Err(Error::CorruptPage("prefix compression is not supported"));
        }
        Ok(match bytes[0] {
            0 => Node::Leaf(Leaf(page)),
            _ => Node::Internal(Internal(page)),
        })
    }

    pub fn level(&self) -> u8 {
        match self {
            Node::Leaf(_) => 0,
            Node::Internal(node) => node.level(),
        }
    }
}

#[derive(Debug)]
pub struct Leaf(Page);

impl Leaf {
    pub fn len(&self) -> usize {
        record_count(&self.0)
    }

    /// Returns the key and value at `index`.
    pub fn get(&self, index: usize) -> (&[u8], &[u8]) {
        let record = record(&self.0, index);
        let key_end = LEAF_HEAD + read_u16(record, 1);
        let value_end = key_end + read_u16(record, 3);
        (&record[LEAF_HEAD..key_end], &record[key_end..value_end])
    }

    /// Returns `Ok` with the index of `key`, or `Err` with the index where it
    /// would be inserted.
    pub fn search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        let index = partition_point(self.len(), |i| self.get(i).0 < key);
        if index < self.len() && self.get(index).0 == key {
            Ok(index)
        } else {
            Err(index)
        }
    }
}

#[derive(Debug)]
pub struct Internal(Page);

impl Internal {
    /// Height above the leaves. The children of a level 1 node are leaves.
    pub fn level(&self) -> u8 {
        self.0.bytes()[0]
    }

    pub fn len(&self) -> usize {
        record_count(&self.0)
    }

    /// Returns the lower bound key and the child at `index`.
    pub fn get(&self, index: usize) -> (&[u8], Child) {
        let record = record(&self.0, index);
        let key_end = INTERNAL_HEAD + read_u16(record, 16);
        let child = Child {
            page: PageId(u64::from_le_bytes(read_array(record, 0))),
            summary: Summary::decode(u64::from_le_bytes(read_array(record, 8))),
        };
        (&record[INTERNAL_HEAD..key_end], child)
    }

    /// Returns the index of the only child that can contain `key`.
    pub fn search(&self, key: &[u8]) -> usize {
        // The first key is empty, so at least one key is always <= `key`.
        partition_point(self.len(), |i| self.get(i).0 <= key) - 1
    }
}

/// Builds a leaf from records pushed in key order.
pub struct LeafBuilder(Builder);

impl LeafBuilder {
    pub fn new() -> Self {
        Self(Builder::new())
    }

    /// Returns false, adding nothing, if the record does not fit.
    #[must_use]
    pub fn push(&mut self, key: &[u8], value: &[u8]) -> bool {
        debug_assert!(key.len() + value.len() <= MAX_RECORD_SIZE);
        let mut head = [0; LEAF_HEAD]; // The flags byte stays 0: no overflow.
        head[1..3].copy_from_slice(&(key.len() as u16).to_le_bytes());
        head[3..5].copy_from_slice(&(value.len() as u16).to_le_bytes());
        self.0.push(&head, key, value)
    }

    pub fn finish(self) -> Page {
        self.0.finish(0)
    }
}

/// Builds an internal node from children pushed in key order.
pub struct InternalBuilder {
    builder: Builder,
    level: u8,
}

impl InternalBuilder {
    pub fn new(level: u8) -> Self {
        assert!(level > 0, "level 0 is a leaf");
        Self {
            builder: Builder::new(),
            level,
        }
    }

    /// Returns false, adding nothing, if the record does not fit. The first
    /// key must be empty.
    #[must_use]
    pub fn push(&mut self, key: &[u8], child: Child) -> bool {
        debug_assert!(key.len() <= MAX_RECORD_SIZE);
        debug_assert!(self.builder.count > 0 || key.is_empty());
        let mut head = [0; INTERNAL_HEAD];
        head[0..8].copy_from_slice(&child.page.0.to_le_bytes());
        head[8..16].copy_from_slice(&child.summary.encode().to_le_bytes());
        head[16..18].copy_from_slice(&(key.len() as u16).to_le_bytes());
        self.builder.push(&head, key, &[])
    }

    pub fn finish(self) -> Page {
        debug_assert!(self.builder.count > 0);
        self.builder.finish(self.level)
    }
}

struct Builder {
    bytes: Box<[u8; PAGE_SIZE]>,
    count: usize,
    records_start: usize,
    last_key: Range<usize>,
}

impl Builder {
    fn new() -> Self {
        Self {
            bytes: Box::new([0; PAGE_SIZE]),
            count: 0,
            records_start: PAGE_SIZE,
            last_key: 0..0,
        }
    }

    fn push(&mut self, head: &[u8], key: &[u8], value: &[u8]) -> bool {
        debug_assert!(
            self.count == 0 || &self.bytes[self.last_key.clone()] < key,
            "keys must be pushed in order"
        );
        let offset_at = HEADER_SIZE + self.count * OFFSET_SIZE;
        let size = head.len() + key.len() + value.len();
        if offset_at + OFFSET_SIZE + size > self.records_start {
            return false;
        }

        let start = self.records_start - size;
        let key_start = start + head.len();
        let key_end = key_start + key.len();
        self.bytes[start..key_start].copy_from_slice(head);
        self.bytes[key_start..key_end].copy_from_slice(key);
        self.bytes[key_end..self.records_start].copy_from_slice(value);
        self.write_u16(offset_at, start);

        self.count += 1;
        self.records_start = start;
        self.last_key = key_start..key_end;
        true
    }

    fn finish(mut self, level: u8) -> Page {
        self.bytes[0] = level;
        self.bytes[1] = FORMAT_VERSION;
        self.write_u16(2, self.count);
        self.write_u16(4, self.records_start);
        let checksum = checksum(&self.bytes);
        self.bytes[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
        Page::new(self.bytes)
    }

    fn write_u16(&mut self, at: usize, value: usize) {
        self.bytes[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }
}

/// CRC-32 of the whole page except the checksum itself.
fn checksum(bytes: &[u8; PAGE_SIZE]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&bytes[..CHECKSUM.start]);
    hasher.update(&bytes[CHECKSUM.end..]);
    hasher.finalize()
}

fn record_count(page: &Page) -> usize {
    read_u16(page.bytes(), 2)
}

/// Returns the bytes from the start of the record to the end of the page. The
/// lengths stored in the record say where it ends.
fn record(page: &Page, index: usize) -> &[u8] {
    assert!(index < record_count(page), "record index out of range");
    let bytes = page.bytes();
    &bytes[read_u16(bytes, HEADER_SIZE + index * OFFSET_SIZE)..]
}

/// Binary search for the first index in `0..len` where `before` is false.
fn partition_point(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, len);
    while low < high {
        let middle = (low + high) / 2;
        if before(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

fn read_array<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes[at..at + N].try_into().expect("slice has length N")
}

fn read_u16(bytes: &[u8], at: usize) -> usize {
    u16::from_le_bytes(read_array(bytes, at)).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(records: &[(&[u8], &[u8])]) -> Leaf {
        let mut builder = LeafBuilder::new();
        for (key, value) in records {
            assert!(builder.push(key, value));
        }
        match Node::open(builder.finish()).unwrap() {
            Node::Leaf(leaf) => leaf,
            Node::Internal(_) => panic!("expected a leaf"),
        }
    }

    fn internal(level: u8, children: &[(&[u8], Child)]) -> Internal {
        let mut builder = InternalBuilder::new(level);
        for (key, child) in children {
            assert!(builder.push(key, *child));
        }
        match Node::open(builder.finish()).unwrap() {
            Node::Internal(internal) => internal,
            Node::Leaf(_) => panic!("expected an internal node"),
        }
    }

    fn child(page: u64, count: u64, no_overflow: bool) -> Child {
        Child {
            page: PageId(page),
            summary: Summary { count, no_overflow },
        }
    }

    #[test]
    fn leaf_round_trip() {
        let records: [(&[u8], &[u8]); 4] = [
            (b"", b"empty key"),
            (b"a", b""),
            (b"ab", b"longer value"),
            (b"b\x00\xff", b"\x00"),
        ];
        let leaf = leaf(&records);
        assert_eq!(leaf.len(), 4);
        for (i, expected) in records.iter().enumerate() {
            assert_eq!(leaf.get(i), *expected);
        }
    }

    #[test]
    fn leaf_search() {
        let leaf = leaf(&[(b"b", b"1"), (b"d", b"2"), (b"f", b"3")]);
        assert_eq!(leaf.search(b"b"), Ok(0));
        assert_eq!(leaf.search(b"d"), Ok(1));
        assert_eq!(leaf.search(b"f"), Ok(2));
        assert_eq!(leaf.search(b"a"), Err(0));
        assert_eq!(leaf.search(b"c"), Err(1));
        assert_eq!(leaf.search(b"dd"), Err(2));
        assert_eq!(leaf.search(b"g"), Err(3));
    }

    #[test]
    fn empty_leaf() {
        let leaf = leaf(&[]);
        assert_eq!(leaf.len(), 0);
        assert_eq!(leaf.search(b"a"), Err(0));
    }

    #[test]
    fn internal_round_trip() {
        let children: [(&[u8], Child); 3] = [
            (b"", child(7, 0, true)),
            (b"m", child(u64::MAX, Summary::MAX_COUNT, false)),
            (b"mm", child(0, Summary::MAX_COUNT, true)),
        ];
        let node = internal(3, &children);
        assert_eq!(node.level(), 3);
        assert_eq!(node.len(), 3);
        for (i, expected) in children.iter().enumerate() {
            assert_eq!(node.get(i), *expected);
        }
    }

    #[test]
    fn internal_search() {
        let c = child(1, 1, true);
        let node = internal(1, &[(b"", c), (b"b", c), (b"m", c)]);
        assert_eq!(node.search(b""), 0);
        assert_eq!(node.search(b"apple"), 0);
        assert_eq!(node.search(b"b"), 1);
        assert_eq!(node.search(b"banana"), 1);
        assert_eq!(node.search(b"m"), 2);
        assert_eq!(node.search(b"z"), 2);
    }

    #[test]
    fn full_leaf_keeps_every_record() {
        let mut builder = LeafBuilder::new();
        let mut pushed = 0u32;
        while builder.push(&pushed.to_be_bytes(), &[pushed as u8; 7]) {
            pushed += 1;
        }
        // Each record takes 2 + 5 + 4 + 7 = 18 bytes of the 4084 available.
        assert_eq!(pushed, 226);

        let Node::Leaf(leaf) = Node::open(builder.finish()).unwrap() else {
            panic!("expected a leaf");
        };
        assert_eq!(leaf.len(), 226);
        for i in 0..pushed {
            let (key, value) = leaf.get(i as usize);
            assert_eq!(key, i.to_be_bytes());
            assert_eq!(value, [i as u8; 7]);
        }
    }

    #[test]
    fn page_fits_three_largest_records() {
        let value = [0; MAX_RECORD_SIZE - 1];
        leaf(&[(b"a", &value), (b"b", &value), (b"c", &value)]);

        let c = child(1, 1, true);
        let (x, y) = ([1; MAX_RECORD_SIZE], [2; MAX_RECORD_SIZE]);
        internal(1, &[(b"", c), (&x, c), (&y, c)]);
    }

    #[test]
    fn any_changed_byte_is_detected() {
        let mut builder = LeafBuilder::new();
        assert!(builder.push(b"key", b"value"));
        let page = builder.finish();
        for i in 0..PAGE_SIZE {
            let mut bytes = Box::new(*page.bytes());
            bytes[i] ^= 1;
            assert!(matches!(
                Node::open(Page::new(bytes)),
                Err(Error::CorruptPage(_))
            ));
        }
    }

    #[test]
    fn unknown_formats_are_rejected() {
        // Byte 1 is the format version and byte 6 is the prefix length.
        for at in [1, 6] {
            let mut bytes = Box::new(*LeafBuilder::new().finish().bytes());
            bytes[at] += 1;
            let checksum = checksum(&bytes);
            bytes[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
            assert!(matches!(
                Node::open(Page::new(bytes)),
                Err(Error::CorruptPage(_))
            ));
        }
    }
}
