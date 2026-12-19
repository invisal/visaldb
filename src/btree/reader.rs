use std::ops::Bound;

use super::{Cursor, Snapshot, WriteTxn};
use crate::store::{PageStore, Result};

/// The start and the end of a range of keys.
pub type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// Reading from either a snapshot or a transaction.
pub trait Reader: Sync {
    type Store: PageStore;

    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;

    /// Like `get`, but passes the value to `decode` instead of copying it.
    fn read<T>(
        &self,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> impl Future<Output = Result<Option<T>>> + Send;

    fn scan(&self, range: KeyRange)
    -> impl Future<Output = Result<Cursor<'_, Self::Store>>> + Send;
}

impl<S: PageStore> Reader for Snapshot<'_, S> {
    type Store = S;

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key).await
    }

    async fn read<T>(
        &self,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> Result<Option<T>> {
        self.read(key, decode).await
    }

    async fn scan(&self, range: KeyRange) -> Result<Cursor<'_, S>> {
        self.scan(range).await
    }
}

impl<S: PageStore> Reader for WriteTxn<'_, S> {
    type Store = S;

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get(key).await
    }

    async fn read<T>(
        &self,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> Result<Option<T>> {
        self.read(key, decode).await
    }

    async fn scan(&self, range: KeyRange) -> Result<Cursor<'_, S>> {
        self.scan(range).await
    }
}
