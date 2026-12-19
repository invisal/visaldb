//! Remembers what a transaction reads and writes, to find out at commit whether
//! it conflicts with transactions that were committed in the meantime.

use std::{
    ops::{Bound, RangeBounds},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use crate::{Error, Result};

/// Most memory for the keys that one transaction read, and for those it wrote.
const MAX_BYTES: usize = 4 << 20;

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
            reads: Mutex::new(Reads::new(MAX_BYTES)),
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
            if writes.size() > MAX_BYTES {
                self.writes = None;
            }
        }
    }

    fn reads(&self) -> MutexGuard<'_, Reads> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Many keys in one allocation.
#[derive(Default)]
struct Keys {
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

    fn iter(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        (0..self.ends.len()).map(|index| {
            let start = index
                .checked_sub(1)
                .map_or(0, |previous| self.ends[previous]);
            &self.bytes[start..self.ends[index]]
        })
    }

    fn size(&self) -> usize {
        self.bytes.len() + self.ends.len() * size_of::<usize>()
    }
}

/// From `start` to before `end`, or without an end.
struct Range {
    start: Vec<u8>,
    end: Option<Vec<u8>>,
}

impl Range {
    fn size(&self) -> usize {
        size_of::<Self>() + self.start.len() + self.end.as_ref().map_or(0, Vec::len)
    }

    fn is_empty(&self) -> bool {
        self.end.as_ref().is_some_and(|end| *end <= self.start)
    }

    /// Makes this range cover another one too, which must not start earlier, and
    /// everything in between.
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

/// The keys and ranges that a transaction read.
///
/// If they take too much memory, close ones are combined. This may cover keys
/// that were not read, which can only lead to a conflict that was not needed,
/// and never hides one.
struct Reads {
    keys: Keys,
    ranges: Vec<Range>,
    range_bytes: usize,
    max_bytes: usize,
    /// Cursors that did not report yet what they read.
    open_scans: usize,
}

impl Reads {
    fn new(max_bytes: usize) -> Self {
        Self {
            keys: Keys::default(),
            ranges: Vec::new(),
            range_bytes: 0,
            max_bytes,
            open_scans: 0,
        }
    }

    fn add_key(&mut self, key: &[u8]) {
        self.keys.push(key);
        self.limit_size();
    }

    fn add_range(&mut self, range: Range) {
        if !range.is_empty() {
            self.range_bytes += range.size();
            self.ranges.push(range);
            self.limit_size();
        }
    }

    fn limit_size(&mut self) {
        if self.keys.size() + self.range_bytes <= self.max_bytes {
            return;
        }
        self.merge();
        // Go well below the limit, so that this does not happen all the time.
        while self.range_bytes > self.max_bytes / 2 && self.ranges.len() > 1 {
            let mut ranges = std::mem::take(&mut self.ranges).into_iter();
            while let Some(mut range) = ranges.next() {
                if let Some(next) = ranges.next() {
                    range.extend(next);
                }
                self.ranges.push(range);
            }
            self.range_bytes = self.ranges.iter().map(Range::size).sum();
        }
    }

    /// Turns everything into sorted ranges that do not overlap.
    fn merge(&mut self) {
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
        self.range_bytes = merged.iter().map(Range::size).sum();
        self.ranges = merged;
    }

    /// Returns whether `key` was read, also if it did not exist then.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the conflict check"))]
    fn covers(&mut self, key: &[u8]) -> bool {
        if self.open_scans > 0 {
            return true; // A cursor was leaked, so anything may have been read.
        }
        self.merge();
        let after = self
            .ranges
            .partition_point(|range| range.start.as_slice() <= key);
        after > 0 && {
            let end = &self.ranges[after - 1].end;
            end.as_ref().is_none_or(|end| key < end.as_slice())
        }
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
        self.reads().covers(key)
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
        for max_bytes in [MAX_BYTES, 2_000] {
            let mut reads = Reads::new(max_bytes);
            let mut model = Vec::new();
            for _ in 0..500 {
                let (start, end) = (random.bytes(8), random.bytes(8));
                if random.below(10) > 0 {
                    reads.add_key(&start);
                    model.push((start.clone(), next_key(&start)));
                } else if start.len() > 5 {
                    // Short ones would soon cover everything.
                    let end = [&start[..], &end].concat();
                    let range = Range {
                        start: start.clone(),
                        end: Some(end.clone()),
                    };
                    reads.add_range(range);
                    model.push((start, end));
                }
                assert!(reads.keys.size() + reads.range_bytes <= max_bytes);
            }
            let mut extra = 0;
            for _ in 0..5_000 {
                let key = random.bytes(9);
                let expected = model.iter().any(|(start, end)| *start <= key && key < *end);
                let found = reads.covers(&key);
                assert!(found || !expected, "missed {key:?}");
                extra += usize::from(found && !expected);
            }
            // Exact, unless memory was short.
            assert_eq!(extra > 0, max_bytes == 2_000);
        }
    }

    #[test]
    fn range_without_an_end_covers_the_rest() {
        let mut reads = Reads::new(MAX_BYTES);
        let (start, end) = normalize(&(b"b".to_vec()..));
        reads.add_range(Range { start, end });
        reads.add_key(b"c");
        assert!(!reads.covers(b"a"));
        assert!(reads.covers(b"b"));
        assert!(reads.covers(b"zzz"));
    }

    #[test]
    fn too_many_writes_are_forgotten() {
        let mut tracker = Tracker::new(Instant::now());
        tracker.wrote(b"a");
        tracker.wrote(b"a");
        assert_eq!(tracker.written().unwrap(), [b"a"]);
        for i in 0..MAX_BYTES as u32 / 100 {
            tracker.wrote(&[&i.to_be_bytes()[..], &[0; 100]].concat());
        }
        assert!(tracker.written().is_none());
    }
}
