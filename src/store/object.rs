//! What a store in S3 needs from S3: objects that are created once and never changed.
//!
//! The trait is small, so that tests can replace S3 with [`MemoryObjects`], and so that the
//! client for the real S3 can live outside this crate, with its dependencies.

use std::{
    collections::BTreeMap,
    fs::File,
    future::Future,
    io::{self, Read as _},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::Result;

/// What happened to [`ObjectStore::put_new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Put {
    Created,
    /// An object with this key was there already, and was not changed. This can be one that an
    /// earlier try of the same request created, when only its answer was lost: S3 clients try
    /// again by themselves. So compare the bytes before deciding that another writer took over.
    Exists,
}

/// Keys are text such as `segment/00000000000000000042`, and objects are bytes.
///
/// An error from `put_new` or `delete` does not say that nothing happened: the request may
/// have arrived, and only the answer was lost. Read the object to find out.
pub trait ObjectStore: Send + Sync {
    /// Creates the object, but only if there is none with this key (`If-None-Match: *`).
    fn put_new(&self, key: &str, bytes: Vec<u8>) -> impl Future<Output = Result<Put>> + Send;

    /// Like `put_new`, with the first `length` bytes of a file, which nobody writes to any more.
    /// What comes after them can be cut off, and the object can be the same file, so that it
    /// is not written to the disk again.
    fn put_file(
        &self,
        key: &str,
        path: &Path,
        length: u64,
    ) -> impl Future<Output = Result<Put>> + Send {
        async move { self.put_new(key, read_start(path, length)?).await }
    }

    /// Returns up to `length` bytes from `start` on, fewer at the end of the object, and none
    /// if `start` is at or after its end. Returns `None` if there is no such object.
    fn get_range(
        &self,
        key: &str,
        start: u64,
        length: u64,
    ) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send;

    /// Like `get_range`, for the whole object.
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<Vec<u8>>>> + Send {
        self.get_range(key, 0, u64::MAX)
    }

    /// Returns the keys that start with `prefix` and come after `after`, in byte order.
    fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// The keys that start with `prefix`, in byte order, and how many bytes each object has.
    fn list_sizes(&self, prefix: &str) -> impl Future<Output = Result<Vec<(String, u64)>>> + Send;

    /// Deletes the objects. Keys that do not exist are no error.
    fn delete(&self, keys: &[String]) -> impl Future<Output = Result<()>> + Send;
}

pub(super) fn read_start(path: &Path, length: u64) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; usize::try_from(length).map_err(io::Error::other)?];
    File::open(path)?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// How many requests of each kind were made, which is what S3 charges for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    pub puts: u64,
    pub gets: u64,
    pub lists: u64,
    /// Number of keys deleted, also those that did not exist.
    pub deletes: u64,
}

/// Keeps the objects in memory, for tests. Clones share the same objects.
#[derive(Clone, Default)]
pub struct MemoryObjects(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    objects: BTreeMap<String, Arc<Vec<u8>>>,
    requests: Requests,
}

impl MemoryObjects {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn requests(&self) -> Requests {
        self.state().requests
    }

    /// The keys of all objects, in order.
    pub fn keys(&self) -> Vec<String> {
        self.state().objects.keys().cloned().collect()
    }

    /// Other objects, with what these have now.
    #[cfg(test)]
    pub fn copy(&self) -> Self {
        let objects = self.state().objects.clone();
        let requests = Requests::default();
        Self(Arc::new(Mutex::new(State { objects, requests })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ObjectStore for MemoryObjects {
    async fn put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
        let mut state = self.state();
        state.requests.puts += 1;
        if state.objects.contains_key(key) {
            return Ok(Put::Exists);
        }
        state.objects.insert(key.to_owned(), Arc::new(bytes));
        Ok(Put::Created)
    }

    async fn get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        let mut state = self.state();
        state.requests.gets += 1;
        let Some(object) = state.objects.get(key) else {
            return Ok(None);
        };
        let start = usize::try_from(start)
            .unwrap_or(usize::MAX)
            .min(object.len());
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        let end = start.saturating_add(length).min(object.len());
        Ok(Some(object[start..end].to_vec()))
    }

    async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        let mut state = self.state();
        state.requests.lists += 1;
        let keys = state.objects.range(prefix.to_owned()..);
        Ok(keys
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(prefix))
            .filter(|key| after.is_none_or(|after| key.as_str() > after))
            .cloned()
            .collect())
    }

    async fn list_sizes(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        let mut state = self.state();
        state.requests.lists += 1;
        let objects = state.objects.range(prefix.to_owned()..);
        Ok(objects
            .take_while(|(key, _)| key.starts_with(prefix))
            .map(|(key, bytes)| (key.clone(), bytes.len() as u64))
            .collect())
    }

    async fn delete(&self, keys: &[String]) -> Result<()> {
        let mut state = self.state();
        state.requests.deletes += keys.len() as u64;
        for key in keys {
            state.objects.remove(key);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::run;

    #[test]
    fn creates_once() {
        let objects = MemoryObjects::new();
        let first = run(objects.put_new("a", vec![1, 2, 3])).unwrap();
        let second = run(objects.put_new("a", vec![9])).unwrap();
        assert_eq!((first, second), (Put::Created, Put::Exists));
        assert_eq!(run(objects.get("a")).unwrap(), Some(vec![1, 2, 3]));
    }

    #[test]
    fn reads_ranges_like_s3() {
        let objects = MemoryObjects::new();
        run(objects.put_new("a", (0..10).collect())).unwrap();
        let range = |start, length| run(objects.get_range("a", start, length)).unwrap();
        assert_eq!(range(2, 3), Some(vec![2, 3, 4]));
        assert_eq!(range(8, 5), Some(vec![8, 9]));
        assert_eq!(range(10, 1), Some(vec![]));
        assert_eq!(range(u64::MAX, u64::MAX), Some(vec![]));
        assert_eq!(run(objects.get("missing")).unwrap(), None);
    }

    #[test]
    fn lists_in_order_after_a_key() {
        let objects = MemoryObjects::new();
        for key in ["s/3", "s/1", "t/1", "s/2", "r/9"] {
            run(objects.put_new(key, Vec::new())).unwrap();
        }
        assert_eq!(
            run(objects.list("s/", None)).unwrap(),
            ["s/1", "s/2", "s/3"]
        );
        assert_eq!(
            run(objects.list("s/", Some("s/1"))).unwrap(),
            ["s/2", "s/3"]
        );
        assert!(run(objects.list("x/", None)).unwrap().is_empty());
    }

    #[test]
    fn counts_requests() {
        let objects = MemoryObjects::new();
        run(objects.put_new("a", Vec::new())).unwrap();
        run(objects.get("a")).unwrap();
        run(objects.list("", None)).unwrap();
        run(objects.delete(&["a".to_owned(), "missing".to_owned()])).unwrap();
        let expected = Requests {
            puts: 1,
            gets: 1,
            lists: 1,
            deletes: 2,
        };
        assert_eq!(objects.requests(), expected);
        assert!(objects.keys().is_empty());
    }
}
