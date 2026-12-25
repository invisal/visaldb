use std::{ops::Bound, time::SystemTime};

use super::{Cursor, Finder, Order, Snapshot, WriteTxn};
use crate::store::{PageStore, Result};

/// The start and the end of a range of keys.
pub type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// Reading from either a snapshot or a transaction.
pub trait Reader: Sync {
    type Store: PageStore;

    /// Returns when this started. It is the current time for all statements in it.
    fn started(&self) -> SystemTime;

    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;

    /// Like `get`, but passes the value to `decode` instead of copying it.
    fn read<T>(
        &self,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> impl Future<Output = Result<Option<T>>> + Send;

    /// Like `read`, but faster if the key is close to the one before it.
    fn read_near<T>(
        &self,
        finder: &mut Finder,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> impl Future<Output = Result<Option<T>>> + Send;

    fn scan(
        &self,
        range: KeyRange,
        order: Order,
    ) -> impl Future<Output = Result<Cursor<'_, Self::Store>>> + Send;

    /// Returns about how many records are in `range`, without reading them all. In a
    /// transaction, this is the number before its own changes, and it does not count
    /// as reading them. So use it only to decide how to do something.
    fn estimate(&self, range: &KeyRange) -> impl Future<Output = Result<u64>> + Send;

    /// Returns about how many bytes of pages the records in `range` take, overflow pages
    /// included, without reading them all. For everything, this is the size of the whole
    /// tree. Like `estimate`, this does not see changes of a transaction.
    fn size(&self, range: &KeyRange) -> impl Future<Output = Result<u64>> + Send;

    /// Returns a key from about this part of the range: 0.5 is the middle. Can return
    /// `None` at the edges. Like `estimate`, this does not see changes of a transaction
    /// and does not count as reading.
    fn sample(
        &self,
        range: &KeyRange,
        part: f64,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;
}

impl<S: PageStore> Reader for Snapshot<'_, S> {
    type Store = S;

    fn started(&self) -> SystemTime {
        self.started()
    }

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

    async fn read_near<T>(
        &self,
        finder: &mut Finder,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> Result<Option<T>> {
        self.read_near(finder, key, decode).await
    }

    async fn scan(&self, range: KeyRange, order: Order) -> Result<Cursor<'_, S>> {
        self.open_cursor(range, order).await
    }

    async fn estimate(&self, range: &KeyRange) -> Result<u64> {
        self.estimate(range).await
    }

    async fn size(&self, range: &KeyRange) -> Result<u64> {
        self.size(range).await
    }

    async fn sample(&self, range: &KeyRange, part: f64) -> Result<Option<Vec<u8>>> {
        self.sample(range, part).await
    }
}

impl<S: PageStore> Reader for WriteTxn<'_, S> {
    type Store = S;

    fn started(&self) -> SystemTime {
        self.started()
    }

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

    async fn read_near<T>(
        &self,
        finder: &mut Finder,
        key: &[u8],
        decode: impl FnOnce(&[u8]) -> Result<T> + Send,
    ) -> Result<Option<T>> {
        self.read_near(finder, key, decode).await
    }

    async fn scan(&self, range: KeyRange, order: Order) -> Result<Cursor<'_, S>> {
        self.open_cursor(range, order).await
    }

    async fn estimate(&self, range: &KeyRange) -> Result<u64> {
        self.estimate(range).await
    }

    async fn size(&self, range: &KeyRange) -> Result<u64> {
        self.size(range).await
    }

    async fn sample(&self, range: &KeyRange, part: f64) -> Result<Option<Vec<u8>>> {
        self.sample(range, part).await
    }
}
