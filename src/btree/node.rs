//! How tree nodes are laid out inside a page. All integers are little-endian.
//!
//! ```text
//! | header | prefix | offsets, in key order -> |  free space  | <- records |
//!
//! Header:    level(1) | format version(1) | record count(2) | records start(2)
//!            | prefix length(2) | checksum(4)
//! Leaf:      flags(1) | key length(2) | value length(2) | rest of the key | value
//! Internal:  child page ID(8) | summary(12) | key length(2) | rest of the key
//! Summary:   u64: flags(bits 0-3) | record count(bits 4-54) | page count, high
//!            9 bits(bits 55-63), then u32: page count, low 32 bits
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
//! New records go right below the others, so the one at "records start" is the
//! last one that was inserted. Removed records leave unused bytes behind.
//!
//! The checksum also covers the page's own ID, so that an intact page that was
//! read from the wrong place is detected.
//!
//! The prefix is what all keys of the node start with. It is stored once, and a record has
//! only the rest of its key, with the length of that rest. Keys of a table or an index start
//! with the same bytes, and those of a full-text index with the same term, so far more records
//! fit. A node gets a prefix when it runs out of space, and not before, and only if that
//! frees at least `MIN_SAVED_BY_PREFIX` bytes. Any other page is laid out as if there were
//! no prefixes, and reading it copies no key.
//!
//! The first key of an internal node is empty whatever is stored for it, and has no part in
//! the prefix.

use std::{cmp::Ordering, ops::Range};

use crate::store::{Error, PAGE_SIZE, Page, PageId, Result};

/// Largest key plus value stored in a leaf. The values of larger records go into
/// overflow pages. A page always fits at least three records of this size, which
/// splitting relies on.
pub const MAX_INLINE_SIZE: usize = 1024;

/// Largest key, which leaves space for an overflow pointer next to it.
pub const MAX_KEY_SIZE: usize = MAX_INLINE_SIZE - POINTER_SIZE;

/// Value bytes in one overflow page.
pub const OVERFLOW_CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

/// Space for records in a page, including an offset for each, and for the prefix.
pub const CAPACITY: usize = PAGE_SIZE - HEADER_SIZE;

/// A node gets a prefix only if that frees at least this many bytes, an eighth of the page.
/// Reading a key of a node with a prefix copies it, which makes reading many rows about a
/// tenth slower. The pages of a table free little, as their records are large next to what
/// the keys share, and stay as they are. The pages of an index free a third or more.
pub const MIN_SAVED_BY_PREFIX: usize = CAPACITY / 8;

/// Size of the offset of a record.
pub const OFFSET_SIZE: usize = 2;

/// Size of an overflow pointer in a leaf.
const POINTER_SIZE: usize = 16;

/// The level that marks an overflow page.
const OVERFLOW_LEVEL: u8 = u8::MAX;

/// Flag of a leaf record whose value is in overflow pages.
const OVERFLOW: u8 = 1;

const FORMAT_VERSION: u8 = 2;
const HEADER_SIZE: usize = 12;
const COUNT_AT: usize = 2;
const RECORDS_START_AT: usize = 4;
const PREFIX_LENGTH_AT: usize = 6;
const CHECKSUM: Range<usize> = 8..12;

/// Bytes before the key in each kind of record, and where the key length is.
const LEAF_HEAD: usize = 5;
const LEAF_KEY_LENGTH_AT: usize = 1;
const INTERNAL_HEAD: usize = 22;
const INTERNAL_KEY_LENGTH_AT: usize = 20;
/// Where the summary of an internal record is, after the child page ID.
const SUMMARY: Range<usize> = 8..20;

type Bytes = [u8; PAGE_SIZE];

/// What a parent knows about everything under one child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// Number of leaf records.
    pub count: u64,
    /// Number of pages: the nodes, and the overflow pages of their values.
    pub pages: u64,
    /// True only if no leaf record points to overflow pages. GC relies on this
    /// to skip reading leaves, so when unsure it must be false.
    pub no_overflow: bool,
}

impl Summary {
    pub const EMPTY: Self = Self {
        count: 0,
        pages: 0,
        no_overflow: true,
    };
    /// A record takes at least 7 bytes of a page, so a page can hold about 2^9
    /// records. The count has 10 bits more, so that both run out at about the
    /// same size of a tree, in the petabytes.
    const MAX_COUNT: u64 = (1 << 51) - 1;
    const MAX_PAGES: u64 = (1 << 41) - 1;
    const NO_OVERFLOW: u64 = 1;
    /// The other 3 bits of flags are reserved, and always 0.
    const FLAG_BITS: u32 = 4;
    const COUNT_END: u32 = Self::FLAG_BITS + 51;

    fn encode(self) -> [u8; 12] {
        assert!(self.count <= Self::MAX_COUNT, "record count overflow");
        assert!(self.pages <= Self::MAX_PAGES, "page count overflow");
        let flags = if self.no_overflow {
            Self::NO_OVERFLOW
        } else {
            0
        };
        let high = flags | self.count << Self::FLAG_BITS | (self.pages >> 32) << Self::COUNT_END;
        let mut bytes = [0; 12];
        bytes[..8].copy_from_slice(&high.to_le_bytes());
        bytes[8..].copy_from_slice(&(self.pages as u32).to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Self {
        let high = read_u64(bytes, 0);
        let low = u64::from(u32::from_le_bytes(bytes[8..12].try_into().unwrap()));
        Self {
            count: (high >> Self::FLAG_BITS) & Self::MAX_COUNT,
            pages: (high >> Self::COUNT_END) << 32 | low,
            no_overflow: high & Self::NO_OVERFLOW != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Child {
    pub page: PageId,
    pub summary: Summary,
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

/// A key as a node holds it: what all keys of the node start with, then the rest of this one.
#[derive(Clone, Copy, Debug)]
pub struct Key<'p> {
    prefix: &'p [u8],
    rest: &'p [u8],
}

impl<'p> Key<'p> {
    const EMPTY: Self = Self {
        prefix: &[],
        rest: &[],
    };

    #[cfg(test)]
    pub fn len(self) -> usize {
        self.prefix.len() + self.rest.len()
    }

    pub fn to_vec(self) -> Vec<u8> {
        [self.prefix, self.rest].concat()
    }

    /// Adds the key to the end of `to`.
    pub fn write_to(self, to: &mut Vec<u8>) {
        to.extend_from_slice(self.prefix);
        to.extend_from_slice(self.rest);
    }

    /// Returns the key in one piece, for the keys of one node after another. That is the
    /// page itself if the node has no prefix, and `buffer` otherwise. `buffer` must be empty
    /// for the first key of a node, and is then left alone by the caller. It keeps the
    /// prefix, so only the rest of each key is copied.
    #[inline]
    pub fn in_one_of_node<'b>(self, buffer: &'b mut Vec<u8>) -> &'b [u8]
    where
        'p: 'b,
    {
        if self.prefix.is_empty() {
            return self.rest;
        }
        if buffer.is_empty() {
            buffer.extend_from_slice(self.prefix);
        }
        buffer.truncate(self.prefix.len());
        buffer.extend_from_slice(self.rest);
        buffer
    }

    /// Compares the key with another one, as `self.to_vec().cmp(other)` would.
    #[inline]
    pub fn compare(self, other: &[u8]) -> Ordering {
        let (start, rest) = other.split_at(other.len().min(self.prefix.len()));
        match compare(self.prefix, start) {
            Ordering::Equal => compare(self.rest, rest),
            order => order,
        }
    }
}

/// Returns the part of `key` after the prefix of a node. If it does not start with the
/// prefix, returns whether it comes before or after all keys that do.
#[inline]
fn rest_of<'k>(prefix: &[u8], key: &'k [u8]) -> std::result::Result<&'k [u8], Ordering> {
    if prefix.is_empty() {
        return Ok(key);
    }
    match key.split_at_checked(prefix.len()) {
        Some((start, rest)) => match compare(start, prefix) {
            Ordering::Equal => Ok(rest),
            order => Err(order),
        },
        // A key that is the start of the prefix comes before those that have all of it.
        None => match compare(key, &prefix[..key.len()]) {
            Ordering::Greater => Err(Ordering::Greater),
            _ => Err(Ordering::Less),
        },
    }
}

/// A value as a leaf holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueRef<'p> {
    Inline(&'p [u8]),
    Overflow(Overflow),
}

/// Returns whether a value has to go into overflow pages.
pub fn needs_overflow(key: &[u8], value: &[u8]) -> bool {
    key.len() + value.len() > MAX_INLINE_SIZE
}

/// A stored page with a checked header.
#[derive(Debug)]
pub enum Node {
    Leaf(Leaf),
    Internal(Internal),
}

#[derive(Debug)]
pub struct Leaf(Page);

#[derive(Debug)]
pub struct Internal(Page);

impl Node {
    pub fn open(id: PageId, page: Page) -> Result<Self> {
        match verify(id, &page)? {
            0 => Ok(Node::Leaf(Leaf(page))),
            OVERFLOW_LEVEL => Err(Error::CorruptPage("expected a tree node")),
            _ => Ok(Node::Internal(Internal(page))),
        }
    }

    pub fn level(&self) -> u8 {
        self.page().bytes()[0]
    }

    fn page(&self) -> &Page {
        match self {
            Node::Leaf(Leaf(page)) | Node::Internal(Internal(page)) => page,
        }
    }
}

impl Leaf {
    pub fn view(&self) -> LeafRef<'_> {
        LeafRef(self.0.bytes())
    }
}

impl Internal {
    pub fn view(&self) -> InternalRef<'_> {
        InternalRef(self.0.bytes())
    }
}

/// Reads a leaf in place, without copying.
#[derive(Clone, Copy)]
pub struct LeafRef<'p>(&'p Bytes);

impl<'p> LeafRef<'p> {
    pub fn len(self) -> usize {
        record_count(self.0)
    }

    /// Returns the key and value at `index`.
    pub fn get(self, index: usize) -> (Key<'p>, ValueRef<'p>) {
        let record = &self.0[record_offset(self.0, index)..];
        let key_end = LEAF_HEAD + read_u16(record, LEAF_KEY_LENGTH_AT);
        let value_end = key_end + read_u16(record, 3);
        let value = if record[0] & OVERFLOW == 0 {
            ValueRef::Inline(&record[key_end..value_end])
        } else {
            ValueRef::Overflow(Overflow {
                first: PageId(read_u64(record, key_end)),
                length: read_u64(record, key_end + 8),
            })
        };
        let key = Key {
            prefix: prefix_of(self.0),
            rest: &record[LEAF_HEAD..key_end],
        };
        (key, value)
    }

    /// Returns where the value at `index` is, if it is in overflow pages.
    pub fn overflow(self, index: usize) -> Option<Overflow> {
        // Most are not, and this is called for every record of a leaf.
        if self.0[record_offset(self.0, index)] & OVERFLOW == 0 {
            return None;
        }
        match self.get(index).1 {
            ValueRef::Inline(_) => None,
            ValueRef::Overflow(overflow) => Some(overflow),
        }
    }

    /// Returns `Ok` with the index of `key`, or `Err` with the index where it
    /// would be inserted.
    pub fn search(self, key: &[u8]) -> std::result::Result<usize, usize> {
        let key = match rest_of(prefix_of(self.0), key) {
            Ok(rest) => rest,
            Err(Ordering::Less) => return Err(0),
            Err(_) => return Err(self.len()),
        };
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let middle = (low + high) / 2;
            match compare(key_at(self.0, middle, LEAF_HEAD, LEAF_KEY_LENGTH_AT), key) {
                Ordering::Less => low = middle + 1,
                Ordering::Greater => high = middle,
                Ordering::Equal => return Ok(middle),
            }
        }
        Err(low)
    }
}

/// Reads an internal node in place, without copying.
#[derive(Clone, Copy)]
pub struct InternalRef<'p>(&'p Bytes);

impl<'p> InternalRef<'p> {
    /// Height above the leaves. The children of a level 1 node are leaves.
    pub fn level(self) -> u8 {
        self.0[0]
    }

    pub fn len(self) -> usize {
        record_count(self.0)
    }

    /// Returns the lower bound key and the child at `index`.
    pub fn get(self, index: usize) -> (Key<'p>, Child) {
        let offset = record_offset(self.0, index);
        let child = Child {
            page: PageId(read_u64(self.0, offset)),
            summary: Summary::decode(&self.0[offset + SUMMARY.start..offset + SUMMARY.end]),
        };
        let key = match index {
            0 => Key::EMPTY,
            _ => Key {
                prefix: prefix_of(self.0),
                rest: key_at(self.0, index, INTERNAL_HEAD, INTERNAL_KEY_LENGTH_AT),
            },
        };
        (key, child)
    }

    /// Returns only the page of the child at `index`.
    pub fn page(self, index: usize) -> PageId {
        PageId(read_u64(self.0, record_offset(self.0, index)))
    }

    /// Returns the index of the only child that can contain `key`.
    pub fn search(self, key: &[u8]) -> usize {
        let key = match rest_of(prefix_of(self.0), key) {
            Ok(rest) => rest,
            Err(Ordering::Less) => return 0,
            Err(_) => return self.len() - 1,
        };
        // The first key is empty, so it is always <= `key`.
        let (mut low, mut high) = (1, self.len());
        while low < high {
            let middle = (low + high) / 2;
            let middle_key = key_at(self.0, middle, INTERNAL_HEAD, INTERNAL_KEY_LENGTH_AT);
            match compare(middle_key, key) {
                Ordering::Less | Ordering::Equal => low = middle + 1,
                Ordering::Greater => high = middle,
            }
        }
        low - 1
    }
}

/// A node in memory that can be changed. It always has the layout of a page, so
/// loading and storing it are simple copies, and its keys are close together,
/// which makes searching fast.
#[derive(Clone)]
pub struct NodeBuf(Box<Bytes>);

impl NodeBuf {
    pub fn new(level: u8) -> Self {
        let mut node = Self(Box::new([0; PAGE_SIZE]));
        node.0[0] = level;
        node.0[1] = FORMAT_VERSION;
        node.write_u16(RECORDS_START_AT, PAGE_SIZE);
        node
    }

    pub fn copy_of(node: &Node) -> Self {
        Self(Box::new(*node.page().bytes()))
    }

    pub fn level(&self) -> u8 {
        self.0[0]
    }

    pub fn len(&self) -> usize {
        record_count(&self.0)
    }

    /// Only for a node of level 0.
    pub fn leaf(&self) -> LeafRef<'_> {
        debug_assert!(self.level() == 0);
        LeafRef(&self.0)
    }

    /// Only for a node above level 0.
    pub fn internal(&self) -> InternalRef<'_> {
        debug_assert!(self.level() > 0);
        InternalRef(&self.0)
    }

    /// Returns the whole key of a record.
    pub fn key(&self, index: usize) -> Vec<u8> {
        if self.has_no_key(index) {
            return Vec::new();
        }
        [prefix_of(&self.0), self.rest(index)].concat()
    }

    /// Returns a record with its whole key, which `insert` accepts in another node of the
    /// same kind.
    pub fn record(&self, index: usize) -> Vec<u8> {
        let (head, length_at) = self.head();
        let stored = self.stored(index);
        let key = self.key(index);
        let after_key = head + self.rest(index).len();
        let mut record = [&stored[..head], &key, &stored[after_key..]].concat();
        record[length_at..length_at + 2].copy_from_slice(&(key.len() as u16).to_le_bytes());
        record
    }

    /// Returns how many bytes come before the key in a record, and where the length of the
    /// key is.
    fn head(&self) -> (usize, usize) {
        match self.level() {
            0 => (LEAF_HEAD, LEAF_KEY_LENGTH_AT),
            _ => (INTERNAL_HEAD, INTERNAL_KEY_LENGTH_AT),
        }
    }

    /// Returns whether this is the first record of an internal node, whose key is empty
    /// whatever is stored.
    fn has_no_key(&self, index: usize) -> bool {
        self.level() > 0 && index == 0
    }

    /// Returns the part of a key that its record has.
    fn rest(&self, index: usize) -> &[u8] {
        let (head, length_at) = self.head();
        key_at(&self.0, index, head, length_at)
    }

    /// Returns a record as it is stored.
    fn stored(&self, index: usize) -> &[u8] {
        let offset = record_offset(&self.0, index);
        let record = &self.0[offset..];
        let size = match self.level() {
            0 => LEAF_HEAD + read_u16(record, LEAF_KEY_LENGTH_AT) + read_u16(record, 3),
            _ => INTERNAL_HEAD + read_u16(record, INTERNAL_KEY_LENGTH_AT),
        };
        &record[..size]
    }

    fn prefix_length(&self) -> usize {
        read_u16(&self.0[..], PREFIX_LENGTH_AT)
    }

    /// Returns how long the prefix can be at most: what the smallest and the greatest key
    /// start with, as all keys between them start with it too. `new` is a key that is about
    /// to be inserted at an index. With fewer than two keys, a prefix saves nothing.
    fn best_prefix(&self, new: Option<(usize, &[u8])>) -> Vec<u8> {
        let first = usize::from(self.level() > 0);
        let count = self.len();
        let (mut low, mut high) = match count > first {
            true => (Some(self.key(first)), Some(self.key(count - 1))),
            false => (None, None),
        };
        let mut keys = count.saturating_sub(first);
        if let Some((index, key)) = new {
            keys += 1;
            if index <= first || low.is_none() {
                low = Some(key.to_vec());
            }
            if index >= count || high.is_none() {
                high = Some(key.to_vec());
            }
        }
        let (Some(mut low), Some(high), true) = (low, high, keys >= 2) else {
            return Vec::new();
        };
        let common = low.iter().zip(&high).take_while(|(l, h)| l == h).count();
        low.truncate(common);
        low
    }

    /// Returns the space that the records and the prefix would need with a prefix of
    /// another length.
    fn size_with(&self, prefix: usize) -> usize {
        let old = self.prefix_length();
        let records = (0..self.len()).map(|index| {
            let stored = OFFSET_SIZE + self.stored(index).len();
            match self.has_no_key(index) {
                true => stored - self.rest(index).len(),
                false => stored + old - prefix,
            }
        });
        prefix + records.sum::<usize>()
    }

    /// Returns the least space that the records need without a prefix that is stored: with
    /// the longest prefix that they can have. Records of this node take no less in any
    /// node that has them all.
    pub fn least_size(&self) -> usize {
        let best = self.best_prefix(None).len();
        self.size_with(best) - best
    }

    /// Returns whether this record was the last one inserted.
    pub fn is_last_insert(&self, index: usize) -> bool {
        record_offset(&self.0, index) == self.records_start()
    }

    /// Space that the records and the prefix need, without unused bytes between them.
    pub fn size(&self) -> usize {
        let records = 0..self.len();
        let records = records.map(|i| OFFSET_SIZE + self.stored(i).len());
        self.prefix_length() + records.sum::<usize>()
    }

    /// Inserts a record with its whole key, as `record` returns it, at `index`, which must
    /// be its place in key order. Returns false, changing nothing, if it does not fit.
    #[must_use]
    pub fn insert(&mut self, index: usize, record: &[u8]) -> bool {
        let (head, length_at) = self.head();
        let key_end = head + read_u16(record, length_at);
        let (start, rest) = record.split_at(key_end);
        self.insert_parts(index, [&start[..head], &start[head..], rest])
    }

    /// Like `insert`, for a leaf.
    #[must_use]
    pub fn insert_value(&mut self, index: usize, key: &[u8], value: ValueRef<'_>) -> bool {
        let (head, value) = (leaf_head(key, value), ValueBytes::new(value));
        self.insert_parts(index, [&head, key, value.get()])
    }

    /// Like `insert`, for an internal node. The first key must be empty.
    #[must_use]
    pub fn insert_child(&mut self, index: usize, key: &[u8], child: Child) -> bool {
        self.insert_parts(index, [&internal_head(key, child), key, &[]])
    }

    /// Inserts a record that is given as what comes before its key, its whole key, and what
    /// comes after it.
    fn insert_parts(&mut self, index: usize, [head, key, tail]: [&[u8]; 3]) -> bool {
        let count = self.len();
        assert!(index <= count, "record index out of range");
        let has_no_key = self.has_no_key(index);
        // Its key would be lost, as that of the first record is always empty.
        assert!(!has_no_key || count == 0, "a record before the first child");
        let key = if has_no_key { &[][..] } else { key };
        let fixed = head.len() + tail.len();
        let fits_prefix = has_no_key || key.starts_with(prefix_of(&self.0));
        let free = self.records_start() - offsets_at(&self.0) - count * OFFSET_SIZE;
        let stored_key = match has_no_key {
            true => 0,
            false => key.len().saturating_sub(self.prefix_length()),
        };
        if !fits_prefix || free < OFFSET_SIZE + fixed + stored_key {
            // With no unused bytes, and with the longest prefix that all keys have then, if
            // that frees enough of the page.
            let mut best = self.best_prefix((!has_no_key).then_some((index, key)));
            let old_keys = count - usize::from(self.level() > 0 && count > 0);
            let keys = old_keys + usize::from(!has_no_key);
            if best.len() * keys.saturating_sub(1) < MIN_SAVED_BY_PREFIX {
                best.clear();
            }
            let own = match has_no_key {
                true => 0,
                false => key.len() - best.len(),
            };
            if self.size_with(best.len()) + OFFSET_SIZE + fixed + own > CAPACITY {
                return false;
            }
            self.rebuild(&best);
        }

        let rest = match has_no_key {
            true => key,
            false => &key[self.prefix_length()..],
        };
        let size = fixed + rest.len();
        let offsets_end = offsets_at(&self.0) + count * OFFSET_SIZE;
        let start = self.records_start() - size;
        let mut at = start;
        for part in [head, rest, tail] {
            self.0[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        let (_, length_at) = self.head();
        self.write_u16(start + length_at, rest.len());
        let offset_at = offsets_at(&self.0) + index * OFFSET_SIZE;
        self.0
            .copy_within(offset_at..offsets_end, offset_at + OFFSET_SIZE);
        self.write_u16(offset_at, start);
        self.write_u16(COUNT_AT, count + 1);
        self.write_u16(RECORDS_START_AT, start);
        true
    }

    pub fn remove(&mut self, index: usize) {
        let (count, size) = (self.len(), self.stored(index).len());
        if self.is_last_insert(index) {
            self.write_u16(RECORDS_START_AT, self.records_start() + size);
        }
        let offsets = offsets_at(&self.0);
        let offset_at = offsets + index * OFFSET_SIZE;
        self.0.copy_within(
            offset_at + OFFSET_SIZE..offsets + count * OFFSET_SIZE,
            offset_at,
        );
        self.write_u16(COUNT_AT, count - 1);
    }

    /// Replaces a value in a leaf if the new one takes the same space. Returns
    /// false, changing nothing, if it does not.
    #[must_use]
    pub fn replace_value(&mut self, index: usize, value: ValueRef<'_>) -> bool {
        let offset = record_offset(&self.0, index);
        let start = offset + LEAF_HEAD + read_u16(&self.0[..], offset + LEAF_KEY_LENGTH_AT);
        let (flags, value) = (value_flags(value), ValueBytes::new(value));
        let value = value.get();
        if read_u16(&self.0[..], offset + 3) != value.len() {
            return false;
        }
        self.0[offset] = flags;
        self.0[start..start + value.len()].copy_from_slice(value);
        true
    }

    pub fn set_child(&mut self, index: usize, child: Child) {
        let offset = record_offset(&self.0, index);
        let head = internal_head(&[], child);
        self.0[offset..offset + SUMMARY.end].copy_from_slice(&head[..SUMMARY.end]);
    }

    /// Makes the first key of an internal node empty.
    pub fn clear_first_key(&mut self) {
        let offset = record_offset(&self.0, 0);
        self.write_u16(offset + INTERNAL_KEY_LENGTH_AT, 0);
    }

    /// Returns the page, which must be stored as `id`.
    pub fn finish(&mut self, id: PageId) -> Page {
        let checksum = checksum(id, &self.0);
        self.0[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
        let page = Page::new(&self.0);
        page.mark_valid_for(id);
        page
    }

    /// Writes the node again with another prefix, which all its keys must start with. This
    /// also moves the records together, so that all unused space is in one place.
    fn rebuild(&mut self, prefix: &[u8]) {
        let count = self.len();
        let (head, length_at) = self.head();
        let old = prefix_of(&self.0);
        let mut node = Self::new(self.level());
        node.write_u16(PREFIX_LENGTH_AT, prefix.len());
        node.0[HEADER_SIZE..HEADER_SIZE + prefix.len()].copy_from_slice(prefix);
        node.write_u16(COUNT_AT, count);
        // The last one that was inserted stays the lowest, so that it is still known.
        let last_insert = (0..count).find(|index| self.is_last_insert(*index));
        let others = (0..count).filter(|index| Some(*index) != last_insert);
        let mut start = PAGE_SIZE;
        for index in others.chain(last_insert) {
            let stored = self.stored(index);
            let rest = self.rest(index);
            let tail = &stored[head + rest.len()..];
            // The part of the old prefix that the new one does not have goes to the record,
            // or the record gives the start of its rest to the new prefix.
            let (from_prefix, rest) = match (self.has_no_key(index), prefix.len() <= old.len()) {
                (true, _) => (&[][..], &[][..]),
                (false, true) => (&old[prefix.len()..], rest),
                (false, false) => (&[][..], &rest[prefix.len() - old.len()..]),
            };
            let size = head + from_prefix.len() + rest.len() + tail.len();
            start -= size;
            let mut at = start;
            for part in [&stored[..head], from_prefix, rest, tail] {
                node.0[at..at + part.len()].copy_from_slice(part);
                at += part.len();
            }
            node.write_u16(start + length_at, from_prefix.len() + rest.len());
            let offset_at = HEADER_SIZE + prefix.len() + index * OFFSET_SIZE;
            node.write_u16(offset_at, start);
        }
        node.write_u16(RECORDS_START_AT, start);
        debug_assert!(HEADER_SIZE + prefix.len() + count * OFFSET_SIZE <= start);
        *self = node;
    }

    fn records_start(&self) -> usize {
        read_u16(&self.0[..], RECORDS_START_AT)
    }

    fn write_u16(&mut self, at: usize, value: usize) {
        self.0[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }
}

/// Returns the key of a record that `NodeBuf::record` returned for a node of this level.
pub fn record_key(level: u8, record: &[u8]) -> &[u8] {
    let (head, length_at) = match level {
        0 => (LEAF_HEAD, LEAF_KEY_LENGTH_AT),
        _ => (INTERNAL_HEAD, INTERNAL_KEY_LENGTH_AT),
    };
    &record[head..head + read_u16(record, length_at)]
}

/// Builds a record for `NodeBuf::insert` of a leaf.
pub fn leaf_record(key: &[u8], value: ValueRef<'_>) -> Vec<u8> {
    [&leaf_head(key, value), key, ValueBytes::new(value).get()].concat()
}

/// Builds a record for `NodeBuf::insert` of an internal node.
pub fn internal_record(key: &[u8], child: Child) -> Vec<u8> {
    [&internal_head(key, child), key].concat()
}

fn leaf_head(key: &[u8], value: ValueRef<'_>) -> [u8; LEAF_HEAD] {
    let value_length = match value {
        ValueRef::Inline(bytes) => bytes.len(),
        ValueRef::Overflow(_) => POINTER_SIZE,
    };
    debug_assert!(key.len() + value_length <= MAX_INLINE_SIZE);
    let [key_0, key_1] = (key.len() as u16).to_le_bytes();
    let [value_0, value_1] = (value_length as u16).to_le_bytes();
    [value_flags(value), key_0, key_1, value_0, value_1]
}

fn internal_head(key: &[u8], child: Child) -> [u8; INTERNAL_HEAD] {
    debug_assert!(key.len() <= MAX_KEY_SIZE);
    let mut head = [0; INTERNAL_HEAD];
    head[0..8].copy_from_slice(&child.page.0.to_le_bytes());
    head[SUMMARY].copy_from_slice(&child.summary.encode());
    head[INTERNAL_KEY_LENGTH_AT..].copy_from_slice(&(key.len() as u16).to_le_bytes());
    head
}

fn value_flags(value: ValueRef<'_>) -> u8 {
    match value {
        ValueRef::Inline(_) => 0,
        ValueRef::Overflow(_) => OVERFLOW,
    }
}

/// What a leaf record has in place of the value.
enum ValueBytes<'v> {
    Inline(&'v [u8]),
    Pointer([u8; POINTER_SIZE]),
}

impl<'v> ValueBytes<'v> {
    fn new(value: ValueRef<'v>) -> Self {
        match value {
            ValueRef::Inline(bytes) => Self::Inline(bytes),
            ValueRef::Overflow(overflow) => {
                let mut pointer = [0; POINTER_SIZE];
                pointer[..8].copy_from_slice(&overflow.first.0.to_le_bytes());
                pointer[8..].copy_from_slice(&overflow.length.to_le_bytes());
                Self::Pointer(pointer)
            }
        }
    }

    fn get(&self) -> &[u8] {
        match self {
            Self::Inline(bytes) => bytes,
            Self::Pointer(pointer) => pointer,
        }
    }
}

/// Splits a large value into overflow pages with consecutive IDs.
pub fn overflow_pages(first: PageId, value: &[u8]) -> impl Iterator<Item = (PageId, Page)> {
    let ids = (first.0..).map(PageId);
    ids.zip(value.chunks(OVERFLOW_CAPACITY)).map(|(id, chunk)| {
        let mut page = NodeBuf::new(OVERFLOW_LEVEL);
        page.0[HEADER_SIZE..HEADER_SIZE + chunk.len()].copy_from_slice(chunk);
        (id, page.finish(id))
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

/// Checks the header, which all pages share, and returns the level.
fn verify(id: PageId, page: &Page) -> Result<u8> {
    let bytes = page.bytes();
    if page.is_valid_for(id) {
        return Ok(bytes[0]);
    }
    if bytes[CHECKSUM] != checksum(id, bytes).to_le_bytes() {
        return Err(Error::CorruptPage("checksum does not match"));
    }
    if bytes[1] != FORMAT_VERSION {
        return Err(Error::CorruptPage("unknown format version"));
    }
    if read_u16(bytes, PREFIX_LENGTH_AT) > MAX_KEY_SIZE {
        return Err(Error::CorruptPage("the prefix is longer than a key"));
    }
    page.mark_valid_for(id);
    Ok(bytes[0])
}

/// CRC-32 of the page ID and the whole page except the checksum itself.
fn checksum(id: PageId, bytes: &Bytes) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&id.0.to_le_bytes());
    hasher.update(&bytes[..CHECKSUM.start]);
    hasher.update(&bytes[CHECKSUM.end..]);
    hasher.finalize()
}

fn record_count(bytes: &Bytes) -> usize {
    read_u16(bytes, COUNT_AT)
}

/// Returns what all keys of a node start with.
#[inline]
fn prefix_of(bytes: &Bytes) -> &[u8] {
    &bytes[HEADER_SIZE..offsets_at(bytes)]
}

/// Returns where the offsets of the records begin, after the prefix.
#[inline]
fn offsets_at(bytes: &Bytes) -> usize {
    HEADER_SIZE + read_u16(bytes, PREFIX_LENGTH_AT)
}

fn record_offset(bytes: &Bytes, index: usize) -> usize {
    debug_assert!(index < record_count(bytes), "record index out of range");
    read_u16(bytes, offsets_at(bytes) + index * OFFSET_SIZE)
}

fn key_at(bytes: &Bytes, index: usize, head: usize, length_at: usize) -> &[u8] {
    let offset = record_offset(bytes, index);
    let start = offset + head;
    &bytes[start..start + read_u16(bytes, offset + length_at)]
}

/// Same as `a.cmp(b)`, but faster for the short keys that are common here.
#[inline]
fn compare(mut a: &[u8], mut b: &[u8]) -> Ordering {
    while let (Some((a_chunk, a_rest)), Some((b_chunk, b_rest))) =
        (a.split_first_chunk(), b.split_first_chunk())
    {
        if a_chunk != b_chunk {
            return u64::from_be_bytes(*a_chunk).cmp(&u64::from_be_bytes(*b_chunk));
        }
        (a, b) = (a_rest, b_rest);
    }
    for (a, b) in a.iter().zip(b) {
        if a != b {
            return a.cmp(b);
        }
    }
    a.len().cmp(&b.len())
}

fn read_u16(bytes: &[u8], at: usize) -> usize {
    u16::from_le_bytes([bytes[at], bytes[at + 1]]).into()
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("slice has 8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: PageId = PageId(9);

    /// Adds a record after the others.
    fn push(node: &mut NodeBuf, key: &[u8], value: ValueRef<'_>) -> bool {
        node.insert_value(node.len(), key, value)
    }

    fn open_leaf(mut node: NodeBuf) -> Leaf {
        match Node::open(ID, node.finish(ID)).unwrap() {
            Node::Leaf(leaf) => leaf,
            Node::Internal(_) => panic!("expected a leaf"),
        }
    }

    fn leaf(records: &[(&[u8], &[u8])]) -> Leaf {
        let mut node = NodeBuf::new(0);
        for (key, value) in records {
            assert!(push(&mut node, key, ValueRef::Inline(value)));
        }
        open_leaf(node)
    }

    fn internal(level: u8, children: &[(&[u8], Child)]) -> Internal {
        let mut node = NodeBuf::new(level);
        for (index, (key, child)) in children.iter().enumerate() {
            assert!(node.insert_child(index, key, *child));
        }
        match Node::open(ID, node.finish(ID)).unwrap() {
            Node::Internal(internal) => internal,
            Node::Leaf(_) => panic!("expected an internal node"),
        }
    }

    fn child(page: u64, count: u64, no_overflow: bool) -> Child {
        let pages = count.min(Summary::MAX_PAGES);
        Child {
            page: PageId(page),
            summary: Summary {
                count,
                pages,
                no_overflow,
            },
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
        assert_eq!(leaf.view().len(), 4);
        for (i, (key, value)) in records.iter().enumerate() {
            let (found, found_value) = leaf.view().get(i);
            assert_eq!(
                (found.to_vec().as_slice(), found_value),
                (*key, ValueRef::Inline(value))
            );
        }
    }

    #[test]
    fn leaf_search() {
        let leaf = leaf(&[(b"b", b"1"), (b"d", b"2"), (b"f", b"3")]);
        assert_eq!(leaf.view().search(b"b"), Ok(0));
        assert_eq!(leaf.view().search(b"d"), Ok(1));
        assert_eq!(leaf.view().search(b"f"), Ok(2));
        assert_eq!(leaf.view().search(b"a"), Err(0));
        assert_eq!(leaf.view().search(b"c"), Err(1));
        assert_eq!(leaf.view().search(b"dd"), Err(2));
        assert_eq!(leaf.view().search(b"g"), Err(3));
    }

    #[test]
    fn empty_leaf() {
        let leaf = leaf(&[]);
        assert_eq!(leaf.view().len(), 0);
        assert_eq!(leaf.view().search(b"a"), Err(0));
    }

    #[test]
    fn internal_round_trip() {
        let children: [(&[u8], Child); 3] = [
            (b"", child(7, 0, true)),
            (b"m", child(u64::MAX, Summary::MAX_COUNT, false)),
            (b"mm", child(0, Summary::MAX_COUNT, true)),
        ];
        let node = internal(3, &children);
        assert_eq!(node.view().level(), 3);
        assert_eq!(node.view().len(), 3);
        for (i, expected) in children.iter().enumerate() {
            let (key, child) = node.view().get(i);
            assert_eq!((key.to_vec().as_slice(), child), *expected);
        }
    }

    #[test]
    fn summary_round_trip() {
        let values = [0, 1, 0xff, 1 << 31, 1 << 32, 0x123_4567_89ab];
        let counts = values.iter().copied().chain([Summary::MAX_COUNT]);
        for count in counts {
            let pages = values.iter().copied().chain([Summary::MAX_PAGES]);
            for (pages, no_overflow) in pages.flat_map(|pages| [(pages, true), (pages, false)]) {
                let summary = Summary {
                    count,
                    pages,
                    no_overflow,
                };
                let bytes = summary.encode();
                assert_eq!(Summary::decode(&bytes), summary);
                // The reserved flags stay 0.
                assert_eq!(bytes[0] & 0b1110, 0);
            }
        }
    }

    #[test]
    #[should_panic(expected = "record count overflow")]
    fn too_many_records_are_rejected() {
        let summary = Summary {
            count: Summary::MAX_COUNT + 1,
            ..Summary::EMPTY
        };
        summary.encode();
    }

    #[test]
    #[should_panic(expected = "page count overflow")]
    fn too_many_pages_are_rejected() {
        let summary = Summary {
            pages: Summary::MAX_PAGES + 1,
            ..Summary::EMPTY
        };
        summary.encode();
    }

    #[test]
    fn internal_search() {
        let c = child(1, 1, true);
        let node = internal(1, &[(b"", c), (b"b", c), (b"m", c)]);
        assert_eq!(node.view().search(b""), 0);
        assert_eq!(node.view().search(b"apple"), 0);
        assert_eq!(node.view().search(b"b"), 1);
        assert_eq!(node.view().search(b"banana"), 1);
        assert_eq!(node.view().search(b"m"), 2);
        assert_eq!(node.view().search(b"z"), 2);
    }

    #[test]
    fn full_leaf_keeps_every_record() {
        let mut node = NodeBuf::new(0);
        let mut pushed = 0u32;
        while push(
            &mut node,
            &pushed.to_be_bytes(),
            ValueRef::Inline(&[pushed as u8; 7]),
        ) {
            pushed += 1;
        }
        // Each record takes 2 + 5 + 4 + 7 = 18 bytes of the 4084 available, so 226 fit as
        // they are. The keys up to 255 start with the same 3 bytes, and a record without
        // them takes 15. The next key shares only 2 bytes, and 257 records of 16 are too much.
        assert_eq!(pushed, 256);

        let leaf = open_leaf(node);
        assert_eq!(leaf.view().len(), 256);
        for i in 0..pushed {
            let (key, value) = leaf.view().get(i as usize);
            assert_eq!(key.to_vec(), i.to_be_bytes());
            assert_eq!(value, ValueRef::Inline(&[i as u8; 7]));
        }
    }

    #[test]
    fn random_edits_match_a_list() {
        let mut random = crate::test_util::Random(1);
        for _ in 0..50 {
            let mut node = NodeBuf::new(0);
            let mut model: Vec<(Vec<u8>, Vec<u8>)> = vec![];
            for _ in 0..500 {
                let (key, value) = (random.bytes(6), random.bytes(300));
                let new = ValueRef::Inline(&value);
                match model.binary_search_by(|record| record.0.cmp(&key)) {
                    Ok(index) if random.below(2) == 0 => {
                        node.remove(index);
                        model.remove(index);
                    }
                    Ok(index) => {
                        let same_size = model[index].1.len() == value.len();
                        assert_eq!(node.replace_value(index, new), same_size);
                        if same_size {
                            model[index].1 = value;
                        }
                    }
                    Err(index) => {
                        let mut with_new = model.clone();
                        with_new.insert(index, (key.clone(), value.clone()));
                        // A node that has a prefix can take a record that it would refuse
                        // when written again. It refuses only what does not fit then.
                        let fits = node.insert_value(index, &key, new);
                        assert!(fits || least_space(&with_new) > CAPACITY);
                        if fits {
                            assert!(node.is_last_insert(index));
                            model.insert(index, (key, value));
                        }
                    }
                }
                assert_eq!(node.len(), model.len());
                for (index, (key, value)) in model.iter().enumerate() {
                    let (found, found_value) = node.leaf().get(index);
                    assert_eq!(found.to_vec(), *key);
                    assert_eq!(found_value, ValueRef::Inline(value));
                }
            }
        }
    }

    /// Returns the space that the records of a leaf take when it is written again: with the
    /// longest prefix, if that frees enough.
    fn least_space(records: &[(Vec<u8>, Vec<u8>)]) -> usize {
        let mut prefix = match records {
            [first, .., last] => first
                .0
                .iter()
                .zip(&last.0)
                .take_while(|(a, b)| a == b)
                .count(),
            _ => 0,
        };
        if prefix * records.len().saturating_sub(1) < MIN_SAVED_BY_PREFIX {
            prefix = 0;
        }
        let sizes = records
            .iter()
            .map(|(key, value)| OFFSET_SIZE + LEAF_HEAD + key.len() - prefix + value.len());
        prefix + sizes.sum::<usize>()
    }

    /// A key that starts like many others: a few choices for each part.
    fn shared_key(random: &mut crate::test_util::Random) -> Vec<u8> {
        let mut key = Vec::new();
        for part in 0..random.below(5) {
            let choices = [1, 2, 3, 200][part.min(3)];
            key.extend_from_slice(&[30 + random.below(choices) as u8; 3][..1 + random.below(3)]);
        }
        key
    }

    #[test]
    fn a_leaf_whose_keys_start_the_same_matches_a_list() {
        let mut random = crate::test_util::Random(7);
        let mut most = 0;
        for _ in 0..300 {
            let mut node = NodeBuf::new(0);
            let mut model: Vec<(Vec<u8>, Vec<u8>)> = vec![];
            for _ in 0..600 {
                let key = shared_key(&mut random);
                let length = random.below(4);
                let value = random.bytes(length);
                let new = ValueRef::Inline(&value);
                match model.binary_search_by(|record| record.0.cmp(&key)) {
                    Ok(index) if random.below(3) > 0 => {
                        node.remove(index);
                        model.remove(index);
                    }
                    Ok(index) => {
                        let same_size = model[index].1.len() == value.len();
                        assert_eq!(node.replace_value(index, new), same_size);
                        if same_size {
                            model[index].1 = value;
                        }
                    }
                    Err(index) => {
                        let mut with_new = model.clone();
                        with_new.insert(index, (key.clone(), value.clone()));
                        // A node that has a prefix can take a record that it would refuse
                        // when written again. It refuses only what does not fit then.
                        let fits = node.insert_value(index, &key, new);
                        assert!(fits || least_space(&with_new) > CAPACITY);
                        if fits {
                            assert!(node.is_last_insert(index));
                            model = with_new;
                        }
                    }
                }
                assert!(node.size() <= CAPACITY);
                assert!(node.least_size() <= node.size());
            }
            most = most.max(model.len());
            // What was stored is read back, and so is every record that moves to a new node.
            let mut copy = NodeBuf::new(0);
            for index in 0..node.len() {
                assert_eq!(node.key(index), model[index].0);
                assert!(copy.insert(index, &node.record(index)));
            }
            for leaf in [open_leaf(node), open_leaf(copy)] {
                let leaf = leaf.view();
                assert_eq!(leaf.len(), model.len());
                for (index, (key, value)) in model.iter().enumerate() {
                    let (found, found_value) = leaf.get(index);
                    assert_eq!(found.to_vec(), *key);
                    assert_eq!(found.len(), key.len());
                    assert_eq!(found_value, ValueRef::Inline(value));
                    assert_eq!(leaf.search(key), Ok(index));
                }
                for _ in 0..200 {
                    let mut key = shared_key(&mut random);
                    if random.below(4) == 0 {
                        let length = random.below(3);
                        key = random.bytes(length);
                    }
                    let expected = model.binary_search_by(|record| record.0.cmp(&key));
                    assert_eq!(leaf.search(&key), expected);
                    for (index, record) in model.iter().enumerate().take(5) {
                        assert_eq!(leaf.get(index).0.compare(&key), record.0.cmp(&key));
                    }
                }
            }
        }
        assert!(most > 100, "the nodes have to get full: {most}");
    }

    #[test]
    fn an_internal_node_whose_keys_start_the_same_matches_a_list() {
        let mut random = crate::test_util::Random(8);
        let mut with_prefix = 0;
        for round in 0..300 {
            let start = [b'k'; 40];
            let start = &start[..random.below(41)];
            let mut keys: Vec<Vec<u8>> = vec![vec![]];
            let mut node = NodeBuf::new(1);
            // What is given for the first key does not count.
            assert!(node.insert_child(0, b"ignored", child(0, 1, true)));
            let mut page = 1;
            loop {
                let key = [start, &shared_key(&mut random)].concat();
                let Err(index) = keys.binary_search(&key) else {
                    continue;
                };
                if index == 0 {
                    continue; // Nothing is inserted before the first child.
                }
                if !node.insert_child(index, &key, child(page, page, true)) {
                    break;
                }
                keys.insert(index, key);
                page += 1;
                if random.below(10) == 0 && keys.len() > 2 {
                    let index = 1 + random.below(keys.len() - 1);
                    node.remove(index);
                    keys.remove(index);
                }
            }
            with_prefix += usize::from(node.prefix_length() > 0);
            let mut copy = NodeBuf::new(1);
            for index in 0..node.len() {
                assert_eq!(node.key(index), keys[index]);
                assert!(copy.insert(index, &node.record(index)));
            }
            // A node can lose its first child, and the next one is then the first.
            if round % 2 == 0 {
                node.remove(0);
                node.clear_first_key();
                keys.remove(0);
                keys[0] = vec![];
            }
            for (node, keys) in [(node, &keys), (copy, &keys)] {
                if node.len() != keys.len() {
                    continue; // The copy still has the first child.
                }
                let node = match Node::open(ID, node.clone().finish(ID)).unwrap() {
                    Node::Internal(internal) => internal,
                    Node::Leaf(_) => panic!("expected an internal node"),
                };
                let node = node.view();
                for (index, key) in keys.iter().enumerate() {
                    assert_eq!(node.get(index).0.to_vec(), *key);
                }
                for _ in 0..200 {
                    let mut key = [start, &shared_key(&mut random)].concat();
                    if random.below(4) == 0 {
                        let length = random.below(3);
                        key = random.bytes(length);
                    }
                    let expected = keys.partition_point(|other| *other <= key) - 1;
                    assert_eq!(node.search(&key), expected, "{key:?} in {keys:?}");
                }
            }
        }
        assert!(
            with_prefix > 100,
            "the nodes have to get a prefix: {with_prefix}"
        );
    }

    #[test]
    fn compare_is_the_order_of_bytes() {
        let mut random = crate::test_util::Random(1);
        for _ in 0..20_000 {
            let mut a = random.bytes(40);
            let mut b = a.clone();
            for key in [&mut a, &mut b] {
                key.truncate(random.below(41));
                if !key.is_empty() && random.below(2) == 0 {
                    let index = random.below(key.len());
                    key[index] = random.below(256) as u8;
                }
            }
            assert_eq!(compare(&a, &b), a.cmp(&b));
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
        let mut node = NodeBuf::new(0);
        assert!(push(&mut node, b"a", ValueRef::Inline(b"small")));
        assert!(push(
            &mut node,
            &[b'b'; MAX_KEY_SIZE],
            ValueRef::Overflow(overflow)
        ));
        let leaf = open_leaf(node);
        assert_eq!(leaf.view().get(0).1, ValueRef::Inline(b"small"));
        assert_eq!(leaf.view().get(1).1, ValueRef::Overflow(overflow));
    }

    #[test]
    fn overflow_pages_and_nodes_are_not_mixed_up() {
        let (id, page) = overflow_pages(ID, b"value").next().unwrap();
        assert_eq!(id, ID);
        assert!(open_overflow(ID, &page).unwrap().starts_with(b"value"));
        assert!(matches!(Node::open(ID, page), Err(Error::CorruptPage(_))));

        let leaf = NodeBuf::new(0).finish(ID);
        assert!(matches!(
            open_overflow(ID, &leaf),
            Err(Error::CorruptPage(_))
        ));
    }

    #[test]
    fn any_changed_byte_is_detected() {
        let mut node = NodeBuf::new(0);
        assert!(push(&mut node, b"key", ValueRef::Inline(b"value")));
        let page = node.finish(ID);
        for i in 0..PAGE_SIZE {
            let mut bytes = Box::new(*page.bytes());
            bytes[i] ^= 1;
            assert!(matches!(
                Node::open(ID, Page::new(&bytes)),
                Err(Error::CorruptPage(_))
            ));
        }
    }

    #[test]
    fn page_with_another_id_is_detected() {
        let leaf = NodeBuf::new(0).finish(PageId(10));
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
        // Byte 1 is the format version. Bytes 6 and 7 are the prefix length, which is never
        // more than a key can be.
        for at in [1, 7] {
            let mut bytes = Box::new(*NodeBuf::new(0).finish(ID).bytes());
            bytes[at] += 0x10;
            let checksum = checksum(ID, &bytes);
            bytes[CHECKSUM].copy_from_slice(&checksum.to_le_bytes());
            assert!(matches!(
                Node::open(ID, Page::new(&bytes)),
                Err(Error::CorruptPage(_))
            ));
        }
    }
}
