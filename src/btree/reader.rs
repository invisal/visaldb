use std::ops::Bound;

use super::{Cursor, Snapshot, WriteTxn};
use crate::store::{PageStore, Result};

/// Reading from either a snapshot or a transaction.
pub trait Reader: Sync {
    type Store: PageStore;

    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;

    fn scan(
        &self,
        range: (Bound<Vec<u8>>, Bound<Vec<u8>>),
    ) -> impl Future<Output = Result<Cursor<'_, Self::Store>>> + Send;
}

impl<S: PageStore> Reader for Snapshot<'_, S> {
    type Store = S;

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key).await
    }

    async fn scan(&self, range: (Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Result<Cursor<'_, S>> {
        self.scan(range).await
    }
}

impl<S: PageStore> Reader for WriteTxn<'_, S> {
    type Store = S;

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key).await
    }

    async fn scan(&self, range: (Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Result<Cursor<'_, S>> {
        self.scan(range).await
    }
}
