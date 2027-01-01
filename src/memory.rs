//! A limit for the memory that one statement keeps while it runs.
//!
//! A sort, a join by hash, grouping and the result keep rows in memory, as many as the statement
//! has. Nothing of that goes to a disk, so without a limit, one statement can take all the
//! memory of a server, and the system then ends it for every client. With the limit, only that
//! statement fails.
//!
//! What is kept is counted for the thread, so that threads never wait for each other: a
//! statement stays on one thread, and a thread runs one statement at a time. Each buffer has a
//! [`Kept`], which counts what the buffer keeps, and gives it back when the buffer is dropped.
//!
//! The count is an estimate. It leaves out what a collection needs for itself, and the pages of
//! a transaction that are not saved yet.

use std::{
    cell::Cell,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{Error, Result, relational::Value};

/// Unless it is set.
pub const STATEMENT_MEMORY: u64 = 1 << 30;

static LIMIT: AtomicU64 = AtomicU64::new(STATEMENT_MEMORY);

thread_local! {
    static KEPT: Cell<u64> = const { Cell::new(0) };
    /// The limit of this thread, so that a test does not change the limit of the others.
    #[cfg(test)]
    static LIMIT_HERE: Cell<Option<u64>> = const { Cell::new(None) };
}

fn limit() -> u64 {
    #[cfg(test)]
    if let Some(limit) = LIMIT_HERE.get() {
        return limit;
    }
    LIMIT.load(Ordering::Relaxed)
}

/// Sets the limit for the statements of this thread, and returns what this thread keeps now,
/// which is nothing unless a statement runs.
#[cfg(test)]
pub(crate) fn set_for_this_thread(bytes: Option<u64>) -> u64 {
    LIMIT_HERE.set(bytes);
    KEPT.get()
}

/// Sets how many bytes one statement can keep in memory, for all databases of this process.
/// A statement that runs now can still fail by it.
pub fn set_statement_memory(bytes: u64) {
    LIMIT.store(bytes, Ordering::Relaxed);
}

pub fn statement_memory() -> u64 {
    LIMIT.load(Ordering::Relaxed)
}

/// What one buffer of a statement keeps in memory.
#[derive(Debug, Default)]
pub(crate) struct Kept(u64);

impl Kept {
    /// Fails if the statement then keeps more than the limit.
    #[inline]
    pub fn add(&mut self, bytes: usize) -> Result<()> {
        let bytes = bytes as u64;
        let kept = KEPT.get().saturating_add(bytes);
        let limit = limit();
        if kept > limit {
            return Err(Error::StatementMemory(limit));
        }
        KEPT.set(kept);
        self.0 += bytes;
        Ok(())
    }

    #[inline]
    pub fn add_row(&mut self, row: &[Value]) -> Result<()> {
        self.add(size_of_row(row))
    }

    /// The buffer no longer has these bytes.
    pub fn give_back(&mut self, bytes: usize) {
        let bytes = (bytes as u64).min(self.0);
        self.0 -= bytes;
        // Not below zero, if the buffer is dropped on another thread than it was filled on.
        KEPT.set(KEPT.get().saturating_sub(bytes));
    }

    /// The buffer is empty again.
    pub fn clear(&mut self) {
        self.give_back(self.0 as usize);
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.clear();
    }
}

/// About how many bytes a row takes in memory, with its list.
#[inline]
pub(crate) fn size_of_row(row: &[Value]) -> usize {
    size_of::<Vec<Value>>() + row.iter().map(size_of_value).sum::<usize>()
}

/// About how many bytes a value takes in memory.
#[inline]
pub(crate) fn size_of_value(value: &Value) -> usize {
    let more = match value {
        Value::Text(text) => text.len(),
        Value::Blob(bytes) => bytes.len(),
        Value::Json(json) => json.as_str().len(),
        Value::Jsonb(json) => json.as_str().len(),
        _ => 0,
    };
    size_of::<Value>() + more
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffer_gives_back_what_it_kept() {
        let before = KEPT.get();
        let mut kept = Kept::default();
        kept.add(100).unwrap();
        kept.add_row(&[Value::Integer(1), Value::Text("four".to_owned())])
            .unwrap();
        let row = size_of::<Vec<Value>>() + 2 * size_of::<Value>() + 4;
        assert_eq!(KEPT.get(), before + 100 + row as u64);
        kept.give_back(60);
        assert_eq!(KEPT.get(), before + 40 + row as u64);
        drop(kept);
        assert_eq!(KEPT.get(), before);
    }
}
