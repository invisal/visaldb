//! Counts the rows that statements read, to see which work a server does.
//!
//! The count is of the thread, so that threads never wait for each other. A statement has read
//! what was added between its start and its end, if it stays on one thread.

use std::cell::Cell;

thread_local! {
    static ROWS_READ: Cell<u64> = const { Cell::new(0) };
}

/// How many rows this thread has read since it started. Rows that were skipped, such as for an
/// OFFSET or `count(*)`, do not count, and neither do the definitions of tables.
pub fn rows_read() -> u64 {
    ROWS_READ.get()
}

pub(crate) fn add(rows: u64) {
    ROWS_READ.set(ROWS_READ.get().wrapping_add(rows));
}

/// The rows of one scan, which are added once it ends: most rows take only a few nanoseconds.
#[derive(Default)]
pub(crate) struct Count(u64);

impl Count {
    #[inline]
    pub fn one(&mut self) {
        self.0 += 1;
    }
}

impl Drop for Count {
    fn drop(&mut self) {
        add(self.0);
    }
}
