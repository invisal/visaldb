use std::{fmt, sync::Arc};

pub const PAGE_SIZE: usize = 4096;

/// Logical page ID. It says nothing about where the page is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(pub u64);

/// An immutable page. Cloning it is cheap because clones share the same bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Page(Arc<[u8; PAGE_SIZE]>);

impl Page {
    pub fn new(bytes: Box<[u8; PAGE_SIZE]>) -> Self {
        Self(Arc::from(bytes))
    }

    pub fn bytes(&self) -> &[u8; PAGE_SIZE] {
        &self.0
    }
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Page(..)")
    }
}
