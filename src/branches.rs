//! What write transactions on the same branch need to know about each other.

use std::{
    collections::{HashMap, VecDeque},
    future::poll_fn,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Poll, Waker},
    time::Instant,
};

use crate::{btree::Keys, store::Root};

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
    /// `None` if not known, so this conflicts with everything.
    writes: Option<Arc<Keys>>,
}

impl Branches {
    /// Joins the queue for committing to a branch.
    pub fn join(&self, branch: &str) -> Turn<'_> {
        let mut state = self.lock();
        let id = state.next_id();
        let queue = &mut state.branch(branch).queue;
        queue.push_back(Place { id, waker: None });
        Turn {
            branches: self,
            branch: branch.to_owned(),
            id,
        }
    }

    /// Remembers commits from now on, until the result is dropped. This must be
    /// called before the transaction reads the root of the branch.
    pub fn open(&self, branch: &str, deadline: Instant) -> Registration<'_> {
        let mut state = self.lock();
        let id = state.next_id();
        let entry = state.branch(branch);
        let open = Open {
            first_commit: entry.removed + entry.log.len() as u64,
            deadline,
        };
        entry.open.insert(id, open);
        Registration {
            branches: self,
            branch: branch.to_owned(),
            id,
        }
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
            if branch.queue.is_empty() && branch.open.is_empty() {
                self.branches.remove(name);
            }
        }
    }
}

impl Branch {
    fn clean_log(&mut self) {
        let now = Instant::now();
        let active = self.open.values().filter(|open| open.deadline > now);
        let needed = active.map(|open| open.first_commit).min();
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
        size_of::<Self>() + self.writes.as_ref().map_or(0, |writes| writes.size())
    }
}

/// A place in the queue of a branch. Dropping it leaves the queue.
pub struct Turn<'a> {
    branches: &'a Branches,
    branch: String,
    id: u64,
}

impl Turn<'_> {
    pub async fn wait(&self) {
        poll_fn(|context| {
            let mut state = self.branches.lock();
            let queue = &mut state.branch(&self.branch).queue;
            let place = queue.iter().position(|place| place.id == self.id);
            let place = place.expect("this place is in the queue");
            if place == 0 {
                return Poll::Ready(());
            }
            queue[place].waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await;
    }

    /// Adds a commit, so that open transactions can check if it conflicts with
    /// them. Only the first one in the queue may call this.
    pub fn committed(&self, before: Root, after: Root, writes: Option<Arc<Keys>>) {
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
        };
        branch.log_bytes += logged.size();
        branch.log.push_back(logged);
        branch.clean_log();
    }

    /// Returns the keys changed by each commit from `base` to `latest`, or `None`
    /// if they are not known.
    pub fn changes(&self, base: Root, latest: Root) -> Option<Vec<Arc<Keys>>> {
        let mut state = self.branches.lock();
        let log = &state.branch(&self.branch).log;
        if log.back()?.after != latest {
            return None;
        }
        let first = log.iter().rposition(|logged| logged.before == base)?;
        let commits = log.iter().skip(first);
        commits.map(|logged| logged.writes.clone()).collect()
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.branches.lock();
        let queue = &mut state.branch(&self.branch).queue;
        queue.retain(|place| place.id != self.id);
        // If this one was not the first, waking the first again does no harm.
        let next = queue.front_mut().and_then(|place| place.waker.take());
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
