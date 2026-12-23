//! What a simulation really did.

/// How often each thing happened, so that a test can check that it really tried them.
#[derive(Default, Debug)]
pub struct Counts {
    pub changes: usize,
    /// Changes that failed, and were saved by the change after them.
    pub settled: usize,
    /// Commits that conflicted, as an unsure change before them was saved.
    pub conflicts: usize,
    pub reopened: usize,
    pub taken_over: usize,
    /// Pages that compaction moved into another segment.
    pub moved: usize,
    /// Segments and checkpoints that reclaim deleted.
    pub reclaimed: usize,
    /// Segments that a replaced store created where reclaim had deleted one.
    pub stale: usize,
    /// Reads from the disk cache.
    pub cached: u64,
    /// Flushes of a local log.
    pub flushed: usize,
    /// Times that a store with a local log opened again on the same machine, and found
    /// changes in it that no segment had.
    pub recovered: usize,
    /// Times that another machine took over, and changes in the old log were lost.
    pub lost: usize,
    /// Restores to an earlier time.
    pub restored: usize,
    /// Those to a state that was not the newest.
    pub went_back: usize,
}

impl Counts {
    pub fn add(&mut self, counts: &Counts) {
        self.changes += counts.changes;
        self.settled += counts.settled;
        self.conflicts += counts.conflicts;
        self.reopened += counts.reopened;
        self.taken_over += counts.taken_over;
        self.moved += counts.moved;
        self.reclaimed += counts.reclaimed;
        self.stale += counts.stale;
        self.cached += counts.cached;
        self.flushed += counts.flushed;
        self.recovered += counts.recovered;
        self.lost += counts.lost;
        self.restored += counts.restored;
        self.went_back += counts.went_back;
    }

    /// So that the test does not pass by doing nothing.
    pub fn assert_enough_happened(&self) {
        assert!(self.changes > 3_000, "{self:?}");
        assert!(self.settled > 100, "{self:?}");
        assert!(self.conflicts > 10, "{self:?}");
        assert!(self.reopened > 500, "{self:?}");
        assert!(self.taken_over > 50, "{self:?}");
        assert!(self.moved > 1_000, "{self:?}");
        assert!(self.reclaimed > 1_000, "{self:?}");
        assert!(self.stale > 10, "{self:?}");
        assert!(self.cached > 10_000, "{self:?}");
        assert!(self.flushed > 100, "{self:?}");
        assert!(self.recovered > 50, "{self:?}");
        assert!(self.lost > 20, "{self:?}");
        assert!(self.restored > 300, "{self:?}");
        assert!(self.went_back > 100, "{self:?}");
    }
}
