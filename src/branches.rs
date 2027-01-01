//! What write transactions on the same branch need to know about each other.

use std::{
    collections::{HashMap, VecDeque},
    future::poll_fn,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Poll, Waker},
    time::Instant,
};

use crate::{
    Result,
    btree::{KeyChange, Keys, Tracked},
    store::Root,
};

/// Most memory for the keys changed by recent commits to one branch.
const MAX_LOG_BYTES: usize = 16 << 20;

#[derive(Default)]
pub struct Branches(Mutex<State>);

#[derive(Default)]
struct State {
    next_id: u64,
    /// Only has branches that someone is writing to.
    branches: HashMap<String, Branch>,
}

#[derive(Default)]
struct Branch {
    /// Only the first one may commit, and the others wait.
    queue: VecDeque<Place>,
    /// Transactions that will check for conflicts when they commit.
    open: HashMap<u64, Open>,
    /// The latest commits, without gaps. A transaction needs those since it
    /// began, so without open transactions there are none.
    log: VecDeque<Logged>,
    /// Number of commits that were removed from the start of `log`.
    removed: u64,
    log_bytes: usize,
}

struct Place {
    id: u64,
    /// Set once the writer waits.
    waker: Option<Waker>,
    /// Set if the first one in the queue can commit this one too.
    offer: Option<Arc<Offer>>,
    /// Someone wrote its offer, and it waits for the result. It no longer counts for who is
    /// first.
    written: bool,
}

/// A transaction that is ready to be committed by another one, together with its own
/// changes. So all that wait need only one write to the disk.
pub struct Offer {
    pub base: Root,
    pub tracked: Arc<Tracked>,
    pub changes: Vec<KeyChange>,
    /// Set when it was committed, or had a conflict.
    result: Mutex<Option<Result<Root>>>,
}

impl Offer {
    pub fn new(base: Root, tracked: Arc<Tracked>, changes: Vec<KeyChange>) -> Self {
        Self {
            base,
            tracked,
            changes,
            result: Mutex::new(None),
        }
    }

    fn take_result(&self) -> Option<Result<Root>> {
        let mut result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        result.take()
    }
}

struct Open {
    /// The first commit this transaction may need, counted like `removed`.
    first_commit: u64,
    /// After this it cannot commit, and needs nothing anymore.
    deadline: Instant,
}

struct Logged {
    before: Root,
    after: Root,
    /// The keys that each of its transactions changed. `None` if not known, so this
    /// conflicts with everything.
    writes: Option<Vec<Arc<Keys>>>,
    /// The disk has it, so every transaction that begins from now on has it too.
    is_safe: bool,
}

impl Branches {
    /// Joins the queue for committing to a branch.
    pub fn join(&self, branch: &str) -> Turn<'_> {
        let mut state = self.lock();
        let id = state.next_id();
        let queue = &mut state.branch(branch).queue;
        queue.push_back(Place {
            id,
            waker: None,
            offer: None,
            written: false,
        });
        Turn {
            branches: self,
            branch: branch.to_owned(),
            id,
            own_offer: None,
        }
    }

    /// Remembers commits from now on, until the result is dropped. This must be
    /// called before the transaction reads the root of the branch.
    pub fn open(&self, branch: &str, deadline: Instant) -> Registration<'_> {
        let mut state = self.lock();
        let id = state.next_id();
        let entry = state.branch(branch);
        // The root that it reads next has all commits that are safe, and can lack the others.
        let is_unsafe = |logged: &Logged| !logged.is_safe;
        let safe = entry.log.iter().position(is_unsafe);
        let open = Open {
            first_commit: entry.removed + safe.unwrap_or(entry.log.len()) as u64,
            deadline,
        };
        entry.open.insert(id, open);
        Registration {
            branches: self,
            branch: branch.to_owned(),
            id,
        }
    }

    /// Returns the keys changed by all commits since `base`, also by those that are written
    /// and not safe yet, or `None` if they are not known. Only for a transaction that is
    /// open, as the commits since it began are only remembered for those.
    pub fn changes_since(&self, branch: &str, base: Root) -> Option<Vec<Arc<Keys>>> {
        let state = self.lock();
        let Some(log) = state.branches.get(branch).map(|branch| &branch.log) else {
            return Some(Vec::new());
        };
        let Some(first) = log.iter().rposition(|logged| logged.before == base) else {
            // Nothing is remembered from before a root that nobody needs anymore, so this
            // only says that there was no commit if `base` is the last one.
            let is_latest = log.back().is_none_or(|last| last.after == base);
            return is_latest.then(Vec::new);
        };
        let commits = log.iter().skip(first);
        let commits: Option<Vec<_>> = commits.map(|logged| logged.writes.as_deref()).collect();
        Some(commits?.concat())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lock().branches.is_empty()
    }

    #[cfg(test)]
    pub fn log_len(&self, branch: &str) -> usize {
        self.lock().branches.get(branch).map_or(0, |b| b.log.len())
    }

    #[cfg(test)]
    pub fn queue_len(&self, branch: &str) -> usize {
        let state = self.lock();
        state.branches.get(branch).map_or(0, |b| b.queue.len())
    }
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn branch(&mut self, name: &str) -> &mut Branch {
        // `entry` would need a new string every time.
        if !self.branches.contains_key(name) {
            self.branches.insert(name.to_owned(), Branch::default());
        }
        self.branches.get_mut(name).expect("was just added")
    }

    /// Forgets what is not needed anymore.
    fn clean(&mut self, name: &str) {
        if let Some(branch) = self.branches.get_mut(name) {
            branch.clean_log();
            // A commit that is not safe yet is not in the root that the next transaction
            // begins with, so its keys are still needed.
            let is_safe = branch.log.iter().all(|logged| logged.is_safe);
            if branch.queue.is_empty() && branch.open.is_empty() && is_safe {
                self.branches.remove(name);
            }
        }
    }
}

impl Branch {
    fn clean_log(&mut self) {
        let now = Instant::now();
        let active = self.open.values().filter(|open| open.deadline > now);
        // A transaction that begins now can lack the commits that are not safe yet.
        let not_safe = self.log.iter().position(|logged| !logged.is_safe);
        let not_safe = not_safe.map(|index| self.removed + index as u64);
        let needed = active.map(|open| open.first_commit).chain(not_safe).min();
        while !self.log.is_empty()
            && (needed.is_none_or(|needed| self.removed < needed) || self.log_bytes > MAX_LOG_BYTES)
        {
            self.remove_oldest();
        }
    }

    fn remove_oldest(&mut self) {
        if let Some(oldest) = self.log.pop_front() {
            self.log_bytes -= oldest.size();
            self.removed += 1;
        }
    }
}

impl Logged {
    fn size(&self) -> usize {
        size_of::<Self>()
            + self
                .writes
                .iter()
                .flatten()
                .map(|keys| keys.size())
                .sum::<usize>()
    }
}

/// Who has the turn: the first whose offer nobody wrote.
fn first(queue: &VecDeque<Place>) -> Option<usize> {
    queue.iter().position(|place| !place.written)
}

/// A place in the queue of a branch. Dropping it leaves the queue.
pub struct Turn<'a> {
    branches: &'a Branches,
    branch: String,
    id: u64,
    own_offer: Option<Arc<Offer>>,
}

impl Turn<'_> {
    /// Returns whether it can commit without waiting.
    pub fn is_first(&self) -> bool {
        let mut state = self.branches.lock();
        let queue = &state.branch(&self.branch).queue;
        first(queue).is_some_and(|place| queue[place].id == self.id)
    }

    /// Lets the first one in the queue commit this too, while this waits.
    pub fn offer(&mut self, offer: Offer) {
        let offer = Arc::new(offer);
        self.own_offer = Some(offer.clone());
        let mut state = self.branches.lock();
        let queue = &mut state.branch(&self.branch).queue;
        if let Some(place) = queue.iter_mut().find(|place| place.id == self.id) {
            place.offer = Some(offer);
        }
    }

    /// Returns the offers right behind this one. Only the first one in the queue may call
    /// this. Until it calls `finish`, the others take over if it fails or is dropped.
    pub fn offers(&self) -> Vec<Arc<Offer>> {
        let mut state = self.branches.lock();
        let queue = &state.branch(&self.branch).queue;
        let others = queue.iter().skip_while(|place| place.id != self.id).skip(1);
        others.map_while(|place| place.offer.clone()).collect()
    }

    /// Leaves the queue, so that the next one has the turn, while those who made these offers
    /// wait on for [`finish`](Self::finish). Only the first one in the queue may call this,
    /// after it wrote them.
    pub fn pass_on(&self, offers: &[Arc<Offer>]) {
        let mut state = self.branches.lock();
        let queue = &mut state.branch(&self.branch).queue;
        for place in queue.iter_mut() {
            let own = place.offer.as_ref();
            place.written |=
                own.is_some_and(|own| offers.iter().any(|each| Arc::ptr_eq(each, own)));
        }
        queue.retain(|place| place.id != self.id);
        let next = first(queue).and_then(|place| queue[place].waker.take());
        drop(state);
        if let Some(waker) = next {
            waker.wake();
        }
    }

    /// Tells those who made these offers what came out. They are no longer in the queue.
    pub fn finish(&self, results: impl IntoIterator<Item = (Arc<Offer>, Result<Root>)>) {
        let mut wakers = Vec::new();
        let mut state = self.branches.lock();
        let queue = &mut state.branch(&self.branch).queue;
        for (offer, result) in results {
            let is_same = |place: &Place| {
                let own = place.offer.as_ref();
                own.is_some_and(|own| Arc::ptr_eq(own, &offer))
            };
            // If it is missing, the transaction was dropped while it waited.
            if let Some(place) = queue.iter().position(is_same) {
                wakers.extend(queue.remove(place).and_then(|place| place.waker));
            }
            let mut slot = offer.result.lock().unwrap_or_else(PoisonError::into_inner);
            *slot = Some(result);
        }
        drop(state);
        wakers.into_iter().for_each(Waker::wake);
    }

    /// Waits until this is the first one in the queue. Returns the result if someone else
    /// took the offer before.
    pub async fn wait(&self) -> Option<Result<Root>> {
        poll_fn(|context| {
            let mut state = self.branches.lock();
            let offer = self.own_offer.as_ref();
            if let Some(result) = offer.and_then(|offer| offer.take_result()) {
                return Poll::Ready(Some(result));
            }
            let queue = &mut state.branch(&self.branch).queue;
            let place = queue.iter().position(|place| place.id == self.id);
            let place = place.expect("this place is in the queue");
            if first(queue) == Some(place) {
                return Poll::Ready(None);
            }
            queue[place].waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Adds a commit, so that open transactions can check if it conflicts with
    /// them. Only the first one in the queue may call this.
    pub fn committed(&self, before: Root, after: Root, writes: Option<Vec<Arc<Keys>>>) {
        let mut state = self.branches.lock();
        let branch = state.branch(&self.branch);
        if branch.log.back().is_some_and(|last| last.after != before) {
            // Someone changed the branch without telling us.
            while !branch.log.is_empty() {
                branch.remove_oldest();
            }
        }
        let logged = Logged {
            before,
            after,
            writes,
            is_safe: false,
        };
        branch.log_bytes += logged.size();
        branch.log.push_back(logged);
        branch.clean_log();
    }

    /// The commit that made this root is safe on the disk, and so are all before it.
    pub fn settled(&self, after: Root) {
        let mut state = self.branches.lock();
        let log = &mut state.branch(&self.branch).log;
        if let Some(last) = log.iter().rposition(|logged| logged.after == after) {
            log.iter_mut()
                .take(last + 1)
                .for_each(|logged| logged.is_safe = true);
        }
        state.clean(&self.branch);
    }

    /// Returns the keys changed by all commits from `base` to `latest`, or `None`
    /// if they are not known.
    pub fn changes(&self, base: Root, latest: Root) -> Option<Vec<Arc<Keys>>> {
        let mut state = self.branches.lock();
        let log = &state.branch(&self.branch).log;
        if log.back()?.after != latest {
            return None;
        }
        let first = log.iter().rposition(|logged| logged.before == base)?;
        let commits = log.iter().skip(first);
        let commits: Option<Vec<_>> = commits.map(|logged| logged.writes.as_deref()).collect();
        Some(commits?.concat())
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.branches.lock();
        let queue = &mut state.branch(&self.branch).queue;
        queue.retain(|place| place.id != self.id);
        // If this one was not the first, waking the first again does no harm.
        let next = first(queue).and_then(|place| queue[place].waker.take());
        state.clean(&self.branch);
        // Waking can run other code, which may need the lock.
        drop(state);
        if let Some(waker) = next {
            waker.wake();
        }
    }
}

/// An open transaction. Dropping it forgets the transaction.
pub struct Registration<'a> {
    branches: &'a Branches,
    branch: String,
    id: u64,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut state = self.branches.lock();
        state.branch(&self.branch).open.remove(&self.id);
        state.clean(&self.branch);
    }
}
