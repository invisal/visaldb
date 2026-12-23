//! A store that fails like one on a network, and lets others continue at random moments.

use std::{collections::HashSet, sync::Arc, task::Poll};

use crate::{
    Database, Result,
    store::{
        Cache, Commit, Gc, Page, PageId, PageStore, PinnedRoot, Restore, Root, S3Store,
        s3::sim::SimObjects,
    },
    test_util::Random,
};

pub type Store = Cache<Pausing>;
pub type Db = Database<Store>;

/// One in this many requests fails.
const FAULTS_ONE_IN: usize = 150;

/// The objects, and what decides when the store lets others continue.
#[derive(Clone)]
pub struct Sim {
    pub objects: SimObjects,
    pausing: Arc<std::sync::Mutex<Pauses>>,
}

struct Pauses {
    random: Random,
    paused: bool,
}

impl Sim {
    pub fn new(seed: u64) -> Self {
        Self {
            objects: SimObjects::with_faults(seed, FAULTS_ONE_IN),
            pausing: Arc::new(std::sync::Mutex::new(Pauses {
                random: Random::from_seed(seed.rotate_left(17)),
                paused: false,
            })),
        }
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
