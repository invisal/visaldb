use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::{Commit, Error, PageId, Result, Root};

/// Tracks which page IDs are in use, for stores in a single process.
///
/// This is only in memory. After a restart no page counts as free until GC has
/// run again, which finds the same free pages as before.
#[derive(Clone)]
pub struct Space(Arc<Mutex<State>>);

struct State {
    /// Freed IDs are handed out again. A store in S3 never does that, so that an ID always
    /// means the same bytes, also in old states.
    reuse: bool,
    first: u64,
    /// No ID from here on was ever handed out.
    next: u64,
    /// Free IDs as runs: the first ID and how many follow it, including itself.
    free: BTreeMap<u64, u64>,
    /// Number of IDs in all runs together.
    free_count: u64,
    /// IDs that were handed out, but that no commit has used yet.
    uncommitted: HashSet<PageId>,
    /// While GC runs, the IDs committed since it began. GC may not have seen
    /// these pages, so it must not free them.
    committed_during_gc: Option<HashSet<PageId>>,
    /// Root pages in use by snapshots and transactions, with the number of uses.
    pins: HashMap<PageId, usize>,
    /// Pages that each restore needs. No branch has them yet.
    protected: Vec<Arc<HashSet<PageId>>>,
    /// How many times pages were retired. A pin knows the count of when it was made.
    retirements: u64,
    /// How many pins were made at each count.
    pins_since: BTreeMap<u64, usize>,
    /// Pages that commits replaced, with the count after each was retired. Only a pin from
    /// before can still have a tree with them. Oldest first.
    retired: VecDeque<(u64, Vec<PageId>)>,
}

/// A root whose pages GC does not free while this, or a clone of it, exists.
#[derive(Clone)]
pub struct PinnedRoot {
    root: Root,
    _pin: Option<Arc<Pin>>,
}

impl Deref for PinnedRoot {
    type Target = Root;

    fn deref(&self) -> &Root {
        &self.root
    }
}

struct Pin {
    space: Space,
    page: PageId,
    /// `State::retirements` when it was made.
    since: u64,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut state = self.space.lock();
        if let Some(count) = state.pins.get_mut(&self.page) {
            *count -= 1;
            if *count == 0 {
                state.pins.remove(&self.page);
            }
        }
        if let Some(count) = state.pins_since.get_mut(&self.since) {
            *count -= 1;
            if *count == 0 {
                state.pins_since.remove(&self.since);
            }
        }
    }
}

/// Pages that no GC frees while this exists, and neither one that runs when it is dropped.
pub struct Protected {
    space: Space,
    pages: Arc<HashSet<PageId>>,
}

impl Drop for Protected {
    fn drop(&mut self) {
        let mut state = self.space.lock();
        let is_other = |pages: &Arc<_>| !Arc::ptr_eq(pages, &self.pages);
        state.protected.retain(is_other);
        // It may have looked at the branches before one of them got these pages.
        if let Some(committed) = &mut state.committed_during_gc {
            committed.extend(self.pages.iter());
        }
    }
}

/// A GC in progress. Dropping it cancels the GC, which frees nothing.
pub struct Gc {
    /// Root pages of every tree that must be kept.
    pub roots: Vec<PageId>,
    space: Space,
}

impl Drop for Gc {
    fn drop(&mut self) {
        self.space.lock().committed_during_gc = None;
    }
}

impl Space {
    /// IDs from `first` to `next` start out as in use.
    pub fn new(first: u64, next: u64) -> Self {
        Self::create(first, next, true)
    }

    /// Hands out every ID only once: freed or released ones are never used again. GC must
    /// be told which pages exist (see [`Self::dead`]), and `used` means nothing.
    pub fn without_reuse(next: u64) -> Self {
        Self::create(0, next, false)
    }

    fn create(first: u64, next: u64, reuse: bool) -> Self {
        Self(Arc::new(Mutex::new(State {
            reuse,
            first,
            next,
            free: BTreeMap::new(),
            free_count: 0,
            uncommitted: HashSet::new(),
            committed_during_gc: None,
            pins: HashMap::new(),
            protected: Vec::new(),
            retirements: 0,
            pins_since: BTreeMap::new(),
            retired: VecDeque::new(),
        })))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // No method can panic halfway through a change, so the state is valid.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn next(&self) -> u64 {
        self.lock().next
    }

    /// Returns how many IDs are not free.
    pub fn used(&self) -> u64 {
        let state = self.lock();
        state.next - state.first - state.free_count
    }

    /// See `PageStore::allocate`.
    pub fn allocate(&self, runs: &[u64]) -> Vec<PageId> {
        let mut state = self.lock();
        runs.iter().map(|count| state.allocate(*count)).collect()
    }

    /// Checks that the commit only writes IDs reserved for it, and that its
    /// root exists.
    pub fn validate(&self, commit: &Commit) -> Result<()> {
        let state = self.lock();
        let mut new_ids = HashSet::new();
        for (id, _) in &commit.pages {
            if !state.uncommitted.contains(id) || !new_ids.insert(*id) {
                return Err(Error::InvalidCommit("page ID is not reserved"));
            }
        }
        match commit.root {
            Some(id) if !new_ids.contains(&id) && !state.is_stored(id) => {
                Err(Error::InvalidCommit("root page does not exist"))
            }
            _ => Ok(()),
        }
    }

    /// Records that a commit uses these IDs. This must be called after the new
    /// root is visible, so that a GC beginning in between finds the pages.
    pub fn committed(&self, ids: impl Iterator<Item = PageId>) {
        let mut state = self.lock();
        for id in ids {
            state.uncommitted.remove(&id);
            if let Some(committed) = &mut state.committed_during_gc {
                committed.insert(id);
            }
        }
    }

    /// Takes back IDs of a commit that was rejected before it wrote anything.
    pub fn release(&self, ids: impl Iterator<Item = PageId>) {
        let mut state = self.lock();
        for id in ids {
            if state.uncommitted.remove(&id) && state.reuse {
                state.free.insert(id.0, 1);
                state.free_count += 1;
            }
        }
    }

    /// The caller must prevent `root` from changing until this returns.
    pub fn pin(&self, root: Root) -> PinnedRoot {
        let pin = root.page.map(|page| {
            let mut state = self.lock();
            *state.pins.entry(page).or_default() += 1;
            let since = state.retirements;
            *state.pins_since.entry(since).or_default() += 1;
            let space = self.clone();
            Arc::new(Pin { space, page, since })
        });
        PinnedRoot { root, _pin: pin }
    }

    /// Keeps pages that need not exist yet, unlike [`Self::pin`], whose tree a GC reads.
    pub fn protect(&self, pages: HashSet<PageId>) -> Protected {
        let pages = Arc::new(pages);
        self.lock().protected.push(pages.clone());
        let space = self.clone();
        Protected { space, pages }
    }

    /// Takes pages that commits replaced, and that no root has any more which can still be
    /// pinned: not that of any branch, and none that a crash or a lost disk can bring back. So
    /// only a root that is pinned now can have them, and [`Self::take_retired`] gives them back
    /// once those pins are gone.
    ///
    /// The caller must prevent a pin of an older root from this call on, as for [`Self::pin`].
    pub fn retire(&self, pages: Vec<PageId>) {
        if pages.is_empty() {
            return;
        }
        let mut state = self.lock();
        state.retirements += 1;
        let count = state.retirements;
        state.retired.push_back((count, pages));
    }

    /// Returns the retired pages that no pin can need any more, and forgets them. None while
    /// a GC runs, which may still read a root whose pin is gone by now.
    pub fn take_retired(&self) -> Vec<PageId> {
        let mut state = self.lock();
        if state.committed_during_gc.is_some() {
            return Vec::new();
        }
        let oldest_pin = state.pins_since.keys().next().copied();
        let mut pages = Vec::new();
        while let Some((count, _)) = state.retired.front()
            && oldest_pin.is_none_or(|since| since >= *count)
        {
            let (_, retired) = state.retired.pop_front().expect("it has a first");
            pages.extend(retired);
        }
        pages
    }

    /// Forgets the retired pages without giving them back, as a tree can have them again:
    /// a restore brings back old roots. Only a GC finds them then.
    pub fn keep_retired(&self) {
        self.lock().retired.clear();
    }

    /// Begins a GC that keeps pinned roots. The caller must add the roots of
    /// branches, and prevent those from changing until it has.
    pub fn begin_gc(&self) -> Result<Gc> {
        let mut state = self.lock();
        if state.committed_during_gc.is_some() {
            return Err(Error::GcRunning);
        }
        state.committed_during_gc = Some(HashSet::new());
        // Sorted, so that GC reads pages in the same order every time, and a simulation with
        // the same seed runs the same way.
        let mut roots: Vec<_> = state.pins.keys().copied().collect();
        roots.sort_unstable();
        Ok(Gc {
            roots,
            space: self.clone(),
        })
    }

    /// Frees every page that is not in `live`, and returns how many that were.
    pub fn finish_gc(&self, _gc: Gc, live: &HashSet<PageId>) -> u64 {
        let mut state = self.lock();
        let before = state.free_count;
        let mut free = BTreeMap::new();
        let mut run_start = None;
        for id in state.first..=state.next {
            let is_free = id < state.next && !state.must_keep(PageId(id), live);
            match (is_free, run_start) {
                (true, None) => run_start = Some(id),
                (false, Some(start)) => {
                    free.insert(start, id - start);
                    run_start = None;
                }
                _ => {}
            }
        }
        state.free = free;
        state.free_count = state.free.values().sum();
        state.free_count - before
        // `state` is unlocked before `_gc` is dropped, which locks it again.
    }

    /// For a space without reuse: returns those of `stored` that GC may forget, which are
    /// neither live, nor reserved for a commit, nor committed since the GC began.
    pub fn dead(
        &self,
        _gc: Gc,
        live: &HashSet<PageId>,
        stored: impl Iterator<Item = PageId>,
    ) -> Vec<PageId> {
        let state = self.lock();
        assert!(!state.reuse, "a space with reuse frees in finish_gc");
        stored.filter(|id| !state.must_keep(*id, live)).collect()
        // `state` is unlocked before `_gc` is dropped, which locks it again.
    }

    /// Whether a pinned root is among `pages`, or a GC runs, which may still read a root whose
    /// pin is gone by now.
    pub fn may_need<T>(&self, pages: &HashMap<PageId, T>) -> bool {
        let state = self.lock();
        state.committed_during_gc.is_some() || state.pins.keys().any(|id| pages.contains_key(id))
    }

    pub fn free_ids(&self) -> Vec<PageId> {
        let state = self.lock();
        let runs = state.free.iter();
        runs.flat_map(|(start, count)| (*start..start + count).map(PageId))
            .collect()
    }
}

impl State {
    /// Uses the first free run that is long enough, or else new IDs.
    fn allocate(&mut self, count: u64) -> PageId {
        let run = self.free.iter().find(|(_, length)| **length >= count);
        let first = match run.map(|(start, length)| (*start, *length)) {
            Some((start, length)) => {
                self.free.remove(&start);
                self.free_count -= count;
                if length > count {
                    self.free.insert(start + count, length - count);
                }
                start
            }
            None => {
                self.next += count;
                self.next - count
            }
        };
        self.uncommitted.extend((first..first + count).map(PageId));
        PageId(first)
    }

    /// Returns whether a commit has stored this page, and it is not free.
    fn is_stored(&self, id: PageId) -> bool {
        let run = self.free.range(..=id.0).next_back();
        let is_free = run.is_some_and(|(start, count)| id.0 < start + count);
        (self.first..self.next).contains(&id.0) && !is_free && !self.uncommitted.contains(&id)
    }

    fn must_keep(&self, id: PageId, live: &HashSet<PageId>) -> bool {
        let committed = self.committed_during_gc.as_ref();
        live.contains(&id)
            || self.uncommitted.contains(&id)
            || self.protected.iter().any(|pages| pages.contains(&id))
            || committed.is_some_and(|committed| committed.contains(&id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(ids: &[u64]) -> Vec<PageId> {
        ids.iter().copied().map(PageId).collect()
    }

    fn gc(space: &Space, live: &[u64]) -> u64 {
        let gc = space.begin_gc().unwrap();
        space.finish_gc(gc, &ids(live).into_iter().collect())
    }

    #[test]
    fn free_runs_are_reused_when_long_enough() {
        let space = Space::new(2, 2);
        assert_eq!(space.allocate(&[3, 1, 6]), ids(&[2, 5, 6]));
        space.committed((2..12).map(PageId));

        // Leaves 3-4 and 7-11 free.
        assert_eq!(gc(&space, &[2, 5, 6]), 7);
        assert_eq!(space.allocate(&[3]), ids(&[7]));
        assert_eq!(space.allocate(&[1, 2, 1]), ids(&[3, 10, 4]));
        assert_eq!(space.allocate(&[1]), ids(&[12]));
    }

    #[test]
    fn gc_keeps_ids_reserved_for_a_commit() {
        let space = Space::new(0, 0);
        space.allocate(&[2]);
        assert_eq!(gc(&space, &[]), 0);
        space.committed([PageId(0)].into_iter());
        assert_eq!(gc(&space, &[]), 1);
        assert_eq!(space.allocate(&[1, 1]), ids(&[0, 2]));
    }

    #[test]
    fn released_ids_are_reused_but_only_once() {
        let space = Space::new(0, 0);
        space.allocate(&[2]);
        space.release([PageId(0), PageId(0)].into_iter());
        assert_eq!(space.allocate(&[1, 1]), ids(&[0, 2]));
    }

    #[test]
    fn without_reuse_ids_are_never_handed_out_again() {
        let space = Space::without_reuse(5);
        assert_eq!(space.allocate(&[2, 1]), ids(&[5, 7]));
        space.release([PageId(7)].into_iter());
        space.committed([PageId(5)].into_iter());
        let gc = space.begin_gc().unwrap();
        // 6 is still reserved, so it is kept.
        let dead = space.dead(gc, &HashSet::new(), ids(&[1, 5, 6]).into_iter());
        assert_eq!(dead, ids(&[1, 5]));
        assert_eq!(space.allocate(&[1, 1]), ids(&[8, 9]));
    }

    fn root(page: u64) -> Root {
        Root {
            version: crate::store::Version(0),
            page: Some(PageId(page)),
        }
    }

    #[test]
    fn retired_pages_wait_for_the_pins_from_before() {
        let space = Space::without_reuse(10);
        let before = space.pin(root(1));
        let same = before.clone();
        space.retire(ids(&[2, 3]));
        // It can only have pinned a root without them.
        let after = space.pin(root(4));
        space.retire(ids(&[5]));
        assert_eq!(space.take_retired(), ids(&[]));
        drop(before);
        assert_eq!(space.take_retired(), ids(&[]));
        drop(same);
        // Those of the second wait for the pin between the two.
        assert_eq!(space.take_retired(), ids(&[2, 3]));
        drop(after);
        assert_eq!(space.take_retired(), ids(&[5]));
        assert_eq!(space.take_retired(), ids(&[]));
    }

    #[test]
    fn retired_pages_wait_for_a_gc_and_can_be_kept() {
        let space = Space::without_reuse(10);
        space.retire(ids(&[2]));
        let gc = space.begin_gc().unwrap();
        assert_eq!(space.take_retired(), ids(&[]));
        drop(gc);
        assert_eq!(space.take_retired(), ids(&[2]));
        space.retire(ids(&[3]));
        space.keep_retired();
        assert_eq!(space.take_retired(), ids(&[]));
    }

    #[test]
    fn only_one_gc_runs_at_a_time() {
        let space = Space::new(0, 0);
        let gc = space.begin_gc().unwrap();
        assert!(matches!(space.begin_gc(), Err(Error::GcRunning)));
        drop(gc);
        assert!(space.begin_gc().is_ok());
    }
}
