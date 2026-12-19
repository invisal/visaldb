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
//! Overflow:  value bytes, directly after the header
//! ```
//!
//! A value that is too large for a leaf goes into overflow pages with
//! consecutive IDs. The leaf record then has the `OVERFLOW` flag, and instead of
//! the value it holds a pointer: first page ID(8) | length of the value(8).
//!
//! Level 0 is a leaf, and level 255 is an overflow page. An internal record's key is a lower bound for the keys
//! under its child. The first one is empty, which sorts before everything.
//!
//! The checksum also covers the page's own ID, so that an intact page that was
//! read from the wrong place is detected.
//!
//! Prefix length is reserved for prefix compression and is always 0 for now.

use std::ops::Range;

use crate::store::{Error, PAGE_SIZE, Page, PageId, Result};

/// Largest key plus value stored in a leaf. The values of larger records go into
/// overflow pages. A page always fits at least three records of this size, which
/// splitting relies on.
pub const MAX_INLINE_SIZE: usize = 1024;

/// Largest key, which leaves space for an overflow pointer next to it.
pub const MAX_KEY_SIZE: usize = MAX_INLINE_SIZE - POINTER_SIZE;

/// Value bytes in one overflow page.
pub const OVERFLOW_CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

/// Size of an overflow pointer in a leaf.
const POINTER_SIZE: usize = 16;

/// The level that marks an overflow page.
const OVERFLOW_LEVEL: u8 = u8::MAX;

/// Flag of a leaf record whose value is in overflow pages.
const OVERFLOW: u8 = 1;

const FORMAT_VERSION: u8 = 1;
const HEADER_SIZE: usize = 12;
const OFFSET_SIZE: usize = 2;
const LEAF_HEAD: usize = 5;
const INTERNAL_HEAD: usize = 18;
const CHECKSUM: Range<usize> = 8..12;

/// Space for records in a page, counted by the `*_record_size` functions.
pub const CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

/// Returns whether a value has to go into overflow pages.
pub fn needs_overflow(key: &[u8], value: &[u8]) -> bool {
    key.len() + value.len() > MAX_INLINE_SIZE
}

/// Space a leaf record takes, including its offset.
pub fn leaf_record_size(key: &[u8], value: &Value) -> usize {
    let value_size = match value {
        Value::Bytes(bytes) if !needs_overflow(key, bytes) => bytes.len(),
        _ => POINTER_SIZE,
    };
    OFFSET_SIZE + LEAF_HEAD + key.len() + value_size
}

/// Space an internal record takes, including its offset.
pub fn internal_record_size(key: &[u8]) -> usize {
    OFFSET_SIZE + INTERNAL_HEAD + key.len()
}

/// Points to a value in overflow pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overflow {
    /// The other pages have the IDs directly after this one.
    pub first: PageId,
    /// Length of the value in bytes.
    pub length: u64,
}

impl Overflow {
    pub fn page_count(self) -> u64 {
        self.length.div_ceil(OVERFLOW_CAPACITY as u64)
    }
}

/// A value as a leaf in a page holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueRef<'p> {
    Inline(&'p [u8]),
    Overflow(Overflow),
}

/// Like `ValueRef`, but not tied to a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// The whole value. It may be too large for a leaf if it is not stored yet.
    Bytes(Vec<u8>),
    /// A value that is already stored in overflow pages.
    Overflow(Overflow),
}

impl From<ValueRef<'_>> for Value {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Inline(bytes) => Value::Bytes(bytes.to_vec()),
            ValueRef::Overflow(overflow) => Value::Overflow(overflow),
        }
    }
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
    pub fn open(id: PageId, page: Page) -> Result<Self> {
        match verify(id, &page)? {
            0 => Ok(Node::Leaf(Leaf(page))),
            OVERFLOW_LEVEL => Err(Error::CorruptPage("expected a tree node")),
            _ => Ok(Node::Internal(Internal(page))),
        }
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
    pub fn get(&self, index: usize) -> (&[u8], ValueRef<'_>) {
        let record = record(&self.0, index);
        let key_end = LEAF_HEAD + read_u16(record, 1);
        let value_end = key_end + read_u16(record, 3);
        let value = if record[0] & OVERFLOW == 0 {
            ValueRef::Inline(&record[key_end..value_end])
        } else {
            ValueRef::Overflow(Overflow {
                first: PageId(u64::from_le_bytes(read_array(record, key_end))),
                length: u64::from_le_bytes(read_array(record, key_end + 8)),
            })
        };
        (&record[LEAF_HEAD..key_end], value)
    }

    /// Returns where the value at `index` is, if it is in overflow pages.
    pub fn overflow(&self, index: usize) -> Option<Overflow> {
        match self.get(index).1 {
            ValueRef::Inline(_) => None,
            ValueRef::Overflow(overflow) => Some(overflow),
        }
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
    pub fn push(&mut self, key: &[u8], value: ValueRef<'_>) -> bool {
        let mut pointer = [0; POINTER_SIZE];
        let (flags, value) = match value {
            ValueRef::Inline(bytes) => (0, bytes),
            ValueRef::Overflow(overflow) => {
                pointer[..8].copy_from_slice(&overflow.first.0.to_le_bytes());
                pointer[8..].copy_from_slice(&overflow.length.to_le_bytes());
                (OVERFLOW, &pointer[..])
            }
        };
        debug_assert!(key.len() + value.len() <= MAX_INLINE_SIZE);
        let mut head = [0; LEAF_HEAD];
        head[0] = flags;
        head[1..3].copy_from_slice(&(key.len() as u16).to_le_bytes());
        head[3..5].copy_from_slice(&(value.len() as u16).to_le_bytes());
        self.0.push(&head, key, value)
    }

    /// Returns the page, which must be stored as `id`.
    pub fn finish(self, id: PageId) -> Page {
        self.0.finish(id, 0)
    }
}

/// Builds an internal node from children pushed in key order.
pub struct InternalBuilder {
    builder: Builder,
    level: u8,
}

impl InternalBuilder {
    pub fn new(level: u8) -> Self {
        assert!(level > 0 && level < OVERFLOW_LEVEL, "not an internal level");
        Self {
            builder: Builder::new(),
            level,
        }
    }

    /// Returns false, adding nothing, if the record does not fit. The first
    /// key must be empty.
    #[must_use]
    pub fn push(&mut self, key: &[u8], child: Child) -> bool {
        debug_assert!(key.len() <= MAX_KEY_SIZE);
        debug_assert!(self.builder.count > 0 || key.is_empty());
        let mut head = [0; INTERNAL_HEAD];
        head[0..8].copy_from_slice(&child.page.0.to_le_bytes());
        head[8..16].copy_from_slice(&child.summary.encode().to_le_bytes());
        head[16..18].copy_from_slice(&(key.len() as u16).to_le_bytes());
        self.builder.push(&head, key, &[])
    }

    /// Returns the page, which must be stored as `id`.
    pub fn finish(self, id: PageId) -> Page {
        debug_assert!(self.builder.count > 0);
        self.builder.finish(id, self.level)
    }
}

/// Splits a large value into overflow pages with consecutive IDs.
pub fn overflow_pages(first: PageId, value: &[u8]) -> impl Iterator<Item = (PageId, Page)> {
    let ids = (first.0..).map(PageId);
    ids.zip(value.chunks(OVERFLOW_CAPACITY)).map(|(id, chunk)| {
        let mut builder = Builder::new();
        builder.bytes[HEADER_SIZE..HEADER_SIZE + chunk.len()].copy_from_slice(chunk);
        (id, builder.finish(id, OVERFLOW_LEVEL))
    })
}

/// Returns the value bytes in an overflow page. In the last page of a value,
/// only the first part belongs to the value.
pub fn open_overflow(id: PageId, page: &Page) -> Result<&[u8]> {
    if verify(id, page)? != OVERFLOW_LEVEL {
        return Err(Error::CorruptPage("expected an overflow page"));
    }
    Ok(&page.bytes()[HEADER_SIZE..])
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

    fn finish(mut self, id: PageId, level: u8) -> Page {
        self.bytes[0] = level;
        self.bytes[1] = FORMAT_VERSION;
        self.write_u16(2, self.count);
        self.write_u16(4, self.records_start);
        let checksum = checksum(id, &self.bytes);
        self.bytes[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
        Page::new(self.bytes)
    }

    fn write_u16(&mut self, at: usize, value: usize) {
        self.bytes[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }
}

/// Checks the header, which all pages share, and returns the level.
fn verify(id: PageId, page: &Page) -> Result<u8> {
    let bytes = page.bytes();
    if read_array(bytes, CHECKSUM.start) != checksum(id, bytes).to_le_bytes() {
        return Err(Error::CorruptPage("checksum does not match"));
    }
    if bytes[1] != FORMAT_VERSION {
        return Err(Error::CorruptPage("unknown format version"));
    }
    if read_u16(bytes, 6) != 0 {
        return Err(Error::CorruptPage("prefix compression is not supported"));
    }
    Ok(bytes[0])
}

/// CRC-32 of the page ID and the whole page except the checksum itself.
fn checksum(id: PageId, bytes: &[u8; PAGE_SIZE]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&id.0.to_le_bytes());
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

    const ID: PageId = PageId(9);

    fn leaf(records: &[(&[u8], &[u8])]) -> Leaf {
        let mut builder = LeafBuilder::new();
        for (key, value) in records {
            assert!(builder.push(key, ValueRef::Inline(value)));
        }
        match Node::open(ID, builder.finish(ID)).unwrap() {
            Node::Leaf(leaf) => leaf,
            Node::Internal(_) => panic!("expected a leaf"),
        }
    }

    fn internal(level: u8, children: &[(&[u8], Child)]) -> Internal {
        let mut builder = InternalBuilder::new(level);
        for (key, child) in children {
            assert!(builder.push(key, *child));
        }
        match Node::open(ID, builder.finish(ID)).unwrap() {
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
        for (i, (key, value)) in records.iter().enumerate() {
            assert_eq!(leaf.get(i), (*key, ValueRef::Inline(value)));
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
        while builder.push(&pushed.to_be_bytes(), ValueRef::Inline(&[pushed as u8; 7])) {
            pushed += 1;
        }
        // Each record takes 2 + 5 + 4 + 7 = 18 bytes of the 4084 available.
        assert_eq!(pushed, 226);

        let Node::Leaf(leaf) = Node::open(ID, builder.finish(ID)).unwrap() else {
            panic!("expected a leaf");
        };
        assert_eq!(leaf.len(), 226);
        for i in 0..pushed {
            let (key, value) = leaf.get(i as usize);
            assert_eq!(key, i.to_be_bytes());
            assert_eq!(value, ValueRef::Inline(&[i as u8; 7]));
        }
    }

    #[test]
    fn page_fits_three_largest_records() {
        let value = [0; MAX_INLINE_SIZE - 1];
        leaf(&[(b"a", &value), (b"b", &value), (b"c", &value)]);

        let c = child(1, 1, true);
        let (x, y) = ([1; MAX_KEY_SIZE], [2; MAX_KEY_SIZE]);
        internal(1, &[(b"", c), (&x, c), (&y, c)]);
    }

    #[test]
    fn overflow_round_trip() {
        let overflow = Overflow {
            first: PageId(u64::MAX - 5),
            length: 1 << 40,
        };
        let mut builder = LeafBuilder::new();
        assert!(builder.push(b"a", ValueRef::Inline(b"small")));
        assert!(builder.push(&[b'b'; MAX_KEY_SIZE], ValueRef::Overflow(overflow)));
        let Node::Leaf(leaf) = Node::open(ID, builder.finish(ID)).unwrap() else {
            panic!("expected a leaf");
        };
        assert_eq!(leaf.get(0).1, ValueRef::Inline(b"small"));
        assert_eq!(leaf.get(1).1, ValueRef::Overflow(overflow));
    }

    #[test]
    fn overflow_pages_and_nodes_are_not_mixed_up() {
        let (id, page) = overflow_pages(ID, b"value").next().unwrap();
        assert_eq!(id, ID);
        assert!(open_overflow(ID, &page).unwrap().starts_with(b"value"));
        assert!(matches!(Node::open(ID, page), Err(Error::CorruptPage(_))));

        let leaf = LeafBuilder::new().finish(ID);
        assert!(matches!(
            open_overflow(ID, &leaf),
            Err(Error::CorruptPage(_))
        ));
    }

    #[test]
    fn any_changed_byte_is_detected() {
        let mut builder = LeafBuilder::new();
        assert!(builder.push(b"key", ValueRef::Inline(b"value")));
        let page = builder.finish(ID);
        for i in 0..PAGE_SIZE {
            let mut bytes = Box::new(*page.bytes());
            bytes[i] ^= 1;
            assert!(matches!(
                Node::open(ID, Page::new(bytes)),
                Err(Error::CorruptPage(_))
            ));
        }
    }

    #[test]
    fn page_with_another_id_is_detected() {
        let leaf = LeafBuilder::new().finish(PageId(10));
        assert!(matches!(Node::open(ID, leaf), Err(Error::CorruptPage(_))));

        let mut pages = overflow_pages(ID, &[0; 5_000]);
        let (_, second) = pages.nth(1).unwrap();
        assert!(open_overflow(PageId(10), &second).is_ok());
        assert!(matches!(
            open_overflow(ID, &second),
            Err(Error::CorruptPage(_))
        ));
    }

    #[test]
    fn unknown_formats_are_rejected() {
        // Byte 1 is the format version and byte 6 is the prefix length.
        for at in [1, 6] {
            let mut bytes = Box::new(*LeafBuilder::new().finish(ID).bytes());
            bytes[at] += 1;
            let checksum = checksum(ID, &bytes);
            bytes[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
            assert!(matches!(
                Node::open(ID, Page::new(bytes)),
                Err(Error::CorruptPage(_))
            ));
        }
    }
}
