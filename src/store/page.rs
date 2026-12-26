use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub const PAGE_SIZE: usize = 4096;

/// Logical page ID. It says nothing about where the page is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(pub u64);

/// An immutable page. Cloning it is cheap because clones share the same bytes.
#[derive(Clone)]
pub struct Page(Arc<Inner>);

struct Inner {
    /// On its own, as allocators have a size of exactly this. With what is below, it would take
    /// the next larger one, which can be 5 KB.
    bytes: Box<[u8; PAGE_SIZE]>,
    /// The ID that this page was found to be valid for, or `NOT_CHECKED`.
    valid_for: AtomicU64,
}

const NOT_CHECKED: u64 = u64::MAX;

impl Page {
    pub fn new(bytes: &[u8; PAGE_SIZE]) -> Self {
        Self(Arc::new(Inner {
            bytes: Box::new(*bytes),
            valid_for: AtomicU64::new(NOT_CHECKED),
        }))
    }

    pub fn bytes(&self) -> &[u8; PAGE_SIZE] {
        &self.0.bytes
    }

    /// Returns whether this page was marked as valid for `id`, so that a page in
    /// memory does not have to be checked every time it is used.
    pub(crate) fn is_valid_for(&self, id: PageId) -> bool {
        id.0 != NOT_CHECKED && self.0.valid_for.load(Ordering::Relaxed) == id.0
    }

    pub(crate) fn mark_valid_for(&self, id: PageId) {
        self.0.valid_for.store(id.0, Ordering::Relaxed);
    }
}

impl PartialEq for Page {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}

impl Eq for Page {}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Page(..)")
    }
}
