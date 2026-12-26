//! A store that fails like one on a network, and lets others continue at random moments.

use std::{collections::HashSet, sync::Arc, task::Poll, time::Duration};

use crate::{
    Database, Result,
    store::{
        Cache, Commit, Gc, MAIN_BRANCH, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot, Restore,
        Root, S3Store,
        s3::{
            Durability, LocalLog, S3Options,
            sim::{SimObjects, set_clock, use_real_clock},
        },
    },
    test_util::{Random, TemporaryDirectory, run},
};

pub type Store = Cache<Pausing>;
pub type Db = Database<Store>;

/// One in this many requests fails.
const FAULTS_ONE_IN: usize = 150;

/// The time when a simulation starts, in milliseconds since 1970.
const START: u64 = 1_800_000_000_000;

/// How many turns of clients a segment is kept after it died, as each turn is a millisecond. A
/// read must be done by then. The longest is of a compaction, with at most 64 requests that
/// take about 300 turns.
///
/// With real threads it is real time, and a read of these objects takes microseconds.
pub const RETENTION: u64 = 1_500;

/// The objects, and what decides when the store lets others continue.
#[derive(Clone)]
pub struct Sim {
    pub objects: SimObjects,
    pausing: Arc<std::sync::Mutex<Pauses>>,
    /// Half of the seeds have a local log. It is still there after a crash, but another machine
    /// has its own.
    log: Option<Arc<TemporaryDirectory>>,
}

struct Pauses {
    random: Random,
    paused: bool,
    clock: u64,
}

impl Sim {
    pub fn new(seed: u64, has_log: bool) -> Self {
        set_clock(START);
        Self {
            objects: SimObjects::with_faults(seed, FAULTS_ONE_IN),
            pausing: Arc::new(std::sync::Mutex::new(Pauses {
                random: Random::from_seed(seed.rotate_left(17)),
                paused: false,
                clock: START,
            })),
            log: has_log.then(|| Arc::new(TemporaryDirectory::new("sql-sim-log"))),
        }
    }

    /// For real threads: nothing fails or pauses, and time is real.
    pub fn for_threads(has_log: bool) -> Self {
        let mut sim = Self::new(0, has_log);
        use_real_clock();
        sim.objects = SimObjects::default();
        sim.pausing.lock().unwrap().paused = true;
        sim
    }

    /// The same objects, but an empty disk.
    pub fn on_another_machine(&self) -> Self {
        let new = |_: &_| Arc::new(TemporaryDirectory::new("sql-sim-log"));
        Self {
            log: self.log.as_ref().map(new),
            ..self.clone()
        }
    }

    pub fn has_log(&self) -> bool {
        self.log.is_some()
    }

    pub fn now(&self) -> u64 {
        self.pausing.lock().unwrap().clock
    }

    /// So that checkpoints, compaction and reclaim happen often.
    pub fn options(&self) -> S3Options {
        S3Options {
            small_segment_bytes: 8 * PAGE_SIZE,
            small_segment_age: Duration::ZERO,
            compaction_bytes: 64 * PAGE_SIZE,
            retention: Duration::from_millis(RETENTION),
            checkpoint_every: 4,
            disk_cache: None,
            durability: match &self.log {
                Some(directory) => Durability::Local(LocalLog::new(directory.path())),
                None => Durability::S3,
            },
        }
    }

    /// Time only passes when a client has its turn.
    pub fn tick(&self) {
        let mut pauses = self.pausing.lock().unwrap();
        pauses.clock += 1;
        set_clock(pauses.clock);
    }

    /// Whether others can continue while a request is on its way. Not while opening.
    pub fn pause_requests(&self, should_pause: bool) {
        let random = || Random::from_seed(self.pausing.lock().unwrap().random.next());
        self.objects.pause_requests(should_pause.then(random));
    }

    /// Without faults, and without pauses, so that `run` can be used.
    pub fn without_faults<T>(&self, action: impl FnOnce() -> T) -> T {
        let was = std::mem::replace(&mut self.pausing.lock().unwrap().paused, true);
        let result = self.objects.without_faults(action);
        self.pausing.lock().unwrap().paused = was;
        result
    }

    /// Returns whether a store that uses this should let others continue first.
    fn should_pause(&self) -> bool {
        let pauses = &mut *self.pausing.lock().unwrap();
        !pauses.paused && pauses.random.below(3) == 0
    }

    pub fn request_count(&self) -> usize {
        let requests = self.objects.objects.requests();
        (requests.puts + requests.gets + requests.lists + requests.deletes) as usize
    }
}

/// Lets others continue at random moments, as a store far away would.
pub struct Pausing {
    pub store: S3Store<SimObjects>,
    pub sim: Sim,
}

impl Pausing {
    async fn pause(&self) {
        if self.sim.should_pause() {
            let_others_continue().await;
        }
    }
}

pub async fn let_others_continue() {
    let mut is_first = true;
    std::future::poll_fn(|context| {
        if std::mem::take(&mut is_first) {
            context.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    })
    .await;
}

impl PageStore for Pausing {
    async fn branches(&self) -> Result<Vec<String>> {
        self.store.branches().await
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        self.store.restore(restore).await
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        self.pause().await;
        self.store.root(branch).await
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.store.create_branch(name, from).await
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        self.store.delete_branch(name).await
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        self.pause().await;
        self.store.allocate(runs).await
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        self.pause().await;
        self.store.read(ids).await
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        // This takes longest, so that others get ready meanwhile and form a group.
        for _ in 0..20 {
            self.pause().await;
        }
        let result = self.store.commit(branch, commit).await;
        self.pause().await;
        result
    }

    async fn used_pages(&self) -> Result<u64> {
        self.store.used_pages().await
    }

    async fn begin_gc(&self) -> Result<Gc> {
        self.store.begin_gc().await
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        self.pause().await;
        self.store.finish_gc(gc, live).await
    }
}

/// The version of the main branch, without waiting.
pub fn version(db: &Db) -> u64 {
    run(db.store().store().store.root(MAIN_BRANCH))
        .unwrap()
        .version
        .0
}
