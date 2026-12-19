use std::{
    collections::{HashMap, VecDeque},
    future::poll_fn,
    ops::{Deref, DerefMut},
    sync::{Mutex, MutexGuard, PoisonError},
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use crate::{
    Result,
    btree::{Snapshot, WriteTxn},
    store::{PageStore, Root},
};

/// How long a write transaction can be open, unless set otherwise.
const WRITE_TIME_LIMIT: Duration = Duration::from_secs(60);

/// Gives out transactions, so that writers take turns instead of failing.
///
/// Each branch has one writer at a time, and the others wait in the order they
/// came. Readers never wait, and writers never wait for them.
pub struct Database<S> {
    store: S,
    queues: Queues,
    write_time_limit: Duration,
}

impl<S: PageStore> Database<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            queues: Queues::default(),
            write_time_limit: WRITE_TIME_LIMIT,
        }
    }

    /// Changes how long a transaction from `write` can be open. The default is
    /// one minute.
    pub fn with_write_time_limit(mut self, limit: Duration) -> Self {
        self.write_time_limit = limit;
        self
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Starts reading the latest version of `branch`.
    pub async fn read(&self, branch: &str) -> Result<Snapshot<'_, S>> {
        Snapshot::open(&self.store, branch).await
    }

    /// Waits until no one else writes to `branch`, then starts a transaction from
    /// its latest version. Dropping the future gives up the place in the queue.
    ///
    /// Once the transaction has been open for longer than the time limit, using or
    /// committing it fails with [`Error::TransactionExpired`](crate::Error).
    ///
    /// A task that already has a transaction on this branch must not ask for
    /// another one, because it would wait for itself.
    pub async fn write(&self, branch: &str) -> Result<Writer<'_, S>> {
        let turn = self.queues.join(branch);
        turn.wait().await;
        let deadline = Instant::now() + self.write_time_limit;
        let txn = WriteTxn::begin_tracked(&self.store, branch, deadline).await?;
        Ok(Writer { txn, _turn: turn })
    }

    /// Like `write`, but without a time limit. Use this for work that takes long
    /// or changes a lot, such as loading data or creating an index.
    pub async fn write_exclusive(&self, branch: &str) -> Result<Writer<'_, S>> {
        let turn = self.queues.join(branch);
        turn.wait().await;
        let txn = WriteTxn::begin(&self.store, branch).await?;
        Ok(Writer { txn, _turn: turn })
    }
}

/// The only write transaction on a branch. Committing or dropping it lets the
/// next one start.
pub struct Writer<'a, S> {
    txn: WriteTxn<'a, S>,
    _turn: Turn<'a>,
}

impl<S: PageStore> Writer<'_, S> {
    /// See [`WriteTxn::commit`]. This cannot conflict with other writers of the
    /// same `Database`.
    pub async fn commit(self) -> Result<Root> {
        // `_turn` is dropped only after this, when the commit is visible.
        self.txn.commit().await
    }
}

impl<'a, S> Deref for Writer<'a, S> {
    type Target = WriteTxn<'a, S>;

    fn deref(&self) -> &Self::Target {
        &self.txn
    }
}

impl<S> DerefMut for Writer<'_, S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.txn
    }
}

/// The writers of each branch. The first one in a queue is active, and the
/// others wait. A branch without writers has no queue.
#[derive(Default)]
struct Queues(Mutex<State>);

#[derive(Default)]
struct State {
    next_id: u64,
    queues: HashMap<String, VecDeque<Place>>,
}

struct Place {
    id: u64,
    /// Set once the writer waits.
    waker: Option<Waker>,
}

/// A place in a queue. Dropping it leaves the queue.
struct Turn<'a> {
    queues: &'a Queues,
    branch: String,
    id: u64,
}

impl Queues {
    fn join(&self, branch: &str) -> Turn<'_> {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        let queue = state.queues.entry(branch.to_owned()).or_default();
        queue.push_back(Place { id, waker: None });
        Turn {
            queues: self,
            branch: branch.to_owned(),
            id,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Turn<'_> {
    async fn wait(&self) {
        poll_fn(|context| {
            let mut state = self.queues.lock();
            let queue = state.queues.get_mut(&self.branch);
            let queue = queue.expect("this place is in the queue");
            if queue[0].id == self.id {
                return Poll::Ready(());
            }
            let place = queue.iter_mut().find(|place| place.id == self.id);
            let place = place.expect("this place is in the queue");
            place.waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.queues.lock();
        let Some(queue) = state.queues.get_mut(&self.branch) else {
            return;
        };
        let was_active = queue[0].id == self.id;
        queue.retain(|place| place.id != self.id);
        let next = queue.front_mut().and_then(|place| place.waker.take());
        if queue.is_empty() {
            state.queues.remove(&self.branch);
        }
        // Waking can run other code, which may need the lock.
        drop(state);
        if let Some(waker) = next
            && was_active
        {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::{Pin, pin},
        sync::Arc,
        task::{Context, Wake},
        thread::{self, Thread},
    };

    use super::*;
    use crate::{
        Error,
        store::{MAIN_BRANCH, MemoryStore},
        test_util::run,
    };

    struct Unpark(Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut Context::from_waker(&waker)) {
                Poll::Ready(value) => return value,
                Poll::Pending => thread::park(),
            }
        }
    }

    fn poll<F: Future>(future: &mut Pin<Box<F>>) -> Poll<F::Output> {
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }

    fn database() -> Database<MemoryStore> {
        Database::new(MemoryStore::new())
    }

    #[test]
    fn threads_lose_no_updates() {
        let database = database();
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        block_on(async {
                            let mut txn = database.write(MAIN_BRANCH).await?;
                            let old = txn
                                .get(b"n")
                                .await?
                                .map_or(0, |n| n[0] as u32 * 256 + n[1] as u32);
                            let new = old + 1;
                            txn.put(b"n", &[(new / 256) as u8, new as u8]).await?;
                            txn.commit().await
                        })
                        .unwrap();
                    }
                });
            }
        });
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let expected = [(1_600 / 256) as u8, (1_600 % 256) as u8];
        assert_eq!(run(snapshot.get(b"n")).unwrap().unwrap(), expected);
        assert!(database.queues.lock().queues.is_empty());
    }

    #[test]
    fn writers_take_turns_in_order() {
        let database = database();
        let first = run(database.write(MAIN_BRANCH)).unwrap();
        let mut second = Box::pin(database.write(MAIN_BRANCH));
        let mut third = Box::pin(database.write(MAIN_BRANCH));
        let mut fourth = Box::pin(database.write(MAIN_BRANCH));
        assert!(poll(&mut second).is_pending());
        assert!(poll(&mut third).is_pending());
        assert!(poll(&mut fourth).is_pending());

        // Giving up, both in the middle of the queue and while active.
        drop(third);
        assert!(poll(&mut fourth).is_pending());
        drop(first);
        assert!(poll(&mut fourth).is_pending());
        let Poll::Ready(second) = poll(&mut second) else {
            panic!("the second writer is next");
        };
        assert!(poll(&mut fourth).is_pending());
        drop(second.unwrap());
        assert!(poll(&mut fourth).is_ready());
    }

    #[test]
    fn a_writer_that_gives_up_when_it_is_next_wakes_another() {
        let database = database();
        let first = run(database.write(MAIN_BRANCH)).unwrap();
        let mut second = Box::pin(database.write(MAIN_BRANCH));
        assert!(poll(&mut second).is_pending());
        thread::scope(|scope| {
            let third = scope.spawn(|| block_on(database.write(MAIN_BRANCH)).map(|_| ()));
            while database.queues.lock().queues[MAIN_BRANCH].len() < 3 {
                thread::yield_now();
            }
            // Now it is the turn of the second one, which never looks.
            drop(first);
            drop(second);
            third.join().unwrap().unwrap();
        });
    }

    #[test]
    fn readers_and_other_branches_do_not_wait() {
        let database = database();
        run(database.store().create_branch("dev", MAIN_BRANCH)).unwrap();
        let mut main = run(database.write(MAIN_BRANCH)).unwrap();
        run(main.put(b"a", b"1")).unwrap();
        // `run` panics if a future has to wait.
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let dev = run(database.write("dev")).unwrap();
        run(dev.commit()).unwrap();
        run(main.commit()).unwrap();
        assert_eq!(run(snapshot.get(b"a")).unwrap(), None);
    }

    #[test]
    fn write_transactions_expire() {
        let limit = Duration::from_millis(200);
        let database = database().with_write_time_limit(limit);
        let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
        for i in 0..1_000u32 {
            run(txn.put(&i.to_be_bytes(), b"")).unwrap();
        }
        let mut cursor = run(txn.scan(..)).unwrap();
        assert!(run(cursor.next()).unwrap().is_some());
        thread::sleep(limit);

        // The cursor notices it when it needs another page.
        let error = loop {
            match run(cursor.next()) {
                Ok(entry) => assert!(entry.is_some()),
                Err(error) => break error,
            }
        };
        assert!(matches!(error, Error::TransactionExpired));
        drop(cursor);
        let expired = |result| matches!(result, Err(Error::TransactionExpired));
        assert!(expired(run(txn.get(b"a")).map(|_| ())));
        assert!(expired(run(txn.scan(..)).map(|_| ())));
        assert!(expired(run(txn.put(b"a", b""))));
        assert!(expired(run(txn.insert(b"a", b"")).map(|_| ())));
        assert!(expired(run(txn.delete(b"a")).map(|_| ())));
        assert!(expired(run(txn.commit()).map(|_| ())));

        // Nothing was saved, and the next one can start.
        let mut txn = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        assert_eq!(run(txn.get(&0u32.to_be_bytes())).unwrap(), None);
        thread::sleep(limit);
        run(txn.put(b"a", b"")).unwrap();
        run(txn.commit()).unwrap();
    }

    #[test]
    fn transactions_remember_reads_and_writes() {
        let database = database();
        let mut txn = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        for i in 0..100u8 {
            run(txn.put(&[2, i], b"")).unwrap();
        }
        run(txn.commit()).unwrap();

        let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
        run(txn.get(&[1])).unwrap();
        run(txn.put(&[3], b"")).unwrap();
        assert!(run(txn.insert(&[4], b"")).unwrap());
        assert!(!run(txn.insert(&[2, 0], b"")).unwrap());
        assert!(!run(txn.delete(&[5])).unwrap());
        assert!(run(txn.delete(&[2, 1])).unwrap());
        assert_eq!(txn.tracker().written().unwrap(), [&[3][..], &[4], &[2, 1]]);
        for key in [&[1][..], &[4], &[2, 0], &[5], &[2, 1]] {
            assert!(txn.tracker().has_read(key), "{key:?}");
        }
        // Replacing a value does not depend on the old one.
        for key in [&[3][..], &[0], &[1, 0], &[2, 2]] {
            assert!(!txn.tracker().has_read(key), "{key:?}");
        }

        // A cursor that stops early read nothing after its last record.
        let mut cursor = run(txn.scan(vec![2, 10]..vec![2, 50])).unwrap();
        for _ in 0..3 {
            run(cursor.next()).unwrap().unwrap();
        }
        drop(cursor);
        for (key, expected) in [(9, false), (10, true), (12, true), (13, false)] {
            assert_eq!(txn.tracker().has_read(&[2, key]), expected, "{key}");
        }
        // One that reaches the end read the whole range, also where it is empty.
        let mut cursor = run(txn.scan(vec![2, 98]..vec![2, 200])).unwrap();
        while run(cursor.next()).unwrap().is_some() {}
        drop(cursor);
        for (key, expected) in [(97, false), (98, true), (199, true), (200, false)] {
            assert_eq!(txn.tracker().has_read(&[2, key]), expected, "{key}");
        }
        // One that is never dropped cannot report, so it counts as everything.
        std::mem::forget(run(txn.scan(..)).unwrap());
        assert!(txn.tracker().has_read(&[0]));
    }

    #[test]
    fn missing_branch_leaves_no_queue() {
        let database = database();
        let result = run(database.write("missing"));
        assert!(matches!(result, Err(Error::BranchNotFound(_))));
        assert!(database.queues.lock().queues.is_empty());
    }
}
