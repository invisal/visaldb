use std::{
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    Error, Result,
    branches::{Branches, Offer, Registration, Turn},
    btree::{Keys, Snapshot, Tracked, WriteTxn, collect_and_count_live},
    held::{Held, Holding},
    interrupt,
    numbers::Numbers,
    relational::catalog::check_format,
    store::{PageStore, Restore, RestoreTo, Root, Written},
    waiting::Waiting,
};

/// How long a write transaction can be open, unless set otherwise.
const WRITE_TIME_LIMIT: Duration = Duration::from_secs(60);

/// How often `transaction` tries before it makes everyone else wait.
const SHARED_ATTEMPTS: usize = 3;

/// Least number of new pages before the next GC (1 MB), so that it does not run all
/// the time in a small database.
const MIN_GC_PAGES: u64 = 256;

/// `Database::gc_above` before the first commit: how many pages the store has is not known yet.
const GC_ABOVE_UNKNOWN: u64 = u64::MAX;

/// A transaction with larger changes than this is saved alone. They would have to be copied,
/// and others would wait longer.
const MAX_OFFER_BYTES: usize = 1 << 20;

/// Gives out transactions, and makes those that run at the same time work
/// together.
///
/// Transactions are serializable: the result is always the same as if they had
/// run one after another, in the order they committed. Readers never wait, and
/// nobody waits for them.
///
/// It also frees pages that are no longer needed, from time to time after a commit.
///
/// This only works if all changes to the store are made through one `Database`.
/// Others are safe, but transactions that are open meanwhile get a conflict.
pub struct Database<S> {
    store: S,
    branches: Branches,
    numbers: Numbers,
    /// The messages of queues that open transactions have taken.
    pub(crate) held: Held,
    /// Who waits for a message of a queue.
    pub(crate) waiting: Waiting,
    write_time_limit: Duration,
    /// Collect garbage once more pages than this are in use, or [`GC_ABOVE_UNKNOWN`].
    gc_above: AtomicU64,
    gc_running: AtomicBool,
    /// For the tables that are time series, see `crate::relational::blocks`.
    pub(crate) sealing: Sealing,
}

/// When the recent rows of a time series are moved into blocks, and how many at once.
pub(crate) struct Sealing {
    /// A seal takes this many rows, once a table has them.
    pub rows: usize,
    /// How many rows a block has.
    pub block_rows: usize,
    /// Only one at a time. A second one would do the same work, and then get a conflict.
    pub running: AtomicBool,
}

impl<S: PageStore> Database<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            branches: Branches::default(),
            numbers: Numbers::default(),
            held: Held::default(),
            waiting: Waiting::default(),
            write_time_limit: WRITE_TIME_LIMIT,
            gc_above: AtomicU64::new(GC_ABOVE_UNKNOWN),
            gc_running: AtomicBool::new(false),
            sealing: Sealing {
                rows: crate::relational::blocks::SEAL_ROWS,
                block_rows: crate::relational::blocks::BLOCK_ROWS,
                running: AtomicBool::new(false),
            },
        }
    }

    /// Changes after how many recent rows a time series is sealed, and how many rows a block
    /// has. The defaults are 128,000 and 2,000. Smaller numbers are for tests.
    pub fn with_seal_size(mut self, rows: usize, block_rows: usize) -> Self {
        self.sealing.rows = rows.max(1);
        self.sealing.block_rows = block_rows.max(1);
        self
    }

    /// Changes how long a transaction from `write` can be open. The default is
    /// one minute.
    pub fn with_write_time_limit(mut self, limit: Duration) -> Self {
        self.write_time_limit = limit;
        self
    }

    /// Must be called when a branch with this name is created or deleted, so that it does
    /// not go on with the row numbers of the one before.
    pub(crate) fn forget_numbers_of(&self, branch: &str) {
        self.numbers.forget(branch);
    }

    /// Does what opening the store again would do to the row numbers.
    #[cfg(test)]
    pub(crate) fn forget_numbers(&mut self) {
        self.numbers = Numbers::default();
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Goes back to an earlier state of a branch. See [`PageStore::restore`].
    pub async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        let changed = matches!(restore.to, RestoreTo::Same { .. }).then_some(restore.from);
        let turn = changed.map(|branch| self.branches.join(branch));
        if let Some(turn) = &turn {
            // So that nobody commits meanwhile. We do not say which keys change, so open
            // transactions get a conflict.
            turn.wait().await;
        }
        self.store.restore(restore).await
    }

    /// Starts reading the latest version of `branch`. Like the others that start something,
    /// this fails with [`Error::NewerFormat`] if a newer version of this program is needed.
    pub async fn read(&self, branch: &str) -> Result<Snapshot<'_, S>> {
        let snapshot = Snapshot::open(&self.store, branch).await?;
        check_format(&snapshot, false).await?;
        Ok(snapshot)
    }

    /// Starts a transaction from the latest version of `branch`. Any number of
    /// them can be open at the same time.
    ///
    /// It remembers what it reads. If someone else changes any of that before it
    /// commits, committing fails with [`Error::Conflict`], and the whole
    /// transaction must be run again. This is also how it notices changes to a
    /// table, so it must look up the definition of each table it uses itself.
    ///
    /// Once it has been open for longer than the time limit, everything fails
    /// with [`Error::TransactionExpired`].
    pub async fn write(&self, branch: &str) -> Result<Writer<'_, S>> {
        let deadline = Instant::now() + self.write_time_limit;
        // First this, so that no commit is missed in between.
        let registration = self.branches.open(branch, deadline);
        let mut txn = WriteTxn::begin_tracked(&self.store, branch, deadline).await?;
        check_format(&txn, true).await?;
        txn.share_numbers(&self.numbers);
        txn.share_held(Holding::new(
            &self.held,
            &self.branches,
            &self.waiting,
            branch,
        ));
        Ok(Writer {
            database: self,
            branch: branch.to_owned(),
            txn,
            access: Access::Shared(registration),
        })
    }

    /// Waits for its turn, then starts a transaction that never conflicts and has
    /// no time limit. Until it ends, nobody else can commit to the branch, and
    /// those who began before it get a conflict if it changed anything.
    ///
    /// Use this for work that takes long or changes a lot, such as loading data or
    /// creating an index. Dropping the future gives up the place in the queue.
    ///
    /// Committing another transaction on this branch before this one ends would
    /// wait forever if the same task does both.
    pub async fn write_exclusive(&self, branch: &str) -> Result<Writer<'_, S>> {
        self.begin_exclusive(branch, None).await
    }

    /// Runs `work` in a transaction and commits it. If that is a conflict, this
    /// runs `work` again in a new transaction. After a few conflicts it makes
    /// others wait with their commits, so that it always finishes.
    ///
    /// `work` can run several times, so it should do nothing that cannot be
    /// repeated, such as sending an email. If it returns an error, the changes are
    /// discarded and the error is returned. The time limit of `write` applies to
    /// each attempt.
    ///
    /// `work` must not start another transaction that writes to this branch.
    pub async fn transaction<T>(
        &self,
        branch: &str,
        mut work: impl AsyncFnMut(&mut Writer<'_, S>) -> Result<T>,
    ) -> Result<T> {
        let mut attempt = 0;
        loop {
            let mut txn = self.begin_attempt(branch, attempt).await?;
            let result = work(&mut txn).await?;
            match txn.commit().await {
                Ok(_) => return Ok(result),
                Err(error) => self.check_retry(error, &mut attempt)?,
            }
        }
    }

    /// Starts a transaction that is tried again after a conflict. `attempt` starts at
    /// 0, and `check_retry` increases it.
    ///
    /// This is what `transaction` does. Use it directly where the future must be
    /// `Send`, which the compiler cannot prove for one with an async closure.
    pub(crate) async fn begin_attempt(
        &self,
        branch: &str,
        attempt: usize,
    ) -> Result<Writer<'_, S>> {
        if attempt < SHARED_ATTEMPTS {
            return self.write(branch).await;
        }
        let limit = Some(self.write_time_limit);
        self.begin_exclusive(branch, limit).await
    }

    /// Returns the error from a commit if trying again does not help.
    pub(crate) fn check_retry(&self, error: Error, attempt: &mut usize) -> Result<()> {
        if !matches!(error, Error::Conflict { .. }) || *attempt >= SHARED_ATTEMPTS {
            return Err(error);
        }
        *attempt += 1;
        Ok(())
    }

    /// With a time limit, the transaction is also tracked, so that others only get
    /// a conflict if they read what it changed.
    async fn begin_exclusive(
        &self,
        branch: &str,
        time_limit: Option<Duration>,
    ) -> Result<Writer<'_, S>> {
        let turn = self.branches.join(branch);
        turn.wait().await;
        // It begins with all commits before it, or it would conflict with one that is
        // written and not safe yet.
        self.store.sync_commit(Written::ALL).await?;
        let mut txn = match time_limit {
            Some(limit) => {
                let deadline = Instant::now() + limit;
                WriteTxn::begin_tracked(&self.store, branch, deadline).await?
            }
            None => WriteTxn::begin(&self.store, branch).await?,
        };
        check_format(&txn, true).await?;
        txn.share_numbers(&self.numbers);
        txn.share_held(Holding::new(
            &self.held,
            &self.branches,
            &self.waiting,
            branch,
        ));
        Ok(Writer {
            database: self,
            branch: branch.to_owned(),
            txn,
            access: Access::Exclusive(turn),
        })
    }

    /// Collects garbage if a quarter more pages are in use than there was live data
    /// after the last GC. This way the cost is small compared to the writes since
    /// then, and the store stays at most about a quarter larger than it must be.
    ///
    /// How many pages were live is not remembered when the store is closed. So after it was
    /// opened, the pages that are in use at the first commit count as live: a GC reads every
    /// tree, and the first commit to a large store must not wait for that. What was garbage
    /// then, such as pages that opening found again, stays until the store has grown by a
    /// quarter.
    async fn collect_garbage_if_needed(&self) -> Result<()> {
        let used = self.store.used_pages().await?;
        let mut above = self.gc_above.load(Ordering::Relaxed);
        if above == GC_ABOVE_UNKNOWN {
            above = used + (used / 4).max(MIN_GC_PAGES);
            self.gc_above.store(above, Ordering::Relaxed);
        }
        if used <= above || self.gc_running.swap(true, Ordering::Acquire) {
            return Ok(());
        }
        let _running = ResetOnDrop(&self.gc_running);
        let result = collect_and_count_live(&self.store).await;
        // If it failed, do not try again after every commit.
        let live = *result.as_ref().unwrap_or(&used);
        let next = live + (live / 4).max(MIN_GC_PAGES);
        self.gc_above.store(next, Ordering::Relaxed);
        result.map(|_| ())
    }
}

/// Sets a flag back to false, also if the future that holds this is dropped.
pub(crate) struct ResetOnDrop<'a>(pub &'a AtomicBool);

impl Drop for ResetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A write transaction. Dropping it discards the changes.
pub struct Writer<'a, S> {
    database: &'a Database<S>,
    branch: String,
    txn: WriteTxn<'a, S>,
    access: Access<'a>,
}

enum Access<'a> {
    /// Keeps the commits in memory that this one may conflict with.
    Shared(#[expect(dead_code, reason = "only dropped")] Registration<'a>),
    Exclusive(Turn<'a>),
}

impl<S: PageStore> Writer<'_, S> {
    /// Saves the changes in one atomic step.
    ///
    /// A transaction that changed nothing never fails with a conflict, because
    /// everything it read is from one version.
    ///
    /// Transactions that commit at the same time are saved together, and then get the same
    /// version. If the future is dropped, the changes may be saved or not.
    ///
    /// An [`Interrupt`](crate::interrupt::Interrupt) does not stop this once it has begun.
    pub async fn commit(self) -> Result<Root> {
        interrupt::shield(self.commit_now()).await
    }

    async fn commit_now(mut self) -> Result<Root> {
        let database = self.database;
        // Others leave the messages that this one took until its commit is among those that
        // they know, or until it has failed.
        let holding = self.txn.take_holding();
        let messages = self.txn.take_added_messages();
        let branch = match messages.is_empty() {
            true => String::new(),
            false => self.branch.clone(),
        };
        let result = self.save().await;
        // Also if nobody knows whether it is saved: who is woken for nothing takes nothing.
        if matches!(result, Ok(_) | Err(Error::CommitUnknown)) {
            for (table, count) in messages {
                database.waiting.wake(&branch, table, count);
            }
        }
        drop(holding);
        let root = result?;
        // The changes are saved, so an error here must not look like a failed
        // commit. A damaged page also fails when someone reads it.
        let _ = database.collect_garbage_if_needed().await;
        Ok(root)
    }

    /// Only one transaction at a time is written, and all that get ready meanwhile have to
    /// wait, and the first of them writes all of them together. It then lets the next one
    /// write, and waits until the disk has its own: so the processor works for the next
    /// commit while the disk works for this one.
    async fn save(mut self) -> Result<Root> {
        let tracked = self.txn.finish_tracking()?.map(Arc::new);
        if !self.txn.is_changed() {
            return Ok(self.txn.base());
        }
        let mut own_turn;
        let turn = match &self.access {
            Access::Exclusive(turn) => turn,
            Access::Shared(_) => {
                own_turn = self.database.branches.join(&self.branch);
                if !own_turn.is_first()
                    && let Some(tracked) = &tracked
                    && let Some(writes) = &tracked.writes
                    && let Some(changes) = self.txn.changes(writes, MAX_OFFER_BYTES).await?
                {
                    own_turn.offer(Offer::new(self.txn.base(), tracked.clone(), changes));
                }
                if let Some(result) = own_turn.wait().await {
                    return result;
                }
                &own_turn
            }
        };

        // With the commits that are written and not safe yet: this one is written after them.
        let latest = self.database.store.newest_root(&self.branch).await?;
        let version = *latest;
        check_conflict(turn, tracked.as_deref(), self.txn.base(), version, &[])?;
        let writes = tracked.and_then(|tracked| tracked.writes.clone());
        let mut txn = self.txn;
        if let Some(writes) = &writes
            && version != txn.base()
        {
            txn = txn.rebase(latest, writes).await?;
        }

        // What a transaction without tracking changed is not known, so others cannot be
        // checked against it.
        let mut written = writes.map(|writes| vec![writes]);
        let mut saved = Vec::new();
        let offers = match written {
            Some(_) => turn.offers(),
            None => Vec::new(),
        };
        for offer in offers {
            let (Some(written), Some(writes)) = (&mut written, &offer.tracked.writes) else {
                break;
            };
            let check = check_conflict(turn, Some(&offer.tracked), offer.base, version, written);
            if let Err(conflict) = check {
                turn.finish([(offer, Err(conflict))]);
                continue;
            }
            for change in &offer.changes {
                if let Err(error) = txn.apply(change).await {
                    // Only some of its changes are in `txn` now, so that is useless.
                    turn.finish([(offer, Err(error))]);
                    return Err(Error::Conflict {
                        expected: version.version,
                        actual: version.version,
                    });
                }
            }
            written.push(writes.clone());
            saved.push(offer);
        }

        let before = txn.base();
        let mut saving = Saving {
            turn,
            offers: saved,
        };
        let (after, unsynced) = match txn.commit_unsynced().await {
            Ok(written) => written,
            // The store does not know whether it saved them, so they must not try again.
            // Dropping `saving` tells them.
            Err(Error::CommitUnknown) => return Err(Error::CommitUnknown),
            // Certainly not saved: the others are still in the queue, and try it themselves.
            Err(error) => {
                saving.offers.clear();
                return Err(error);
            }
        };
        // Nothing waits between the write and these, so the next one always knows this commit.
        turn.committed(before, after, written);
        turn.pass_on(&saving.offers);
        self.database.store.sync_commit(unsynced).await?;
        // After the store has it, so that whoever begins from now on reads a root with it.
        turn.settled(after);
        let saved = std::mem::take(&mut saving.offers);
        turn.finish(saved.into_iter().map(|offer| (offer, Ok(after))));
        Ok(after)
    }
}

/// Others whose changes are being saved. If this is dropped before the result is known, for
/// example because a connection broke or the disk failed, the changes may be saved or not. So
/// the others must not try again, as that could make their changes twice.
struct Saving<'t, 'a> {
    turn: &'t Turn<'a>,
    offers: Vec<Arc<Offer>>,
}

impl Drop for Saving<'_, '_> {
    fn drop(&mut self) {
        let offers = std::mem::take(&mut self.offers).into_iter();
        let results = offers.map(|offer| (offer, Err(Error::CommitUnknown)));
        self.turn.finish(results);
    }
}

/// Fails if the transaction read something that was changed since `base`: by commits up to
/// `latest`, or by those that will be saved together with it.
fn check_conflict(
    turn: &Turn<'_>,
    tracked: Option<&Tracked>,
    base: Root,
    latest: Root,
    others: &[Arc<Keys>],
) -> Result<()> {
    let is_known = |tracked: &Tracked| {
        let has_read =
            |changes: &[Arc<Keys>]| changes.iter().any(|keys| tracked.has_read_any(keys));
        let commits = match base == latest {
            true => Some(Vec::new()),
            // Its changes must be made again, so they must be known too.
            false => turn
                .changes(base, latest)
                .filter(|_| tracked.writes.is_some()),
        };
        commits.is_some_and(|commits| !has_read(&commits) && !has_read(others))
    };
    match tracked {
        None if base == latest => Ok(()),
        Some(tracked) if is_known(tracked) => Ok(()),
        _ => Err(Error::Conflict {
            expected: base.version,
            actual: latest.version,
        }),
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

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashSet},
        future::poll_fn,
        pin::Pin,
        task::{Context, Poll, Waker},
        thread,
    };

    use super::*;
    use crate::{
        btree::{Order, collect_garbage},
        store::{
            Commit, DirObjects, Durability, Gc, LocalLog, MAIN_BRANCH, MemoryObjects, MemoryStore,
            Page, PageId, PinnedRoot, S3Options, S3Store,
            s3::sim::{Hold, SimObjects},
        },
        test_util::{CountingStore, Random, TemporaryDirectory, block_on, for_long, read_all, run},
    };

    fn poll<F: Future>(future: &mut Pin<Box<F>>) -> Poll<F::Output> {
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }

    fn database() -> Database<MemoryStore> {
        Database::new(MemoryStore::new())
    }

    async fn increment(txn: &mut Writer<'_, MemoryStore>) -> Result<()> {
        let old = txn.get(b"n").await?;
        let old = old.map_or(0, |n| u16::from_be_bytes([n[0], n[1]]));
        txn.put(b"n", &(old + 1).to_be_bytes()).await
    }

    #[test]
    fn threads_lose_no_updates() {
        let database = database();
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        block_on(database.transaction(MAIN_BRANCH, increment)).unwrap();
                    }
                });
            }
        });
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let expected = 1_600u16.to_be_bytes();
        assert_eq!(run(snapshot.get(b"n")).unwrap().unwrap(), expected);
        assert!(database.branches.is_empty());
    }

    #[test]
    fn writers_take_turns_in_order() {
        let database = database();
        let first = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        let mut second = Box::pin(database.write_exclusive(MAIN_BRANCH));
        let mut third = Box::pin(database.write_exclusive(MAIN_BRANCH));
        let mut fourth = Box::pin(database.write_exclusive(MAIN_BRANCH));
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
        let first = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        let mut second = Box::pin(database.write_exclusive(MAIN_BRANCH));
        assert!(poll(&mut second).is_pending());
        thread::scope(|scope| {
            let third = scope.spawn(|| block_on(database.write_exclusive(MAIN_BRANCH)).map(|_| ()));
            while database.branches.queue_len(MAIN_BRANCH) < 3 {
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
        let mut main = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        run(main.put(b"a", b"1")).unwrap();
        // `run` panics if a future has to wait.
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let dev = run(database.write_exclusive("dev")).unwrap();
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
        // The same for going backwards.
        let mut cursor = run(txn.scan_back(vec![2, 60]..vec![2, 70])).unwrap();
        run(cursor.next()).unwrap().unwrap();
        assert_eq!(run(cursor.skip(2)).unwrap(), 2);
        drop(cursor);
        for (key, expected) in [(66, false), (67, true), (69, true), (70, false)] {
            assert_eq!(txn.tracker().has_read(&[2, key]), expected, "{key}");
        }
        let mut cursor = run(txn.scan_back(vec![2, 60]..vec![2, 70])).unwrap();
        while run(cursor.next()).unwrap().is_some() {}
        drop(cursor);
        assert!(txn.tracker().has_read(&[2, 60]) && !txn.tracker().has_read(&[2, 59]));
        // One that is never dropped cannot report, so it counts as everything.
        std::mem::forget(run(txn.scan(..)).unwrap());
        assert!(txn.tracker().has_read(&[0]));
    }

    type Txn<'a> = Writer<'a, MemoryStore>;

    /// Runs two transactions at the same time on keys 0 to 9, which all exist. The
    /// first one commits first. Returns whether the second one could commit too.
    fn both_commit(
        first: impl AsyncFnOnce(&mut Txn) -> Result<()>,
        second: impl AsyncFnOnce(&mut Txn) -> Result<()>,
    ) -> bool {
        let database = database();
        let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
        for key in 0..10 {
            run(txn.put(&[key], b"old")).unwrap();
        }
        run(txn.commit()).unwrap();

        let mut a = run(database.write(MAIN_BRANCH)).unwrap();
        let mut b = run(database.write(MAIN_BRANCH)).unwrap();
        run(first(&mut a)).unwrap();
        run(second(&mut b)).unwrap();
        run(a.commit()).unwrap();
        let result = run(b.commit());
        assert!(matches!(result, Ok(_) | Err(Error::Conflict { .. })));
        assert!(database.branches.is_empty());
        result.is_ok()
    }

    #[test]
    fn only_related_changes_conflict() {
        async fn scan(txn: &Txn<'_>, range: std::ops::Range<u8>) -> Result<()> {
            let mut cursor = txn.scan(vec![range.start]..vec![range.end]).await?;
            while cursor.next().await?.is_some() {}
            Ok(())
        }
        // Different keys.
        assert!(both_commit(
            async |a| a.put(&[1], b"a").await,
            async |b| b.put(&[2], b"b").await,
        ));
        // Neither depends on the old value, so one of them is simply the last.
        assert!(both_commit(
            async |a| a.put(&[1], b"a").await,
            async |b| b.put(&[1], b"b").await,
        ));
        // Reading what the other one changed.
        assert!(!both_commit(
            async |a| a.put(&[1], b"a").await,
            async |b| {
                b.get(&[1]).await?;
                b.put(&[2], b"b").await
            },
        ));
        // The same, but the reader commits first.
        assert!(both_commit(
            async |a| {
                a.get(&[1]).await?;
                a.put(&[2], b"a").await
            },
            async |b| b.put(&[1], b"b").await,
        ));
        // Without changes, it all happened before the other one.
        assert!(both_commit(
            async |a| a.put(&[1], b"a").await,
            async |b| b.get(&[1]).await.map(|_| ()),
        ));
        // Write skew: each reads what the other one changes.
        assert!(!both_commit(
            async |a| {
                scan(a, 1..3).await?;
                a.delete(&[1]).await.map(|_| ())
            },
            async |b| {
                scan(b, 1..3).await?;
                b.delete(&[2]).await.map(|_| ())
            },
        ));
        // A new key in a range that was read, and one right after it.
        for (key, expected) in [(19, false), (20, true)] {
            let commits = both_commit(
                async |a| a.insert(&[key], b"a").await.map(|_| ()),
                async |b| {
                    scan(b, 10..20).await?;
                    b.put(&[1], b"b").await
                },
            );
            assert_eq!(commits, expected);
        }
        // Both insert the same key.
        assert!(!both_commit(
            async |a| a.insert(&[50], b"a").await.map(|_| ()),
            async |b| b.insert(&[50], b"b").await.map(|_| ()),
        ));
    }

    #[test]
    fn tables_and_unique_indexes_stay_correct() {
        use crate::relational::{
            Column, Numbering, Size, Type, Value, create_index, create_table, find_table, rows,
        };

        let database = database();
        let column = |name: &str, column_type| Column {
            name: name.to_owned(),
            column_type,
            size: Size::Any,
            missing: Value::Null,
            numbering: Numbering::None,
            not_null: false,
            default: Value::Null.into(),
            unknown: crate::relational::UnknownFields::default(),
        };
        let columns = vec![column("id", Type::Integer), column("email", Type::Text)];
        let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
        run(create_table(&mut txn, "users", columns, &["id"])).unwrap();
        run(txn.commit()).unwrap();

        let insert = async |txn: &mut Txn, id, email: &str| {
            let table = find_table(&**txn, "users").await?;
            let row = vec![Value::Integer(id), Value::Text(email.to_owned())];
            rows::insert(txn, &table, row).await
        };
        // A new index must have all rows, also one added at the same time.
        let mut a = run(database.write(MAIN_BRANCH)).unwrap();
        let mut b = run(database.write(MAIN_BRANCH)).unwrap();
        run(create_index(
            &mut a,
            "by_email",
            "users",
            &[("email", Order::Ascending)],
            true,
        ))
        .unwrap();
        run(insert(&mut b, 1, "a@x")).unwrap();
        run(a.commit()).unwrap();
        assert!(matches!(run(b.commit()), Err(Error::Conflict { .. })));

        // Two rows with the same email have different keys in the index.
        let mut a = run(database.write(MAIN_BRANCH)).unwrap();
        let mut b = run(database.write(MAIN_BRANCH)).unwrap();
        let mut c = run(database.write(MAIN_BRANCH)).unwrap();
        run(insert(&mut a, 1, "a@x")).unwrap();
        run(insert(&mut b, 2, "a@x")).unwrap();
        run(insert(&mut c, 3, "c@x")).unwrap();
        run(a.commit()).unwrap();
        assert!(matches!(run(b.commit()), Err(Error::Conflict { .. })));
        run(c.commit()).unwrap();
        assert!(database.branches.is_empty());
    }

    #[test]
    fn exclusive_writers_wait_and_conflict_with_open_ones() {
        let database = database();
        let mut shared = run(database.write(MAIN_BRANCH)).unwrap();
        run(shared.put(b"a", b"")).unwrap();
        let mut exclusive = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        run(exclusive.put(b"b", b"")).unwrap();
        // Others can work, but not commit.
        let mut other = run(database.write(MAIN_BRANCH)).unwrap();
        run(other.put(b"c", b"")).unwrap();
        let mut commit = Box::pin(other.commit());
        assert!(poll(&mut commit).is_pending());
        run(exclusive.commit()).unwrap();
        // What it changed is not known, so everyone who began before conflicts.
        let conflicts = |result| matches!(result, Poll::Ready(Err(Error::Conflict { .. })));
        assert!(conflicts(poll(&mut commit)));
        drop(commit);
        assert!(conflicts(Poll::Ready(run(shared.commit()))));
        assert!(database.branches.is_empty());
    }

    #[test]
    fn changes_from_outside_are_a_conflict() {
        let database = database();
        let commit_inside = || {
            let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
            run(txn.put(b"a", b"")).unwrap();
            run(txn.commit()).unwrap();
        };
        let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
        run(txn.get(b"b")).unwrap();
        run(txn.put(b"c", b"")).unwrap();

        // We know the commits before and after this one, but not this one.
        commit_inside();
        let mut outside = run(WriteTxn::begin(database.store(), MAIN_BRANCH)).unwrap();
        run(outside.put(b"b", b"")).unwrap();
        run(outside.commit()).unwrap();
        commit_inside();
        assert!(matches!(run(txn.commit()), Err(Error::Conflict { .. })));
    }

    #[test]
    fn commits_are_only_remembered_while_needed() {
        let limit = Duration::from_millis(300);
        let database = database().with_write_time_limit(limit);
        let commit = || {
            let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
            run(txn.put(b"a", b"")).unwrap();
            run(txn.commit()).unwrap();
        };
        commit();
        assert_eq!(database.branches.log_len(MAIN_BRANCH), 0);
        let forgotten = run(database.write(MAIN_BRANCH)).unwrap();
        commit();
        let open = run(database.write(MAIN_BRANCH)).unwrap();
        commit();
        assert_eq!(database.branches.log_len(MAIN_BRANCH), 2);
        drop(open);
        assert_eq!(database.branches.log_len(MAIN_BRANCH), 2);
        thread::sleep(limit);
        commit();
        assert_eq!(database.branches.log_len(MAIN_BRANCH), 0);
        drop(forgotten);
        assert!(database.branches.is_empty());
    }

    /// Something a transaction did, and what it got back.
    enum Step {
        Get(Vec<u8>, Option<Vec<u8>>),
        /// The range, whether it went backwards, how many to skip and to read, and the keys.
        Scan(Vec<u8>, Vec<u8>, bool, [usize; 2], Vec<Vec<u8>>),
        Put(Vec<u8>, Vec<u8>),
        Insert(Vec<u8>, Vec<u8>, bool),
        Delete(Vec<u8>, bool),
    }

    async fn random_step(txn: &mut Txn<'_>, random: &mut Random) -> Result<Step> {
        let key = random.bytes(6);
        // Some values are large enough for overflow pages.
        let max_size = [10, 10, 10, 3_000][random.below(4)];
        let value = random.bytes(max_size);
        Ok(match random.below(5) {
            0 => {
                let found = txn.get(&key).await?;
                Step::Get(key, found)
            }
            1 => {
                let end = [&key[..], &random.bytes(3), b"\xff"].concat();
                let limit = random.below(4);
                let mut found = Vec::new();
                let range = key.clone()..end.clone();
                let (backwards, skip) = (random.below(2) == 0, random.below(3));
                let mut cursor = match backwards {
                    true => txn.scan_back(range).await?,
                    false => txn.scan(range).await?,
                };
                cursor.skip(skip).await?;
                while found.len() < limit
                    && let Some(entry) = cursor.next().await?
                {
                    found.push(entry.key().to_vec());
                }
                Step::Scan(key, end, backwards, [skip, limit], found)
            }
            2 => {
                txn.put(&key, &value).await?;
                Step::Put(key, value)
            }
            3 => {
                let inserted = txn.insert(&key, &value).await?;
                Step::Insert(key, value, inserted)
            }
            _ => {
                let deleted = txn.delete(&key).await?;
                Step::Delete(key, deleted)
            }
        })
    }

    /// Does the same step on a list, and checks that it returns the same.
    fn replay(step: Step, model: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
        match step {
            Step::Get(key, found) => assert_eq!(model.get(&key), found.as_ref()),
            Step::Scan(start, end, backwards, [skip, limit], found) => {
                let mut keys: Vec<_> = model.range(start..end).map(|(key, _)| key).collect();
                if backwards {
                    keys.reverse();
                }
                assert!(keys.into_iter().skip(skip).take(limit).eq(&found));
            }
            Step::Put(key, value) => {
                model.insert(key, value);
            }
            Step::Insert(key, value, inserted) => {
                assert_eq!(!model.contains_key(&key), inserted);
                model.entry(key).or_insert(value);
            }
            Step::Delete(key, deleted) => assert_eq!(model.remove(&key).is_some(), deleted),
        }
    }

    /// The definition of serializable: running the transactions again, one after
    /// another in the order they committed, gives every one the same results. Returns how many
    /// commits and conflicts there were.
    fn run_random_transactions(mut random: Random) -> (usize, usize) {
        let database = database();
        let mut model = BTreeMap::new();
        let mut open: Vec<(Txn, Vec<Step>)> = Vec::new();
        let (mut commits, mut conflicts) = (0, 0);
        for round in 0..60_000 {
            if open.is_empty() || (open.len() < 5 && random.below(10) == 0) {
                open.push((run(database.write(MAIN_BRANCH)).unwrap(), Vec::new()));
            }
            let index = random.below(open.len());
            if random.below(8) > 0 {
                let (txn, steps) = &mut open[index];
                steps.push(run(random_step(txn, &mut random)).unwrap());
                continue;
            }
            let (txn, steps) = open.swap_remove(index);
            let has_changes = txn.is_changed();
            match run(txn.commit()) {
                // Without changes it belongs where it began, not here.
                Ok(_) if !has_changes => {}
                Ok(_) => {
                    commits += 1;
                    steps.into_iter().for_each(|step| replay(step, &mut model));
                    if commits % 20 == 0 {
                        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
                        assert!(run(read_all(&snapshot)).unwrap() == model);
                    }
                }
                Err(Error::Conflict { .. }) => conflicts += 1,
                Err(error) => panic!("{error}"),
            }
            if round % 7 == 0 {
                run(collect_garbage(database.store())).unwrap();
            }
        }
        (commits, conflicts)
    }

    #[test]
    fn random_transactions_are_serializable() {
        let (commits, conflicts) = run_random_transactions(Random(1));
        assert!(
            commits > 1_000 && conflicts > 1_000,
            "{commits} {conflicts}"
        );
    }

    #[test]
    #[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
    fn random_transactions_are_serializable_with_new_seeds() {
        for_long(|seed| {
            run_random_transactions(Random::from_seed(seed));
        });
    }

    #[test]
    fn waiting_transactions_are_saved_together() {
        let database = database();
        let begin = |read: &[u8], write: &[u8]| {
            let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
            run(txn.get(read)).unwrap();
            run(txn.put(write, write)).unwrap();
            txn
        };
        let before = run(database.store().root(MAIN_BRANCH)).unwrap().version.0;
        let first = database.branches.join(MAIN_BRANCH);
        let mut commits: Vec<_> = [
            begin(b"-", b"a"),
            begin(b"-", b"b"),
            begin(b"a", b"c"), // Conflicts with the first.
            begin(b"c", b"d"), // Does not, because that one is not saved.
            begin(b"-", b"e"),
        ]
        .into_iter()
        .map(|txn| Box::pin(txn.commit()))
        .collect();
        assert!(commits.iter_mut().all(|commit| poll(commit).is_pending()));
        drop(commits.pop()); // Gives up while it waits.
        drop(first);

        let results: Vec<_> = commits.iter_mut().map(poll).collect();
        for (index, result) in results.into_iter().enumerate() {
            match result {
                Poll::Ready(Ok(root)) if index != 2 => assert_eq!(root.version.0, before + 1),
                Poll::Ready(Err(Error::Conflict { .. })) if index == 2 => {}
                _ => panic!("wrong result for {index}"),
            }
        }
        drop(commits);
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let keys: Vec<_> = run(read_all(&snapshot)).unwrap().into_keys().collect();
        assert_eq!(keys, [b"a", b"b", b"d"]);
        assert!(database.branches.is_empty());
    }

    #[test]
    fn disk_error_only_fails_the_one_that_saves_the_group() {
        let database = Database::new(CountingStore::default());
        let first = database.branches.join(MAIN_BRANCH);
        let mut commits: Vec<_> = [b"a", b"b", b"c"]
            .into_iter()
            .map(|key| {
                let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
                run(txn.put(key, b"")).unwrap();
                Box::pin(txn.commit())
            })
            .collect();
        assert!(commits.iter_mut().all(|commit| poll(commit).is_pending()));
        drop(first);
        database.store().fail_next_commit();
        let results: Vec<_> = commits.iter_mut().map(poll).collect();
        assert!(matches!(
            results[..],
            [
                Poll::Ready(Err(Error::Io(_))),
                Poll::Ready(Ok(_)),
                Poll::Ready(Ok(_))
            ]
        ));
        drop(commits);
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let keys: Vec<_> = run(read_all(&snapshot)).unwrap().into_keys().collect();
        assert_eq!(keys, [b"b", b"c"]);
        assert!(database.branches.is_empty());
    }

    /// A store far away can lose the answer to a commit that it saved. If the others tried
    /// again, their changes would be made twice.
    #[test]
    fn others_do_not_try_again_when_the_store_does_not_know() {
        let objects = SimObjects::default();
        let database = Database::new(run(S3Store::open(objects.clone())).unwrap());
        let first = database.branches.join(MAIN_BRANCH);
        let mut commits: Vec<_> = [b"a", b"b", b"c"]
            .into_iter()
            .map(|key| {
                let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
                run(txn.put(key, b"")).unwrap();
                Box::pin(txn.commit())
            })
            .collect();
        assert!(commits.iter_mut().all(|commit| poll(commit).is_pending()));
        drop(first);
        // The segment arrives, but its answer is lost.
        objects.fail_next_put(Hold::AfterArriving);
        for commit in &mut commits {
            assert!(matches!(
                poll(commit),
                Poll::Ready(Err(Error::CommitUnknown))
            ));
        }
        drop(commits);
        assert!(database.branches.is_empty());
        // The next change saves them, and they were not made a second time.
        let result = run(database.transaction(MAIN_BRANCH, async |txn| txn.put(b"d", b"").await));
        result.unwrap();
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let keys: Vec<_> = run(read_all(&snapshot)).unwrap().into_keys().collect();
        assert_eq!(keys, [b"a", b"b", b"c", b"d"]);
    }

    /// Otherwise they would try again, and make changes twice that are already saved.
    #[test]
    fn others_do_not_try_again_if_saving_was_interrupted() {
        let database = database();
        let turn = database.branches.join(MAIN_BRANCH);
        let mut commits: Vec<_> = [b"a", b"b"]
            .into_iter()
            .map(|key| {
                let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
                run(txn.put(key, b"")).unwrap();
                Box::pin(txn.commit())
            })
            .collect();
        assert!(commits.iter_mut().all(|commit| poll(commit).is_pending()));
        // This one takes them along, but never learns whether they were saved.
        drop(Saving {
            turn: &turn,
            offers: turn.offers(),
        });
        drop(turn);
        for mut commit in commits {
            let result = poll(&mut commit);
            assert!(matches!(result, Poll::Ready(Err(Error::CommitUnknown))));
        }
        assert!(database.branches.is_empty());
    }

    #[test]
    fn groups_of_random_transactions_are_serializable() {
        let database = database();
        let mut random = Random(2);
        let mut model = BTreeMap::new();
        let (mut commits, mut conflicts, mut versions) = (0, 0, 0);
        for round in 0..4_000 {
            let mut group = Vec::new();
            for _ in 0..1 + random.below(5) {
                group.push((run(database.write(MAIN_BRANCH)).unwrap(), Vec::new()));
            }
            for _ in 0..group.len() * 4 {
                let index = random.below(group.len());
                let (txn, steps) = &mut group[index];
                steps.push(run(random_step(txn, &mut random)).unwrap());
            }
            // Sometimes the group is no longer based on the latest version.
            if random.below(3) == 0 {
                let (txn, steps) = group.pop().unwrap();
                let has_changes = txn.is_changed();
                run(txn.commit()).unwrap();
                if has_changes {
                    steps.into_iter().for_each(|step| replay(step, &mut model));
                }
            }

            let before = run(database.store().root(MAIN_BRANCH)).unwrap().version.0;
            let first = database.branches.join(MAIN_BRANCH);
            let mut waiting = Vec::new();
            for (txn, steps) in group {
                if !txn.is_changed() {
                    continue;
                }
                let mut commit = Box::pin(txn.commit());
                assert!(poll(&mut commit).is_pending());
                waiting.push((commit, steps));
            }
            drop(first);
            for (mut commit, steps) in waiting {
                match poll(&mut commit) {
                    Poll::Ready(Ok(_)) => {
                        commits += 1;
                        steps.into_iter().for_each(|step| replay(step, &mut model));
                    }
                    Poll::Ready(Err(Error::Conflict { .. })) => conflicts += 1,
                    _ => panic!("must be finished"),
                }
            }
            let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
            assert!(run(read_all(&snapshot)).unwrap() == model);
            versions += run(database.store().root(MAIN_BRANCH)).unwrap().version.0 - before;
            if round % 7 == 0 {
                drop(snapshot);
                run(collect_garbage(database.store())).unwrap();
            }
        }
        assert!(
            commits > 1_000 && conflicts > 1_000,
            "{commits} {conflicts}"
        );
        assert!(
            versions * 5 < commits * 4,
            "{versions} versions, {commits} commits"
        );
    }

    #[test]
    fn threads_that_commit_together_lose_nothing() {
        let directory = TemporaryDirectory::new("group");
        let open = || {
            let objects = DirObjects::open(directory.path()).unwrap();
            Database::new(run(S3Store::open(objects)).unwrap())
        };
        let database = open();
        thread::scope(|scope| {
            for writer in 0..8_u8 {
                let database = &database;
                scope.spawn(move || {
                    for number in 0..100_u8 {
                        // One key for all, and one for each.
                        let change = async |txn: &mut Writer<'_, S3Store<DirObjects>>| {
                            let sum = txn
                                .get(b"sum")
                                .await?
                                .map_or(0, |sum| u32::from_be_bytes(sum.try_into().unwrap()));
                            if number % 10 == 0 {
                                txn.put(b"sum", &(sum + 1).to_be_bytes()).await?;
                            }
                            txn.put(&[writer, number], b"").await
                        };
                        block_on(database.transaction(MAIN_BRANCH, change)).unwrap();
                    }
                });
            }
        });
        assert!(database.branches.is_empty());
        drop(database);
        let database = open();
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let records = run(read_all(&snapshot)).unwrap();
        assert_eq!(records.len(), 801);
        assert_eq!(records[&b"sum"[..]], 80_u32.to_be_bytes());
    }

    /// A store with a local log, whose disk can be held: commits are written, and their sync
    /// waits until the test lets it go, or fails.
    struct Held {
        inner: S3Store<MemoryObjects>,
        is_held: AtomicBool,
        fails: AtomicBool,
        _directory: TemporaryDirectory,
    }

    impl Held {
        fn database() -> Database<Self> {
            let directory = TemporaryDirectory::new("held");
            let options = S3Options {
                durability: Durability::Local(LocalLog::new(directory.path())),
                ..S3Options::default()
            };
            let inner = run(S3Store::open_with(MemoryObjects::new(), options)).unwrap();
            Database::new(Self {
                inner,
                is_held: AtomicBool::new(true),
                fails: AtomicBool::new(false),
                _directory: directory,
            })
        }

        fn let_go(&self) {
            self.is_held.store(false, Ordering::Relaxed);
        }
    }

    impl PageStore for Held {
        async fn branches(&self) -> Result<Vec<String>> {
            self.inner.branches().await
        }
        async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
            self.inner.restore(restore).await
        }
        async fn root(&self, branch: &str) -> Result<PinnedRoot> {
            self.inner.root(branch).await
        }
        async fn newest_root(&self, branch: &str) -> Result<PinnedRoot> {
            self.inner.newest_root(branch).await
        }
        async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
            self.inner.create_branch(name, from).await
        }
        async fn delete_branch(&self, name: &str) -> Result<()> {
            self.inner.delete_branch(name).await
        }
        async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
            self.inner.allocate(runs).await
        }
        async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
            self.inner.read(ids).await
        }
        async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
            self.inner.commit(branch, commit).await
        }
        async fn write_commit(&self, branch: &str, commit: Commit) -> Result<(Root, Written)> {
            self.inner.write_commit(branch, commit).await
        }
        async fn sync_commit(&self, written: Written) -> Result<()> {
            // The test polls again, so nothing wakes this.
            poll_fn(|_| match self.is_held.load(Ordering::Relaxed) {
                true => Poll::Pending,
                false => Poll::Ready(()),
            })
            .await;
            if self.fails.load(Ordering::Relaxed) {
                return Err(Error::CommitUnknown);
            }
            self.inner.sync_commit(written).await
        }
        async fn used_pages(&self) -> Result<u64> {
            self.inner.used_pages().await
        }
        async fn begin_gc(&self) -> Result<Gc> {
            self.inner.begin_gc().await
        }
        async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
            self.inner.finish_gc(gc, live).await
        }
    }

    fn has(database: &Database<Held>, key: &[u8]) -> bool {
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        run(snapshot.get(key)).unwrap().is_some()
    }

    fn version(database: &Database<Held>) -> (u64, u64) {
        let safe = run(database.store().root(MAIN_BRANCH)).unwrap();
        let newest = run(database.store().newest_root(MAIN_BRANCH)).unwrap();
        (safe.version.0, newest.version.0)
    }

    #[test]
    fn the_next_commit_is_written_while_one_waits_for_the_disk() {
        let database = Held::database();
        let commit_of = |key: &'static [u8]| {
            let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
            run(txn.put(key, b"")).unwrap();
            Box::pin(txn.commit())
        };
        let (start, _) = version(&database);
        let mut first = commit_of(b"a");
        assert!(poll(&mut first).is_pending());
        // It is written, and does not count.
        assert_eq!(version(&database), (start, start + 1));
        assert!(!has(&database, b"a"));

        // The second one began without the first, and is written after it at once.
        let mut second = commit_of(b"b");
        assert!(poll(&mut second).is_pending());
        assert_eq!(version(&database), (start, start + 2));

        // One that began without the first and read what it changed must not be saved after it.
        let mut reader = run(database.write(MAIN_BRANCH)).unwrap();
        assert_eq!(run(reader.get(b"a")).unwrap(), None);
        run(reader.put(b"c", b"")).unwrap();
        assert!(matches!(run(reader.commit()), Err(Error::Conflict { .. })));
        // Not even when no other transaction is open that needs to know the first.
        drop(first);
        drop(second);
        let mut reader = run(database.write(MAIN_BRANCH)).unwrap();
        assert_eq!(run(reader.get(b"b")).unwrap(), None);
        run(reader.put(b"c", b"")).unwrap();
        assert!(matches!(run(reader.commit()), Err(Error::Conflict { .. })));

        // Those whose client left count with the next sync.
        database.store().let_go();
        let mut third = commit_of(b"d");
        assert!(matches!(poll(&mut third), Poll::Ready(Ok(_))));
        assert_eq!(version(&database), (start + 3, start + 3));
        assert!(has(&database, b"a") && has(&database, b"b") && has(&database, b"d"));
        assert!(!has(&database, b"c"));
        drop(third);
        assert!(database.branches.is_empty());
    }

    #[test]
    fn those_that_were_written_together_wait_for_the_disk_together() {
        let database = Held::database();
        let commit_of = |key: &'static [u8]| {
            let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
            run(txn.put(key, b"")).unwrap();
            Box::pin(txn.commit())
        };
        let (start, _) = version(&database);
        // The first has the turn, and two more wait behind it with their offers.
        let turn = database.branches.join(MAIN_BRANCH);
        let mut first = commit_of(b"a");
        let mut second = commit_of(b"b");
        let mut third = commit_of(b"c");
        for commit in [&mut first, &mut second, &mut third] {
            assert!(poll(commit).is_pending());
        }
        drop(turn);
        // It writes all three, and waits for the disk.
        assert!(poll(&mut first).is_pending());
        assert_eq!(version(&database), (start, start + 1));
        assert!(poll(&mut second).is_pending());

        // The next one does not wait behind those two, and they do not take its turn.
        let mut fourth = commit_of(b"d");
        assert!(poll(&mut fourth).is_pending());
        assert_eq!(version(&database), (start, start + 2));
        assert!(poll(&mut second).is_pending() && poll(&mut third).is_pending());
        assert_eq!(version(&database), (start, start + 2));

        database.store().let_go();
        // Only the one that wrote them can tell them.
        assert!(poll(&mut second).is_pending());
        let Poll::Ready(Ok(root)) = poll(&mut first) else {
            panic!("the first is safe");
        };
        assert_eq!(root.version.0, start + 1);
        for commit in [&mut second, &mut third] {
            assert!(matches!(poll(commit), Poll::Ready(Ok(same)) if same == root));
        }
        assert!(matches!(poll(&mut fourth), Poll::Ready(Ok(_))));
        for key in [b"a", b"b", b"c", b"d"] {
            assert!(has(&database, key));
        }
        drop((first, second, third, fourth));
        assert!(database.branches.is_empty());
    }

    #[test]
    fn a_disk_that_fails_is_unknown_for_all_that_were_written_together() {
        let database = Held::database();
        let commit_of = |key: &'static [u8]| {
            let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
            run(txn.put(key, b"")).unwrap();
            Box::pin(txn.commit())
        };
        let turn = database.branches.join(MAIN_BRANCH);
        let mut first = commit_of(b"a");
        let mut second = commit_of(b"b");
        assert!(poll(&mut first).is_pending() && poll(&mut second).is_pending());
        drop(turn);
        assert!(poll(&mut first).is_pending());
        database.store().fails.store(true, Ordering::Relaxed);
        database.store().let_go();
        for commit in [&mut first, &mut second] {
            assert!(matches!(
                poll(commit),
                Poll::Ready(Err(Error::CommitUnknown))
            ));
        }
        drop((first, second));
        // What they changed stays known, as nobody knows whether the next root has it.
        assert_eq!(database.branches.queue_len(MAIN_BRANCH), 0);
        assert_eq!(database.branches.log_len(MAIN_BRANCH), 1);
    }

    /// A transaction that makes the others wait begins with every commit before it.
    #[test]
    fn an_exclusive_transaction_begins_after_what_was_written() {
        let database = Held::database();
        let mut txn = run(database.write(MAIN_BRANCH)).unwrap();
        run(txn.put(b"a", b"")).unwrap();
        let mut first = Box::pin(txn.commit());
        assert!(poll(&mut first).is_pending());
        database.store().let_go();
        let mut exclusive = run(database.write_exclusive(MAIN_BRANCH)).unwrap();
        assert!(run(exclusive.get(b"a")).unwrap().is_some());
        run(exclusive.put(b"b", b"")).unwrap();
        run(exclusive.commit()).unwrap();
        assert!(matches!(poll(&mut first), Poll::Ready(Ok(_))));
        assert!(has(&database, b"a") && has(&database, b"b"));
    }

    #[test]
    fn transaction_always_finishes() {
        let database = database();
        let put = async |key: &[u8]| {
            let mut txn = database.write(MAIN_BRANCH).await?;
            txn.put(key, b"").await?;
            txn.commit().await
        };
        let mut bystander = run(database.write(MAIN_BRANCH)).unwrap();
        run(bystander.put(b"bystander", b"")).unwrap();

        // Someone else always changes what this one reads, for as long as they can.
        let mut attempts = 0;
        let result = run(database.transaction(MAIN_BRANCH, async |txn| {
            attempts += 1;
            txn.get(b"a").await?;
            let mut other = Box::pin(put(b"a"));
            let must_wait = poll(&mut other).is_pending();
            assert_eq!(must_wait, attempts > SHARED_ATTEMPTS);
            txn.put(b"b", &[attempts as u8]).await?;
            Ok(attempts)
        }));
        assert_eq!(result.unwrap(), SHARED_ATTEMPTS + 1);
        // Unrelated transactions are not a conflict, even after the last attempt.
        run(bystander.commit()).unwrap();

        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let value = run(snapshot.get(b"b")).unwrap().unwrap();
        assert_eq!(value, [SHARED_ATTEMPTS as u8 + 1]);
        assert!(run(snapshot.get(b"bystander")).unwrap().is_some());
        assert!(database.branches.is_empty());
    }

    #[test]
    fn transaction_with_an_error_changes_nothing() {
        let database = database();
        let mut attempts = 0;
        let result = run(database.transaction(MAIN_BRANCH, async |txn| {
            attempts += 1;
            txn.put(b"a", b"").await?;
            Err::<(), _>(Error::DuplicateKey("users".to_owned()))
        }));
        assert!(matches!(result, Err(Error::DuplicateKey(_))));
        assert_eq!(attempts, 1);
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        assert_eq!(run(snapshot.get(b"a")).unwrap(), None);
        assert!(database.branches.is_empty());
    }

    #[test]
    fn garbage_is_collected_by_itself() {
        let objects = SimObjects::default();
        let value = vec![1; 20_000];
        let write = |database: &Database<S3Store<SimObjects>>, count| {
            for _ in 0..count {
                run(database.transaction(MAIN_BRANCH, async |txn| txn.put(b"key", &value).await))
                    .unwrap();
            }
            run(database.store().used_pages()).unwrap()
        };
        let database = Database::new(run(S3Store::open(objects.clone())).unwrap());
        // Each commit writes 6 pages, so this would be 60,000 without GC.
        let limit = MIN_GC_PAGES + 5 * 6;
        let size = write(&database, 1_000);
        assert!(write(&database, 10_000) <= limit, "must not keep growing");
        assert!(size < limit, "{size} pages");

        // An old snapshot keeps its pages, and nothing else.
        let snapshot = run(database.read(MAIN_BRANCH)).unwrap();
        let size = write(&database, 1_000);
        assert!(size < limit, "{size} pages");
        assert!(run(snapshot.get(b"key")).unwrap().unwrap() == value);
        drop(snapshot);

        // Opening it again can bring back pages that GC had freed. The first commit does not
        // wait for a GC that finds them again: that one comes once a quarter more are in use.
        drop(database);
        let database = Database::new(run(S3Store::open(objects)).unwrap());
        let opened = write(&database, 1);
        let size = write(&database, 1_000);
        assert!(
            size <= opened + opened / 4 + MIN_GC_PAGES + 5 * 6,
            "{size} pages"
        );
        assert!(write(&database, 10_000) <= limit, "the GC never came");
    }

    #[test]
    fn missing_branch_leaves_no_queue() {
        let database = database();
        let result = run(database.write("missing"));
        assert!(matches!(result, Err(Error::BranchNotFound(_))));
        assert!(database.branches.is_empty());
    }
}
