//! Which server has the databases of a storage, so that one request asks for all of them.
//!
//! Each server creates one object when it starts, with a random name, and deletes those of the
//! others. So while its own is there, no server has started since. This only saves requests: that
//! two servers never write the same database is up to the segments of each database.

use std::{
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use visaldb::store::{Moment, ObjectStore};

/// Where the objects are. A database name has no dot, so this is never where a database is.
pub const KEYS: &str = ".owner/";

pub struct Owner<O> {
    objects: O,
    /// Of this server. Never used again, so once it is gone, it stays gone.
    key: String,
    /// When the last request was sent that found it.
    seen: Mutex<Moment>,
    is_replaced: AtomicBool,
    /// One request at a time. Nobody waits for it.
    asking: tokio::sync::Mutex<()>,
}

impl<O: ObjectStore> Owner<O> {
    /// Tells the others that this server takes the databases. Has to be before it opens any: the
    /// others look at each of theirs from then on, and find out when it is opened.
    pub async fn claim(objects: O) -> visaldb::Result<Self> {
        let key = format!("{:016x}", rand::random::<u64>());
        let sent = Moment::now();
        // If it exists, it is ours, from a try whose answer was lost.
        objects.put_new(&key, Vec::new()).await?;
        let mut others = objects.list("", None).await?;
        others.retain(|other| *other != key);
        if !others.is_empty() {
            objects.delete(&others).await?;
        }
        Ok(Self {
            objects,
            key,
            seen: Mutex::new(sent),
            is_replaced: AtomicBool::new(false),
            asking: tokio::sync::Mutex::default(),
        })
    }

    /// Whether no other server has started, as of `every` ago or a little longer. If not, or if
    /// nobody knows, each database has to be looked at. Never waits for another caller, as that
    /// one may wait for a storage that does not answer.
    pub async fn is_newest(&self, every: Duration) -> bool {
        if self.was_seen(every) {
            return true;
        }
        if self.is_replaced.load(Ordering::SeqCst) {
            return false;
        }
        let late = every + every / 2;
        let Ok(_asking) = self.asking.try_lock() else {
            return self.was_seen(late);
        };
        // The one before may just have asked.
        if self.was_seen(every) {
            return true;
        }
        let sent = Moment::now();
        match self.objects.get_range(&self.key, 0, 0).await {
            Ok(Some(_)) => {
                *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = sent;
                true
            }
            Ok(None) => {
                self.is_replaced.store(true, Ordering::SeqCst);
                false
            }
            // Each database reports this itself, if it goes on.
            Err(_) => self.was_seen(late),
        }
    }

    fn was_seen(&self, within: Duration) -> bool {
        let seen = *self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        !self.is_replaced.load(Ordering::SeqCst) && seen.elapsed() < within
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc, thread};

    use visaldb::{
        Error, Result,
        store::{MemoryObjects, Put},
    };

    use super::*;
    use crate::block_on;

    /// One storage for several servers, which counts the questions and can stop answering.
    #[derive(Clone, Default)]
    struct Shared(Arc<(MemoryObjects, Mutex<u32>, AtomicBool)>);

    impl ObjectStore for Shared {
        async fn put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
            self.0.0.put_new(key, bytes).await
        }

        async fn put_file(&self, key: &str, path: &Path, length: u64) -> Result<Put> {
            self.0.0.put_file(key, path, length).await
        }

        async fn get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
            *self.0.1.lock().unwrap() += 1;
            if self.0.2.load(Ordering::SeqCst) {
                return Err(Error::CorruptObject("no answer"));
            }
            self.0.0.get_range(key, start, length).await
        }

        async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
            self.0.0.list(prefix, after).await
        }

        async fn list_sizes(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
            self.0.0.list_sizes(prefix).await
        }

        async fn delete(&self, keys: &[String]) -> Result<()> {
            self.0.0.delete(keys).await
        }
    }

    impl Shared {
        fn claim(&self) -> Owner<Self> {
            block_on(Owner::claim(self.clone())).unwrap()
        }

        fn asked(&self) -> u32 {
            *self.0.1.lock().unwrap()
        }
    }

    const NOW: Duration = Duration::ZERO;
    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn a_server_finds_out_that_another_has_started() {
        let objects = Shared::default();
        let first = objects.claim();
        assert!(block_on(first.is_newest(NOW)));
        let second = objects.claim();
        assert!(!block_on(first.is_newest(NOW)));
        // For good, also when the others are gone, and without asking again.
        let third = objects.claim();
        drop(second);
        let asked = objects.asked();
        assert!(!block_on(first.is_newest(NOW)) && !block_on(first.is_newest(LONG)));
        assert_eq!(objects.asked(), asked);
        assert!(block_on(third.is_newest(NOW)));
        // Only that of the newest is left.
        assert_eq!(block_on(objects.list("", None)).unwrap(), [third.key]);
    }

    #[test]
    fn one_request_is_enough_for_all_databases() {
        let objects = Shared::default();
        let owner = objects.claim();
        let every = Duration::from_millis(50);
        thread::sleep(every);
        for _ in 0..100 {
            // As long as it was seen just now, nobody asks.
            assert!(block_on(owner.is_newest(LONG)));
        }
        assert_eq!(objects.asked(), 0);
        assert!(block_on(owner.is_newest(every)));
        assert_eq!(objects.asked(), 1);
        assert!(block_on(owner.is_newest(LONG)));
        assert_eq!(objects.asked(), 1);
    }

    #[test]
    fn without_an_answer_nobody_is_sure() {
        let objects = Shared::default();
        let owner = objects.claim();
        objects.0.2.store(true, Ordering::SeqCst);
        assert!(!block_on(owner.is_newest(NOW)));
        // Not the same as being replaced.
        objects.0.2.store(false, Ordering::SeqCst);
        assert!(block_on(owner.is_newest(NOW)));
        // While another one asks, it is not waited for.
        let _asking = owner.asking.try_lock().unwrap();
        assert!(!block_on(owner.is_newest(NOW)));
        assert!(block_on(owner.is_newest(LONG)));
    }
}
