//! Remembers what a transaction reads and writes, to find out at commit whether
//! it conflicts with transactions that were committed in the meantime.

use std::{
    collections::HashMap,
    ops::{Bound, RangeBounds},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use crate::{Error, Result};

/// Most memory for the keys that one transaction wrote.
const MAX_WRITE_BYTES: usize = 4 << 20;

/// Most keys and ranges to remember for one group of keys.
const MAX_READS: usize = 10_000;

pub struct Tracker {
    /// The transaction fails after this.
    deadline: Instant,
    /// Behind a lock because reading does not need `&mut`.
    reads: Mutex<Reads>,
    /// `None` if these were too many to remember.
    writes: Option<Keys>,
}

impl Tracker {
    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            reads: Mutex::new(Reads::new(MAX_READS)),
            writes: Some(Keys::default()),
        }
    }

    pub fn check_time(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(Error::TransactionExpired);
        }
        Ok(())
    }

    pub fn read(&self, key: &[u8]) {
        self.reads().add_key(key);
    }

    /// Must be called when a cursor is opened, and `scanned` when it is dropped.
    pub fn begin_scan(&self) {
        self.reads().open_scans += 1;
    }

    /// `end` is not part of the range. `None` means that it has no end.
    pub fn scanned(&self, start: Vec<u8>, end: Option<Vec<u8>>) {
        let mut reads = self.reads();
        reads.open_scans -= 1;
        reads.add_range(Range { start, end });
    }

    pub fn wrote(&mut self, key: &[u8]) {
        if let Some(writes) = &mut self.writes {
            writes.push(key);
            if writes.size() > MAX_WRITE_BYTES {
                self.writes = None;
            }
        }
    }

    /// Ends the tracking, when the transaction commits.
    pub fn finish(self) -> Tracked {
        let reads = self.reads.into_inner();
        let mut reads = reads.unwrap_or_else(PoisonError::into_inner);
        reads.sort();
        Tracked {
            reads,
            writes: self.writes.map(Arc::new),
        }
    }

    fn reads(&self) -> MutexGuard<'_, Reads> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a transaction read and wrote.
pub struct Tracked {
    reads: Reads,
    /// `None` if these were too many to remember.
    pub writes: Option<Arc<Keys>>,
}

impl Tracked {
    /// Returns whether the transaction read any of these keys, also if the key
    /// did not exist then.
    pub fn has_read_any(&self, keys: &Keys) -> bool {
        keys.iter().any(|key| self.reads.covers(key))
    }
}

/// Many keys in one allocation.
#[derive(Default)]
pub struct Keys {
    bytes: Vec<u8>,
    /// Where each key ends in `bytes`.
    ends: Vec<usize>,
}

impl Keys {
    /// Adds a key, unless it is the same as the last one.
    fn push(&mut self, key: &[u8]) {
        if self.iter().next_back() != Some(key) {
            self.bytes.extend_from_slice(key);
            self.ends.push(self.bytes.len());
        }
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        (0..self.ends.len()).map(|index| {
            let start = index
                .checked_sub(1)
                .map_or(0, |previous| self.ends[previous]);
            &self.bytes[start..self.ends[index]]
        })
    }

    /// Returns each key once, in order.
    pub fn sorted(&self) -> Vec<&[u8]> {
        let mut keys: Vec<_> = self.iter().collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    pub fn size(&self) -> usize {
        self.bytes.len() + self.ends.len() * size_of::<usize>()
    }
}

/// From `start` to before `end`, or without an end.
struct Range {
    start: Vec<u8>,
    end: Option<Vec<u8>>,
}

impl Range {
    fn is_empty(&self) -> bool {
        self.end.as_ref().is_some_and(|end| *end <= self.start)
    }

    /// Makes this range cover another one too, which must start inside it.
    fn extend(&mut self, other: Self) {
        let is_longer = match (&self.end, &other.end) {
            (Some(end), Some(other)) => other > end,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if is_longer {
            self.end = other.end;
        }
    }
}

/// The first bytes of a key. In a database this is the ID of a table or index.
type Prefix = [u8; 4];

/// The keys and ranges that a transaction read.
///
/// If there are too many with the same prefix, all keys with that prefix count as
/// read. This can only lead to a conflict that was not needed, and never hides
/// one.
struct Reads {
    groups: HashMap<Prefix, Group>,
    /// Ranges with more than one prefix, and keys that are shorter than one.
    others: Group,
    max_reads: usize,
    /// The prefix of a group that is full, so that its keys can be skipped quickly.
    full: Option<Prefix>,
    /// Cursors that did not report yet what they read.
    open_scans: usize,
}

#[derive(Default)]
struct Group {
    keys: Keys,
    ranges: Vec<Range>,
    /// There were too many, so this counts as everything.
    is_full: bool,
}

impl Reads {
    fn new(max_reads: usize) -> Self {
        Self {
            groups: HashMap::new(),
            others: Group::default(),
            max_reads,
            full: None,
            open_scans: 0,
        }
    }

    fn add_key(&mut self, key: &[u8]) {
        let prefix = key.first_chunk();
        if self.full.is_some() && self.full.as_ref() == prefix {
            return;
        }
        let group = match prefix {
            Some(prefix) => self.groups.entry(*prefix).or_default(),
            None => &mut self.others,
        };
        if !group.is_full {
            group.keys.push(key);
            group.limit(self.max_reads);
        }
        if group.is_full {
            self.full = prefix.copied();
        }
    }

    fn add_range(&mut self, range: Range) {
        if range.is_empty() {
            return;
        }
        let group = match range.prefix() {
            Some(prefix) => self.groups.entry(prefix).or_default(),
            None => &mut self.others,
        };
        if !group.is_full {
            group.ranges.push(range);
            group.limit(self.max_reads);
        }
    }

    /// Must be called before `covers`.
    fn sort(&mut self) {
        self.others.sort();
        self.groups.values_mut().for_each(Group::sort);
    }

    /// Returns whether `key` was read, also if it did not exist then.
    fn covers(&self, key: &[u8]) -> bool {
        let group = key.first_chunk().and_then(|prefix| self.groups.get(prefix));
        // A cursor that was leaked may have read anything.
        self.open_scans > 0
            || self.others.covers(key)
            || group.is_some_and(|group| group.covers(key))
    }
}

impl Range {
    /// Returns the prefix that all keys in the range have, if there is one.
    fn prefix(&self) -> Option<Prefix> {
        let prefix = *self.start.first_chunk()?;
        let next = u32::from_be_bytes(prefix).checked_add(1)?;
        let is_inside = *self.end.as_deref()? <= next.to_be_bytes()[..];
        is_inside.then_some(prefix)
    }
}

impl Group {
    fn limit(&mut self, max_reads: usize) {
        if self.keys.ends.len() + self.ranges.len() > max_reads {
            *self = Self {
                is_full: true,
                ..Self::default()
            };
        }
    }

    /// Turns everything into sorted ranges that do not overlap.
    fn sort(&mut self) {
        let keys = std::mem::take(&mut self.keys);
        self.ranges.extend(keys.iter().map(|key| Range {
            start: key.to_vec(),
            end: Some(next_key(key)),
        }));
        self.ranges.sort_unstable_by(|a, b| a.start.cmp(&b.start));
        let mut merged: Vec<Range> = Vec::new();
        for range in std::mem::take(&mut self.ranges) {
            match merged.last_mut() {
                Some(last) if last.end.as_ref().is_none_or(|end| *end >= range.start) => {
                    last.extend(range);
                }
                _ => merged.push(range),
            }
        }
        self.ranges = merged;
    }

    fn covers(&self, key: &[u8]) -> bool {
        let after = self
            .ranges
            .partition_point(|range| range.start.as_slice() <= key);
        let end = after.checked_sub(1).map(|index| &self.ranges[index].end);
        self.is_full || end.is_some_and(|end| end.as_ref().is_none_or(|end| key < end.as_slice()))
    }
}

/// Returns the first key after `key`.
pub fn next_key(key: &[u8]) -> Vec<u8> {
    [key, &[0]].concat()
}

/// Returns the first key of a range, and the first one after it.
pub fn normalize(range: &impl RangeBounds<Vec<u8>>) -> (Vec<u8>, Option<Vec<u8>>) {
    let start = match range.start_bound() {
        Bound::Included(key) => key.clone(),
        Bound::Excluded(key) => next_key(key),
        Bound::Unbounded => Vec::new(),
    };
    let end = match range.end_bound() {
        Bound::Included(key) => Some(next_key(key)),
        Bound::Excluded(key) => Some(key.clone()),
        Bound::Unbounded => None,
    };
    (start, end)
}

#[cfg(test)]
impl Tracker {
    /// Returns whether a change of `key` by someone else would be a conflict.
    pub fn has_read(&self, key: &[u8]) -> bool {
        let mut reads = self.reads();
        reads.sort();
        reads.covers(key)
    }

    pub fn written(&self) -> Option<Vec<&[u8]>> {
        Some(self.writes.as_ref()?.iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Random;

    #[test]
    fn reads_match_a_list_of_ranges() {
        let mut random = Random(1);
        for max_reads in [MAX_READS, 5] {
            let mut reads = Reads::new(max_reads);
            let mut model = Vec::new();
            for _ in 0..300 {
                let (start, end) = (random.bytes(9), random.bytes(9));
                if random.below(10) > 0 {
                    reads.add_key(&start);
                    model.push((start.clone(), next_key(&start)));
                } else if start.len() > 5 {
                    // Short ones would soon cover everything.
                    let end = match random.below(10) {
                        0 => [&start[..3], b"\xff\xff"].concat(), // Other prefixes.
                        _ => [&start[..], &end].concat(),
                    };
                    let range = Range {
                        start: start.clone(),
                        end: Some(end.clone()),
                    };
                    reads.add_range(range);
                    model.push((start, end));
                }
            }
            reads.sort();
            let mut extra = 0;
            for _ in 0..5_000 {
                let key = random.bytes(10);
                let expected = model.iter().any(|(start, end)| *start <= key && key < *end);
                let found = reads.covers(&key);
                assert!(found || !expected, "missed {key:?}");
                extra += usize::from(found && !expected);
            }
            // Exact, unless there were too many.
            assert_eq!(extra > 0, max_reads == 5);
        }
    }

    #[test]
    fn too_many_reads_only_count_for_their_prefix() {
        let mut reads = Reads::new(MAX_READS);
        for i in 0..=MAX_READS as u32 {
            reads.add_key(&[&[0, 0, 0, 1], &i.to_be_bytes()[..]].concat());
            reads.add_key(&[0, 0, 0, 2, (i % 2) as u8]);
        }
        reads.add_key(&[0, 0, 0, 3, 5]);
        reads.sort();
        assert!(reads.covers(&[0, 0, 0, 1, 99, 99]));
        assert!(reads.covers(&[0, 0, 0, 3, 5]));
        assert!(!reads.covers(&[0, 0, 0, 3, 6]));
        assert!(!reads.covers(&[0, 0, 0, 4]));
    }

    #[test]
    fn range_without_an_end_covers_the_rest() {
        let mut reads = Reads::new(MAX_READS);
        let (start, end) = normalize(&(b"b".to_vec()..));
        reads.add_range(Range { start, end });
        reads.add_key(b"c");
        reads.sort();
        assert!(!reads.covers(b"a"));
        assert!(reads.covers(b"b"));
        assert!(reads.covers(b"zzzzzz"));
    }

    #[test]
    fn too_many_writes_are_forgotten() {
        let mut tracker = Tracker::new(Instant::now());
        tracker.wrote(b"a");
        tracker.wrote(b"a");
        assert_eq!(tracker.written().unwrap(), [b"a"]);
        for i in 0..MAX_WRITE_BYTES as u32 / 100 {
            tracker.wrote(&[&i.to_be_bytes()[..], &[0; 100]].concat());
        }
        assert!(tracker.written().is_none());
    }
}
