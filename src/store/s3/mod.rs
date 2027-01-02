//! A store in S3, or in anything else with an [`ObjectStore`]. The design is in `docs/internals/03-segments.md`.
//!
//! Every change is a segment, which is created with `If-None-Match`, so that one request is
//! its commit point. Changes take turns, and only one request to create a segment is on its
//! way at a time. `Database` already saves waiting commits of a branch together.
//!
//! When it is not known whether a segment arrived, because the request failed or its future
//! was dropped, the change is "unsure", and fails with [`Error::CommitUnknown`]. The next
//! change first sends exactly the same bytes again: if they are there then, from either
//! request, the change is saved. Asking only whether the segment exists would not do, as the
//! first request could still arrive after. So unlike with the file store, a change whose
//! commit failed with `CommitUnknown` is saved once the next change is. If that next change
//! cannot send it, it fails with `Error::Io` without having sent itself.
//!
//! With [`Durability::Local`], a change is safe once it is in a log on a local disk, and
//! `flush` writes what the log has into one segment. See `log.rs`.
//!
//! Reclaim deletes segments that died longer ago than the retention, once a checkpoint covers
//! them. Then the place of a deleted segment is free again, and a writer that was away for
//! longer than the retention, such as one that was paused, could create a segment there that
//! nobody reads. So after half of the retention without proof that it is still the newest
//! writer, a writer checks that no checkpoint is newer than its segment (see `contact`).

mod checkpoint;
pub(in crate::store) mod disk;
mod disk_cache;
mod encoding;
mod headers;
mod log;
mod log_pages;
mod restore;
mod segment;
#[cfg(test)]
pub(crate) mod sim;
#[cfg(test)]
mod tests;
mod turn;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    hash::{BuildHasher, Hasher, RandomState},
    io,
    path::PathBuf,
    sync::{
        Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use checkpoint::{Checkpoint, Location, SegmentInfo};
use disk::Disk;
use encoding::DatabaseId;
use headers::{Headers, read_header};
use log::{Entry, History, Log, LogPage, LoggedState};
use segment::SegmentHeader;
use turn::Turns;

use super::{
    Commit, Error, Gc, MAIN_BRANCH, ObjectStore, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot,
    Put, Restore, Result, Root, Version, Written, space::Space,
};
pub use disk_cache::{DiskCache, PIECE};

/// IDs start here, so that no page has ID 0.
const FIRST_PAGE_ID: u64 = 1;

/// Opening reads the segments after the newest checkpoint, so it reads at most this many.
const CHECKPOINT_EVERY: u64 = 100;

/// Without a GC, a compaction runs once this many times as many pages were forgotten as it
/// moves. With 1, it would move a page for every page that is forgotten, in a segment of its
/// own each time. The segments that wait longer are emptier when their turn comes, so each page
/// that is moved frees more. In `bench/src/bin/gc.rs`, this is about as often as a GC compacted
/// before it became rare.
const FORGOTTEN_FOR_A_COMPACTION: u64 = 4;

/// How many entries of the page map are looked at before the lock is given up for a moment.
#[cfg(not(test))]
const SCAN_PAGES: usize = 1 << 16;

/// Few, so that every test and simulation looks at the map in several parts.
#[cfg(test)]
const SCAN_PAGES: usize = 3;

fn segment_key(sequence: u64) -> String {
    format!("segment/{sequence:020}")
}

/// The local log of the flush that wrote segment `sequence`: every change after the segment
/// before, one by one.
fn log_key(sequence: u64) -> String {
    format!("log/{sequence:020}")
}

fn log_sequence(key: &str) -> Option<u64> {
    key.strip_prefix("log/")?.parse().ok()
}

fn checkpoint_key(sequence: u64) -> String {
    format!("checkpoint/{sequence:020}")
}

/// Of a checkpoint that is read on top of the full one of segment `base`. The name says the
/// base, so that a list shows which full ones are still needed.
fn checkpoint_on_key(sequence: u64, base: u64) -> String {
    format!("checkpoint/{sequence:020}-{base:020}")
}

/// The sequence of a checkpoint, and that of its base if it is not full.
fn checkpoint_of(key: &str) -> Option<(u64, Option<u64>)> {
    let name = key.strip_prefix("checkpoint/")?;
    match name.split_once('-') {
        Some((sequence, base)) => Some((sequence.parse().ok()?, Some(base.parse().ok()?))),
        None => Some((name.parse().ok()?, None)),
    }
}

/// A checkpoint only has what changed since a full one, unless that is more than one part in
/// this many of the page map. Then a full one is written, which is the base from then on.
/// So a checkpoint of a large database is small as long as little of it changed, and what
/// the full ones cost is little next to the pages that were written for them.
#[cfg(not(test))]
const FULL_CHECKPOINT_PART: usize = 8;

/// So that the tests and simulations, whose databases are small, write both kinds.
#[cfg(test)]
const FULL_CHECKPOINT_PART: usize = 1;

/// Milliseconds since 1970.
fn now() -> u64 {
    #[cfg(test)]
    if let Some(now) = CLOCK.get() {
        return now;
    }
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.map_or(0, |time| time.as_millis() as u64)
}

/// What time it is. In a simulation, that is the time of its clock, so that what depends on time,
/// such as the lease of a message, is the same each time a seed runs.
pub fn time_now() -> SystemTime {
    #[cfg(test)]
    if let Some(now) = CLOCK.get() {
        return UNIX_EPOCH + Duration::from_millis(now);
    }
    SystemTime::now()
}

#[cfg(test)]
thread_local! {
    /// What `now` and `time_now` return on this thread, for tests.
    static CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// How the store keeps its segments tidy.
#[derive(Clone, Debug)]
pub struct S3Options {
    /// A segment with fewer live pages than this, in bytes, is small. Small segments are
    /// merged once they are old enough, and together at least this large.
    pub small_segment_bytes: usize,
    /// Pages that were written recently die soon, so waiting means copying only what stays.
    pub small_segment_age: Duration,
    /// Most bytes that one compaction moves.
    pub compaction_bytes: usize,
    /// How long a segment is kept after its last page died: what a restore can go back to.
    /// It must be longer than any read takes, as a read can find a page where it was before
    /// compaction moved it, so it is at least [`MIN_RETENTION`].
    pub retention: Duration,
    /// A checkpoint is written after this many segments.
    pub checkpoint_every: u64,
    /// Where pieces of segments are kept, so that reading them again needs no request. One
    /// can be shared by all databases.
    pub disk_cache: Option<DiskCache>,
    pub durability: Durability,
}

/// When a change is safe.
#[derive(Clone, Debug, Default)]
pub enum Durability {
    /// Once its segment is in the objects. Each change is one PUT.
    #[default]
    S3,
    /// Once it is in a log on a local disk, after one sync. [`S3Store::flush`] writes what the
    /// log has into one segment. If the disk is lost, what was not flushed is lost.
    Local(LocalLog),
}

/// What [`S3Store::status`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// Everything in the objects: the segments, with the history that is kept, the checkpoints
    /// and the logs. `None` until [`S3Store::measure`] has listed them.
    pub stored_bytes: Option<u64>,
    /// The pages that are only in the local log, as `flush_size` counts them.
    pub waiting_bytes: u64,
    /// How long ago the oldest change was made that is only in the local log.
    pub waiting_for: Option<Duration>,
    /// When the last flush since the store opened was, in milliseconds since 1970.
    pub last_flush: Option<u64>,
    /// The earliest time that a restore can go back to, in milliseconds since 1970, if it is
    /// known.
    pub oldest_restore: Option<u64>,
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Where the local log is, and when [`S3Store::flush_if_due`] flushes.
#[derive(Clone, Debug)]
pub struct LocalLog {
    /// Shared by all databases of a server, each in a directory of its own.
    pub directory: PathBuf,
    /// Once the oldest change that is not in a segment is this old,
    pub flush_interval: Duration,
    /// or once this many bytes of pages wait.
    pub flush_size: u64,
    /// Once this many bytes of pages wait, a commit first waits for a flush, and fails with
    /// [`Error::FlushLimit`] if that fails. So what only the local disk has, and what one
    /// flush has to send, is never much more than this, however long the storage is away.
    pub flush_limit: u64,
    /// Tests can use a disk that fails.
    #[cfg(test)]
    pub fake_disk: Option<disk::fake::FakeDisk>,
}

impl LocalLog {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            flush_interval: Duration::from_secs(10),
            flush_size: 16 << 20,
            flush_limit: 256 << 20,
            #[cfg(test)]
            fake_disk: None,
        }
    }

    fn disk(&self) -> Disk {
        Disk {
            #[cfg(test)]
            fake: self.fake_disk.clone(),
        }
    }
}

/// While a flush has failed less than this long ago, a commit that finds the log full fails
/// at once, and does not ask the storage again.
const ASK_AGAIN: Duration = Duration::from_secs(5);

/// A read that takes longer is very unlikely.
pub const MIN_RETENTION: Duration = Duration::from_secs(5 * 60);

impl S3Options {
    /// Fails for settings that would not be safe.
    pub fn check(&self) -> Result<()> {
        if self.retention < MIN_RETENTION {
            let retention = self.retention.as_secs();
            return Err(Error::InvalidSetting(format!(
                "the retention must be at least 5 minutes, as a read can still need a segment \
                 that long after it died, not {retention} seconds"
            )));
        }
        if self.checkpoint_every == 0 {
            let reason = "a checkpoint must be written after at least one segment";
            return Err(Error::InvalidSetting(reason.to_owned()));
        }
        if let Durability::Local(log) = &self.durability
            && log.flush_limit < log.flush_size
        {
            let reason = "the flush limit must be at least the flush size, as a commit waits \
                          for a flush once that much waits";
            return Err(Error::InvalidSetting(reason.to_owned()));
        }
        Ok(())
    }
}

impl Default for S3Options {
    fn default() -> Self {
        Self {
            small_segment_bytes: 1 << 20,
            small_segment_age: Duration::from_secs(60 * 60),
            compaction_bytes: 16 << 20,
            retention: Duration::from_secs(60 * 60),
            checkpoint_every: CHECKPOINT_EVERY,
            disk_cache: None,
            durability: Durability::S3,
        }
    }
}

pub struct S3Store<O> {
    objects: O,
    options: S3Options,
    /// Put in every segment that this writes, so that its bytes are its own.
    writer: u64,
    /// Taken by reclaim, so that only one runs, and by a restore, so that none does. Before
    /// `turns`.
    reclaim_turns: Turns,
    /// One checkpoint is written at a time.
    checkpoint_turns: Turns,
    space: Space,
    /// Never locked while waiting for a request.
    state: RwLock<State>,
    /// Taken by whoever writes a segment.
    turns: Turns,
    /// With a local log, taken by whoever writes to it. A flush takes it after `turns`, and
    /// only to begin a new file, so a slow PUT does not hold up changes.
    log_turns: Turns,
    /// Taken by whoever syncs the local log, after `log_turns` if both. A commit syncs without
    /// `log_turns`, so that the next one is written meanwhile.
    sync_turns: Turns,
    /// Locked before `state` if both.
    log: Option<Mutex<Log>>,
    /// The bytes of the logs in the objects, by the segment they belong to. `None` until
    /// `measure` has listed them.
    logs: Mutex<Option<BTreeMap<u64, u64>>>,
    /// Since when no log is missing, in milliseconds since 1970, or 0 if none seems to be.
    /// `measure` finds it out.
    logs_since: AtomicU64,
    /// The bytes of the checkpoints. Those from before this store opened are only known once
    /// `measure` has listed them.
    checkpoint_sizes: Mutex<BTreeMap<u64, u64>>,
    /// The ID of the local log, or 0.
    log_id: u64,
    /// `flush_interval` of the local log in milliseconds, which can change while this is open.
    flush_interval: AtomicU64,
}

struct State {
    database: DatabaseId,
    /// The newest segment.
    sequence: u64,
    /// The log of the writer of the newest segment.
    newest_log: u64,
    /// As of the newest segment. With a local log, `local` has the newest.
    branches: BTreeMap<String, Root>,
    /// The time of the segment that last changed `branches`.
    changed: u64,
    /// Where each page is. The newest record of an ID wins. Sorted, so that whoever has to
    /// look at all of it can do so in parts, and never has the lock for long (see
    /// `S3Store::scan_pages`). A page is only looked up here when no cache has it, and then it
    /// is read from a disk or from the objects, so a slower lookup than by hash does not count.
    pages: BTreeMap<PageId, Location>,
    segments: BTreeMap<u64, Segment>,
    /// The sequence of the newest checkpoint, or 0.
    checkpoint: u64,
    /// The sequences of all checkpoints in the objects.
    checkpoints: BTreeSet<u64>,
    /// For each of `checkpoints` that is not full, the full one that it is read on top of.
    bases: BTreeMap<u64, u64>,
    /// What the next checkpoint leaves to its base, see `Since`.
    since: Since,
    /// When a request that proved this writer to be the newest was sent: one that created a
    /// segment where the next one belongs. Until half of the retention after it, no segment
    /// after this writer's newest one can have been deleted.
    contact: Moment,
    /// Only changed by who has the turn.
    unsure: Option<Unsure>,
    taken_over: bool,
    /// The first file of the local log that no segment has completely, as far as this store
    /// flushed.
    flushed_through: u64,
    /// The segment of that flush. Its log has this number, also if it is uploaded later.
    flushed_at: u64,
    /// The time of the last flush since the store opened, in milliseconds since 1970.
    last_flush: Option<u64>,
    /// When the last flush failed, and why, unless one worked since.
    flush_failed: Option<(Moment, String)>,
    /// What the local log has that no segment has yet.
    local: Option<Local>,
    retired: Retired,
    /// How many pages compaction moved, for tests.
    #[cfg(test)]
    moved: usize,
}

/// The pages that commits replaced, on their way to being forgotten without a GC that reads
/// every tree.
///
/// A commit says which pages of the tree before it the new tree no longer has. Such a page is
/// garbage once no root has it that can still be read:
///
/// 1. No other branch has it. A page that was made after the branches last shared pages is in
///    the tree of one branch only, and IDs only go up, so `own_from` says which those are.
/// 2. The newest segment has a root from after the commit: if the disk is lost, that is the
///    database (see docs/lessons/010-gc-for-the-copy-that-survives.md). So with a local log,
///    the pages wait for the flush that has the commit.
/// 3. No snapshot or transaction from before still reads an older root. [`Space::retire`]
///    waits for those.
///
/// A page that this misses stays until a GC finds it, so every rule here may leave pages out,
/// and none may take one too many. Nothing of this is saved: after opening, it starts again.
struct Retired {
    /// Pages from this ID on are in the tree of one branch only. Older ones can be in several,
    /// so a commit that replaces one says nothing about the other branches.
    own_from: u64,
    /// Replaced by commits that the next flush takes.
    waiting: Vec<PageId>,
    /// Replaced by commits of the flush that is on its way, and of those before it that failed.
    flushing: Vec<PageId>,
    /// Replaced by commits that the newest segment has.
    ready: Vec<PageId>,
    /// The branches share pages in a new way since `S3Store::forget_retired` last ran. Then
    /// a tree can have the pages again that wait in the space.
    is_shared: bool,
    /// How many pages were forgotten since the last compaction that this asked for.
    forgotten: u64,
}

impl Retired {
    /// Nothing is retired until `own_from` is set.
    fn new() -> Self {
        Self {
            own_from: u64::MAX,
            waiting: Vec::new(),
            flushing: Vec::new(),
            ready: Vec::new(),
            is_shared: false,
            forgotten: 0,
        }
    }

    /// Takes what a commit replaced. `is_saved` if the newest segment has the commit.
    fn take(&mut self, replaced: impl IntoIterator<Item = PageId>, is_saved: bool) {
        let own_from = self.own_from;
        let replaced = replaced.into_iter().filter(|id| id.0 >= own_from);
        match is_saved {
            true => self.ready.extend(replaced),
            false => self.waiting.extend(replaced),
        }
    }

    /// Something else than a commit gave a branch a root: a new branch, or a restore. Every
    /// page that exists can be in several trees now, also those that a commit replaced. No
    /// page of such a root has this ID or a higher one.
    fn share(&mut self, next_page_id: u64) {
        self.own_from = next_page_id;
        self.waiting.clear();
        self.flushing.clear();
        self.ready.clear();
        self.is_shared = true;
    }
}

/// A segment that is still in the objects.
/// What a checkpoint has to say on top of the full one that is its base.
///
/// A page that was written since the base is in a later segment than the base, so the page map
/// shows it. These two are what it does not show. They are of all the time since the base, as
/// each checkpoint has everything since then. Opening takes them from the newest checkpoint.
#[derive(Default)]
struct Since {
    /// The sequence of the newest full checkpoint, or 0 if there is none.
    base: u64,
    /// The first page ID that the base cannot have, as it was not made yet. While a full
    /// checkpoint is written, already that of the new one: it can have what is forgotten
    /// meanwhile.
    next: u64,
    /// Pages that the base can have and that are not in use any more. Where such a page is
    /// now does not say it: compaction can have moved it to a segment after the base.
    forgotten: BTreeSet<PageId>,
    /// Pages that a restore brought back. They are where they always were, which is in a
    /// segment from before the base, and the base need not have them.
    back: BTreeSet<PageId>,
}

impl Since {
    fn forget(&mut self, id: PageId) {
        self.back.remove(&id);
        if id.0 < self.next {
            self.forgotten.insert(id);
        }
    }

    fn bring_back(&mut self, id: PageId) {
        self.forgotten.remove(&id);
        self.back.insert(id);
    }

    /// Whether a checkpoint on top of the base has to say where this page is.
    fn has_moved(&self, id: PageId, location: Location) -> bool {
        location.segment > self.base || self.back.contains(&id)
    }
}

struct Segment {
    info: SegmentInfo,
    /// How many of its pages the page map has. Not saved, as the page map says it.
    live: u32,
}

/// A change whose segment was sent, but which may not have arrived.
struct Unsure {
    header: SegmentHeader,
    bytes: Vec<u8>,
    kind: Kind,
}

/// What a segment does.
enum Kind {
    /// Changes branches, or writes new pages.
    Change,
    /// A commit without a local log, with what it replaced (see `Commit::replaced`).
    Commit(Vec<PageId>),
    /// Moves pages. One that GC forgets meanwhile stays forgotten.
    Moved,
    /// Brings pages back that a restore needs. They are in the page map already, unless GC
    /// forgot them again, and then they stay forgotten.
    Restored,
    /// Writes what the local log has, up to the file with this number.
    Flush { through: u64 },
}

/// What a flush took from the local log.
struct Taken {
    ids: Vec<PageId>,
    pages: Vec<LogPage>,
    branches: BTreeMap<String, Root>,
    /// The files of the log before this one are not needed after the flush.
    through: u64,
    time: u64,
}

/// The changes in the local log that are not in a segment yet.
struct Local {
    /// After all of them.
    branches: BTreeMap<String, Root>,
    /// Their pages, which are read from the log.
    pages: HashMap<PageId, LogPage>,
    /// Those of `pages` that only one branch can have: they were made by a commit since the
    /// last flush began, and nothing but commits came after it.
    fresh: HashSet<PageId>,
    /// Those of `pages` that no branch has any more. The next flush leaves them out.
    replaced: HashSet<PageId>,
    /// The pages that each flush left out, while a snapshot or a transaction can still need
    /// them. After a restart there is none.
    left_out: Vec<HashMap<PageId, LogPage>>,
    /// Something else than a commit came since the last flush began, such as a restore. Then
    /// the log can have states with old pages that no branch of the newest segment has. GC
    /// must not forget those before the next segment, or a restore to such a state would not
    /// find them: it takes the pages as they were at the segment before.
    has_other_changes: bool,
    /// The same for the flush that is on its way, and those before it that failed.
    is_flushing_other_changes: bool,
    /// The branches that a flush took, until its segment has arrived. GC must know them from the
    /// moment on that they are taken: a commit can replace them before there is a segment to
    /// send (see docs/lessons/036-between-taking-and-telling.md).
    flushing: Option<BTreeMap<String, Root>>,
    /// When the oldest of them that the next flush takes was made.
    since: Option<Moment>,
    /// When the oldest was made that a flush took which is not known to have arrived.
    flushing_since: Option<Moment>,
    /// Writing to the log failed. What it has is unknown, so it is not written to any more.
    failed: bool,
    /// The commits that are written to the log and not synced, oldest first. They do not count
    /// yet: no transaction begins with them, and a crash can lose them. Only the next commit
    /// builds on them, and it is synced after them.
    unsynced: VecDeque<Unsynced>,
    /// Where their pages are.
    unsynced_pages: HashMap<PageId, LogPage>,
    /// How many commits were written like that, and up to which one they are synced.
    written: u64,
    synced: u64,
}

/// A commit that is in the local log, before the sync that makes it count.
struct Unsynced {
    /// Counted from 1.
    number: u64,
    /// After it.
    branches: BTreeMap<String, Root>,
    pages: Vec<(PageId, LogPage)>,
    /// See `Commit::replaced`.
    replaced: Vec<PageId>,
}

impl Local {
    fn new(branches: BTreeMap<String, Root>) -> Self {
        Self {
            branches,
            pages: HashMap::new(),
            fresh: HashSet::new(),
            replaced: HashSet::new(),
            left_out: Vec::new(),
            has_other_changes: false,
            is_flushing_other_changes: false,
            flushing: None,
            since: None,
            flushing_since: None,
            failed: false,
            unsynced: VecDeque::new(),
            unsynced_pages: HashMap::new(),
            written: 0,
            synced: 0,
        }
    }

    /// Takes the commits up to this one, which are synced now. Returns their pages, and what
    /// they replaced that is not left out of the next flush.
    fn take_synced(&mut self, through: u64) -> (Vec<PageId>, Vec<PageId>) {
        let (mut ids, mut replaced) = (Vec::new(), Vec::new());
        while self
            .unsynced
            .front()
            .is_some_and(|change| change.number <= through)
        {
            let change = self.unsynced.pop_front().expect("it has a first");
            for (id, _) in &change.pages {
                self.unsynced_pages.remove(id);
                ids.push(*id);
            }
            self.branches = change.branches;
            replaced.extend(self.add(change.pages, Some(&change.replaced)));
            self.since.get_or_insert_with(Moment::now);
        }
        self.synced = self.synced.max(through);
        (ids, replaced)
    }

    /// Also of the pages that the next flush leaves out, so that they do not make the flushes
    /// fewer: a restore replays what came after one.
    fn bytes(&self) -> u64 {
        (self.pages.len() * PAGE_SIZE) as u64
    }

    fn page(&self, id: PageId) -> Option<&LogPage> {
        let mut left_out = self.left_out.iter();
        let page = self.pages.get(&id);
        let page = page.or_else(|| left_out.find_map(|pages| pages.get(&id)));
        // The transaction that builds on a commit reads its pages before it is synced.
        page.or_else(|| self.unsynced_pages.get(&id))
    }

    fn page_count(&self) -> usize {
        self.pages.len() + self.left_out.iter().map(HashMap::len).sum::<usize>()
    }

    fn page_ids(&self) -> impl Iterator<Item = &PageId> {
        let left_out = self.left_out.iter().flat_map(HashMap::keys);
        self.pages.keys().chain(left_out)
    }

    /// Takes the pages of a change. `replaced` is `None` if it was not a commit. Returns those
    /// of `replaced` that a flush has taken before, or a segment has: the next flush cannot
    /// leave them out.
    fn add(&mut self, pages: Vec<(PageId, LogPage)>, replaced: Option<&[PageId]>) -> Vec<PageId> {
        let mut others = Vec::new();
        let Some(replaced) = replaced else {
            // A new branch can have any page of an older one from now on.
            self.fresh.clear();
            self.has_other_changes = true;
            for (id, page) in pages {
                // A restore can bring back what a flush left out.
                for left_out in &mut self.left_out {
                    left_out.remove(&id);
                }
                self.replaced.remove(&id);
                self.pages.insert(id, page);
            }
            return others;
        };
        for id in replaced {
            match self.fresh.remove(id) {
                true => drop(self.replaced.insert(*id)),
                false => others.push(*id),
            }
        }
        self.fresh.extend(pages.iter().map(|(id, _)| *id));
        self.pages.extend(pages);
        others
    }

    /// Takes the next state that a log has.
    fn replay(&mut self, logged: LoggedState) {
        self.branches = logged.branches;
        match logged.change {
            // What it replaced is left to a GC: `Retired` starts again after opening.
            Some(change) => drop(self.add(change.pages, change.replaced.as_deref())),
            // A flush began here.
            None => self.fresh.clear(),
        }
    }

    /// Sets the pages aside that no branch has any more. What is left is for the flush that
    /// begins, so none of it can be left out after that.
    fn leave_out_replaced(&mut self) {
        self.fresh.clear();
        // GC can have forgotten some already.
        let replaced = self.replaced.drain();
        let left_out = replaced.filter_map(|id| Some((id, self.pages.remove(&id)?)));
        self.left_out.push(left_out.collect());
    }

    /// Forgets the pages that a flush left out once nothing can need them, as they keep a file
    /// of the log open that is deleted already.
    ///
    /// Whatever still needs one has pinned an old root that has it in its tree. The commit that
    /// made that root came after the page was made, and before it was replaced, and the next
    /// commit replaced the root. Between those two there was no flush and nothing but commits,
    /// or the page would not have been left out. So the root was left out too, by the same
    /// flush. No new pin can come to it, as no branch has it.
    fn forget_left_out(&mut self, space: &Space) {
        self.left_out.retain(|pages| space.may_need(pages));
    }
}

impl State {
    /// The newest branches: those of the log, or of the newest segment.
    fn current(&self) -> &BTreeMap<String, Root> {
        self.local
            .as_ref()
            .map_or(&self.branches, |local| &local.branches)
    }

    /// With the commits that are written to the log and not synced: what the next commit
    /// builds on.
    fn newest(&self) -> &BTreeMap<String, Root> {
        let unsynced = self.local.as_ref().and_then(|local| local.unsynced.back());
        unsynced.map_or_else(|| self.current(), |change| &change.branches)
    }

    fn newest_root(&self, branch: &str) -> Result<Root> {
        self.newest()
            .get(branch)
            .copied()
            .ok_or_else(|| Error::BranchNotFound(branch.to_owned()))
    }

    fn has_page(&self, id: PageId) -> bool {
        let in_log = |local: &Local| local.page(id).is_some();
        self.pages.contains_key(&id) || self.local.as_ref().is_some_and(in_log)
    }

    /// Whether a segment has the page, or the next flush writes it.
    fn is_kept(&self, id: PageId) -> bool {
        let will_be =
            |local: &Local| local.pages.contains_key(&id) && !local.replaced.contains(&id);
        self.pages.contains_key(&id) || self.local.as_ref().is_some_and(will_be)
    }

    fn root(&self, branch: &str) -> Result<Root> {
        self.current()
            .get(branch)
            .copied()
            .ok_or_else(|| Error::BranchNotFound(branch.to_owned()))
    }

    /// Takes what a segment has, after the ones before it. A page that GC forgot meanwhile
    /// stays forgotten, if the segment moved it or flushed it.
    fn apply(&mut self, header: &SegmentHeader, header_length: usize, kind: &Kind) {
        let sequence = header.sequence;
        match kind {
            // A root that another branch had, or that a restore brought back. A restore has
            // said so before, when it brought back the pages.
            Kind::Change if self.branches != header.branches => {
                self.retired.share(header.next_page_id);
            }
            Kind::Commit(replaced) => self.retired.take(replaced.iter().copied(), true),
            Kind::Flush { .. } => {
                let flushed = std::mem::take(&mut self.retired.flushing);
                self.retired.ready.extend(flushed);
            }
            Kind::Change | Kind::Moved | Kind::Restored => {}
        }
        let mut live = 0;
        for (id, location) in header.places() {
            let known = match kind {
                Kind::Change | Kind::Commit(_) | Kind::Restored => true,
                Kind::Moved => self.pages.contains_key(&id),
                Kind::Flush { .. } => {
                    let local = self.local.as_mut().expect("a log to flush");
                    local.pages.remove(&id).is_some()
                }
            };
            if !known {
                continue;
            }
            if let Some(old) = self.pages.insert(id, location) {
                self.lose(old.segment, sequence);
            }
            live += 1;
            #[cfg(test)]
            if matches!(kind, Kind::Moved) {
                self.moved += 1;
            }
        }
        let info = SegmentInfo {
            sequence,
            time: header.time,
            page_count: header.pages.len() as u32,
            header_length: header_length as u32,
            pages_length: header.pages_length(),
            // One without live pages, such as one that only changed branches, is dead at once.
            died_at: (live == 0).then_some(sequence),
        };
        self.segments.insert(sequence, Segment { info, live });
        for (id, location) in &header.restored {
            // When opening, one whose segment was deleted was garbage since.
            let is_needed = match kind {
                Kind::Restored => self.pages.contains_key(id),
                _ => self.segments.contains_key(&location.segment),
            };
            if is_needed {
                self.bring_back(*id, *location, sequence);
            }
        }
        if let (Kind::Flush { .. }, Some(local)) = (kind, &mut self.local) {
            local.is_flushing_other_changes = false;
            local.flushing = None;
            local.flushing_since = None;
            self.last_flush = Some(header.time);
        }
        if self.branches != header.branches {
            self.branches = header.branches.clone();
            self.changed = header.time;
        }
        self.sequence = sequence;
        self.newest_log = header.log;
    }

    /// GC found these pages dead.
    fn forget(&mut self, ids: &[PageId]) {
        // A checkpoint of the newest segment can already be on its way, without this. The
        // next one is certainly made after it.
        let at = self.sequence + 1;
        for id in ids {
            if let Some(location) = self.pages.remove(id) {
                self.since.forget(*id);
                self.lose(location.segment, at);
            } else if let Some(local) = &mut self.local {
                local.pages.remove(id);
                for pages in &mut local.left_out {
                    pages.remove(id);
                }
            }
        }
    }

    /// When the segment that made others dead was written, or `None` if it was deleted,
    /// which it only is once it died longer ago than the retention.
    fn time_of(&self, sequence: u64) -> Option<u64> {
        self.segments
            .get(&sequence)
            .map(|segment| segment.info.time)
    }

    /// Whether segment `sequence`, which is dead, died at or before `before`, in milliseconds.
    fn died_before(&self, segment: &Segment, before: u64) -> bool {
        let Some(died_at) = segment.info.died_at else {
            return false;
        };
        self.time_of(died_at).is_none_or(|time| time <= before)
    }

    /// The segments and checkpoints that reclaim may delete.
    ///
    /// A restore to `before` or later starts from the newest checkpoint that is not after
    /// `before`, or from a later one. So the checkpoints before that one are not needed, and
    /// neither are segments that had died by then, as that checkpoint has no page of them.
    /// All segments after it are kept, also those without pages, as they can be the only ones
    /// that know the branches of their time.
    fn to_reclaim(&self, before: u64) -> (Vec<u64>, Vec<u64>) {
        // Those after the newest that is old enough. A checkpoint is as old as its segment.
        let is_old = |sequence: &u64| self.time_of(*sequence).is_none_or(|time| time <= before);
        let needed = self
            .checkpoints
            .iter()
            .rev()
            .find(|sequence| is_old(sequence));
        let needed = needed.map_or(0, |sequence| (*sequence).min(self.checkpoint));
        // But the full one that it is read on top of. Nothing else is: every checkpoint has
        // everything since its base.
        let base = self.bases.get(&needed);
        let earlier = self.checkpoints.range(..needed).copied();
        let checkpoints = earlier.filter(|sequence| Some(sequence) != base).collect();
        let segments = self.segments.iter().filter(|(_, segment)| {
            let died_at = segment.info.died_at;
            died_at.is_some_and(|died_at| died_at <= needed) && self.died_before(segment, before)
        });
        let segments = segments.map(|(sequence, _)| *sequence).collect();
        (segments, checkpoints)
    }

    /// One page of `segment` is no longer live. If it was the last, the segment died at `at`.
    fn lose(&mut self, segment: u64, at: u64) {
        let segment = self
            .segments
            .get_mut(&segment)
            .expect("a page is in a known segment");
        segment.live -= 1;
        if segment.live == 0 {
            segment.info.died_at = Some(at);
        }
    }

    /// The segments to compact: those with less than half of their pages live, and small ones
    /// once there are enough of them.
    fn to_compact(&self, now: u64, options: &S3Options) -> BTreeSet<u64> {
        let budget = (options.compaction_bytes / PAGE_SIZE) as u64;
        let small_pages = (options.small_segment_bytes / PAGE_SIZE) as u64;
        let age = options.small_segment_age.as_millis() as u64;
        let (mut sparse, mut small) = (Vec::new(), Vec::new());
        for (sequence, segment) in &self.segments {
            let live = u64::from(segment.live);
            // The newest is left alone, as what was just written changes soonest.
            if live == 0 || *sequence == self.sequence {
                continue;
            }
            if live * 2 < u64::from(segment.info.page_count) {
                // The emptiest first: the fewest pages to copy for each segment freed.
                sparse.push((
                    live * 1000 / u64::from(segment.info.page_count),
                    *sequence,
                    live,
                ));
            } else if live < small_pages && now.saturating_sub(segment.info.time) >= age {
                small.push((*sequence, live));
            }
        }
        sparse.sort_unstable();
        let mut chosen = BTreeSet::new();
        let mut left = budget;
        for (_, sequence, live) in sparse {
            if live <= left {
                chosen.insert(sequence);
                left -= live;
            }
        }
        // Small ones only together, so that what they make is not small again.
        if small.iter().map(|(_, live)| live).sum::<u64>() >= small_pages {
            for (sequence, live) in small {
                if live <= left {
                    chosen.insert(sequence);
                    left -= live;
                }
            }
        }
        chosen
    }

    /// Checks that the counts of live pages and `died_at` agree with the page map.
    #[cfg(test)]
    fn check(&self) {
        let mut live: HashMap<u64, u32> = HashMap::new();
        for location in self.pages.values() {
            let segment = &self.segments[&location.segment];
            assert!(
                location.end() <= segment.info.pages_length.into(),
                "a page after the end of its segment"
            );
            *live.entry(location.segment).or_default() += 1;
        }
        if let Some(local) = &self.local {
            let both = local.page_ids().find(|id| self.pages.contains_key(id));
            assert!(both.is_none(), "a page both in a segment and in the log");
        }
        for (sequence, segment) in &self.segments {
            let expected = live.get(sequence).copied().unwrap_or(0);
            assert_eq!(segment.live, expected, "live pages of segment {sequence}");
            assert_eq!(
                segment.info.died_at.is_some(),
                expected == 0,
                "segment {sequence}"
            );
        }
    }
}

/// A time that is still right after the computer was suspended, or its clock was changed.
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    /// Does not count time in suspend, on Linux.
    instant: Instant,
    /// Can be set back. Milliseconds since 1970.
    system: u64,
}

impl Moment {
    pub fn now() -> Self {
        Self {
            instant: Instant::now(),
            system: now(),
        }
    }

    /// The longer of the two, so that neither can make it look shorter than it was.
    pub fn elapsed(&self) -> Duration {
        let system = Duration::from_millis(now().saturating_sub(self.system));
        // In a simulation only its own clock counts, or a slow computer makes other requests.
        #[cfg(test)]
        if CLOCK.get().is_some() {
            return system;
        }
        self.instant.elapsed().max(system)
    }
}

/// Why a change failed.
enum Sent {
    /// It was not saved, and will not be.
    No(Error),
    /// It was sent, and this went wrong, so it may be saved or not.
    Unsure(Error),
}

impl From<Sent> for Error {
    fn from(sent: Sent) -> Self {
        match sent {
            Sent::No(error) | Sent::Unsure(error) => error,
        }
    }
}

/// What a change does: the branches after it, and its new pages.
struct Change {
    branches: BTreeMap<String, Root>,
    pages: Vec<(PageId, Page)>,
    /// See `Commit::made_from`.
    made_from: HashMap<PageId, PageId>,
    /// See `Commit::replaced`. `None` if this is not a commit.
    replaced: Option<Vec<PageId>>,
    /// Only for `Kind::Restored`.
    restored: Vec<(PageId, Location)>,
    kind: Kind,
    /// Then no segment is sent.
    nothing: bool,
}

impl Change {
    fn of(branches: &BTreeMap<String, Root>) -> Self {
        Self {
            branches: branches.clone(),
            pages: Vec::new(),
            made_from: HashMap::new(),
            replaced: None,
            restored: Vec::new(),
            kind: Kind::Change,
            nothing: false,
        }
    }
}

impl<O: ObjectStore> S3Store<O> {
    /// Opens the database in `objects`, or creates it if there is nothing. Then no one else
    /// can change it any more: whoever opens it last has it.
    pub async fn open(objects: O) -> Result<Self> {
        Self::open_with(objects, S3Options::default()).await
    }

    pub async fn open_with(mut objects: O, options: S3Options) -> Result<Self> {
        // Tests reclaim at once, which only works because nothing reads meanwhile.
        #[cfg(not(test))]
        options.check()?;
        // Someone else may create or open it at the same time, and then this starts again.
        let log_id = match &options.durability {
            Durability::Local(local) => log::log_id(&local.disk(), &local.directory)?,
            Durability::S3 => 0,
        };
        for _ in 0..3 {
            let writer = u64::from_le_bytes(random_bytes());
            // What is loaded was the newest at some time after this.
            let started = Moment::now();
            let mut loaded = match load(&objects).await? {
                Some(loaded) => loaded,
                None => match create(&objects, writer, log_id).await? {
                    Some(loaded) => loaded,
                    None => continue,
                },
            };
            loaded.state.contact = started;
            let log = match &options.durability {
                Durability::Local(local) => Some(recover(local, &mut loaded)?),
                Durability::S3 => None,
            };
            // With one branch, every page is in its tree only. With more, nothing says which
            // pages they share, so only those that are made from now on are known to be in one.
            let state = &mut loaded.state;
            let local = state.local.as_ref().map(|local| &local.branches);
            let is_alone = state.branches.len() == 1 && local.is_none_or(|local| local.len() == 1);
            state.retired.own_from = match is_alone {
                true => FIRST_PAGE_ID,
                false => loaded.next_page_id,
            };
            let store = Self {
                objects,
                options: options.clone(),
                writer,
                reclaim_turns: Turns::default(),
                checkpoint_turns: Turns::default(),
                space: Space::without_reuse(loaded.next_page_id),
                state: RwLock::new(loaded.state),
                turns: Turns::default(),
                log_turns: Turns::default(),
                sync_turns: Turns::default(),
                log: log.map(Mutex::new),
                logs: Mutex::new(None),
                logs_since: AtomicU64::new(0),
                checkpoint_sizes: Mutex::default(),
                log_id,
                flush_interval: AtomicU64::new(match &options.durability {
                    Durability::Local(local) => millis(local.flush_interval),
                    Durability::S3 => 0,
                }),
            };
            // A segment that changes nothing, so that an older writer can no longer write.
            let claim = store.segment_change(|state| Ok((unchanged(state), ())));
            match claim.await {
                Err(Sent::No(Error::TakenOver)) => objects = store.objects,
                Err(failed) => return Err(failed.into()),
                Ok(()) => {
                    // What the log had is uploaded now. If that fails, the log still has it.
                    let _ = store.flush().await;
                    return Ok(store);
                }
            }
        }
        Err(Error::TakenOver)
    }

    fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().expect("store lock poisoned")
    }

    fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().expect("store lock poisoned")
    }

    /// The newest segment, for tests.
    #[cfg(test)]
    fn sequence(&self) -> u64 {
        self.state().sequence
    }

    #[cfg(test)]
    pub fn check(&self) {
        self.state().check();
    }

    #[cfg(test)]
    pub fn moved(&self) -> usize {
        self.state().moved
    }

    /// How often a segment had to wait for another one, for tests.
    #[cfg(test)]
    pub fn waits(&self) -> usize {
        self.turns.waits()
    }

    /// Whether the segments have everything that the local log has. Not while a segment is
    /// unsure: if it arrives, the segments have what the log had when it was sent.
    #[cfg(test)]
    fn is_flushed(&self) -> bool {
        let state = self.state();
        let is_empty = |local: &Local| local.pages.is_empty() && local.branches == state.branches;
        state.unsure.is_none() && state.local.as_ref().is_some_and(is_empty)
    }

    /// Makes the next write to the local log fail, for tests.
    #[cfg(test)]
    fn fail_next_log_write(&self) {
        self.log().fail_next = true;
    }

    /// Bytes of pages in the local log that are not in a segment yet, for tests.
    #[cfg(test)]
    fn waiting(&self) -> u64 {
        self.state().local.as_ref().map_or(0, Local::bytes)
    }

    /// How many pages the newest segment has, and how many flushes left pages out that are
    /// still there, for tests.
    #[cfg(test)]
    fn flushed(&self) -> (u32, usize) {
        let state = self.state();
        let left_out = state.local.as_ref().map_or(0, |local| local.left_out.len());
        (state.segments[&state.sequence].info.page_count, left_out)
    }

    /// The segment of the unsure change, for tests.
    #[cfg(test)]
    fn unsure_sequence(&self) -> Option<u64> {
        let state = self.state();
        state.unsure.as_ref().map(|unsure| unsure.header.sequence)
    }

    /// Saves the change that `decide` returns: in the local log if there is one, or else in a
    /// segment. If `decide` fails, nothing is saved.
    async fn change<T>(&self, decide: impl FnOnce(&State) -> Result<(Change, T)>) -> Result<T> {
        if self.log.is_some() {
            return self.log_change(decide).await;
        }
        self.write_segment(decide).await
    }

    /// Waits for the turn, settles an unsure change, and then writes the change that `decide`
    /// returns as a segment.
    async fn write_segment<T>(
        &self,
        decide: impl FnOnce(&State) -> Result<(Change, T)>,
    ) -> Result<T> {
        match self.segment_change(decide).await {
            Err(Sent::Unsure(_)) => Err(Error::CommitUnknown),
            Err(Sent::No(error)) => Err(error),
            Ok(value) => Ok(value),
        }
    }

    /// Fails if the local log cannot be written to.
    fn check_log(&self) -> Result<()> {
        let state = self.state();
        if state.taken_over {
            return Err(Error::TakenOver);
        }
        if state.local.as_ref().is_some_and(|local| local.failed) {
            let reason = "the local log failed, so the database must be opened again";
            return Err(Error::Io(io::Error::other(reason)));
        }
        Ok(())
    }

    /// Writes a commit to the local log without syncing it, and returns its number for
    /// [`Self::sync_log`]. Until then it does not count, but the next commit can be written
    /// after it. So a commit only has the turn while it uses the processor, and one sync
    /// saves all commits that were written before it began.
    async fn write_to_log(&self, branch: &str, commit: Commit) -> Result<(Root, u64)> {
        // Before the turn, which a flush needs to begin.
        if let Err(error) = self.make_room().await {
            self.space.release(commit.pages.iter().map(|(id, _)| *id));
            return Err(error);
        }
        let _turn = self.log_turns.take().await;
        self.check_log()?;
        let (mut change, root) = self.decide_commit(&self.state(), branch, commit)?;
        change.pages.sort_by_key(|(id, _)| *id);
        let next_page_id = self.space.next();
        match self.write_unsynced(change, next_page_id) {
            Ok(number) => Ok((root, number)),
            Err(Error::Io(_)) => {
                self.state_mut().local.as_mut().expect("a log").failed = true;
                // After a sync that runs now, which can still save the commits before this one.
                let _sync = self.sync_turns.take().await;
                self.lose_unsynced();
                Err(Error::CommitUnknown)
            }
            Err(error) => Err(error),
        }
    }

    /// Writes a commit to the local log, and adds it to those that are not synced. Returns its
    /// number. The caller has `log_turns`.
    fn write_unsynced(&self, change: Change, next_page_id: u64) -> Result<u64> {
        // Locked until the state has it, so that a sync never saves a record that the state
        // lacks.
        let mut log = self.log();
        let logged = log.write(&Entry {
            time: now(),
            branches: &change.branches,
            next_page_id,
            pages: &change.pages,
            made_from: &change.made_from,
            replaced: change.replaced.as_deref(),
        })?;
        let mut state = self.state_mut();
        let local = state.local.as_mut().expect("a log");
        local.written += 1;
        let number = local.written;
        let places = logged.iter().map(|(id, page)| (*id, page.clone()));
        local.unsynced_pages.extend(places);
        local.unsynced.push_back(Unsynced {
            number,
            branches: change.branches,
            pages: logged,
            replaced: change.replaced.unwrap_or_default(),
        });
        Ok(number)
    }

    /// Syncs the local log, so that the commit with this number counts, and all before it.
    /// Fails with [`Error::CommitUnknown`] if that cannot be known.
    async fn sync_log(&self, number: u64) -> Result<()> {
        let _turn = self.sync_turns.take().await;
        let is_synced = |state: &State| state.local.as_ref().expect("a log").synced >= number;
        // Another sync saved it while this one waited.
        if is_synced(&self.state()) {
            return Ok(());
        }
        self.sync_written();
        match is_synced(&self.state()) {
            true => Ok(()),
            false => Err(Error::CommitUnknown),
        }
    }

    /// Leaves nothing in the local log that is written and not synced: it counts after this,
    /// or it is lost, and then the log has failed.
    async fn settle_log(&self) {
        let _turn = self.sync_turns.take().await;
        self.sync_written();
    }

    /// Syncs what is written to the local log, and makes it count. If that fails, or the log
    /// failed before, what was not synced is lost. The caller has `sync_turns`.
    fn sync_written(&self) {
        let unsynced = {
            let log = self.log();
            let state = self.state();
            let local = state.local.as_ref().expect("a log");
            let (file, end) = log.unsynced();
            match (local.failed, local.unsynced.is_empty()) {
                (true, _) => None,
                (false, true) => return,
                (false, false) => Some((file, end, local.written)),
            }
        };
        let Some((file, end, through)) = unsynced else {
            return self.lose_unsynced();
        };
        // Without the lock of the log: the next commit is written meanwhile.
        if file.sync_data().is_err() {
            self.state_mut().local.as_mut().expect("a log").failed = true;
            return self.lose_unsynced();
        }
        self.log().synced_to(end);
        let ids = {
            let mut state = self.state_mut();
            let local = state.local.as_mut().expect("a log");
            let (ids, replaced) = local.take_synced(through);
            state.retired.take(replaced, false);
            ids
        };
        // Only after the pages can be found, so that a GC that begins now keeps them.
        self.space.committed(ids.into_iter());
    }

    /// Forgets the commits that were written to the local log and not synced, after it failed.
    /// Whoever waits for one of them gets [`Error::CommitUnknown`]. The caller has `sync_turns`.
    fn lose_unsynced(&self) {
        let mut log = self.log();
        let mut state = self.state_mut();
        let local = state.local.as_mut().expect("a log");
        if !local.unsynced.is_empty() || !log.is_synced() {
            log.lose_unsynced();
        }
        local.unsynced.clear();
        local.unsynced_pages.clear();
    }

    /// Saves a change in the local log.
    async fn log_change<T>(&self, decide: impl FnOnce(&State) -> Result<(Change, T)>) -> Result<T> {
        let _turn = self.log_turns.take().await;
        // `decide` only knows what counts.
        self.settle_log().await;
        self.check_log()?;
        let (mut change, value) = decide(&self.state())?;
        if change.nothing {
            return Ok(value);
        }
        change.pages.sort_by_key(|(id, _)| *id);
        let next_page_id = self.space.next();
        let appended = self.log().append(&Entry {
            time: now(),
            branches: &change.branches,
            next_page_id,
            pages: &change.pages,
            made_from: &change.made_from,
            replaced: change.replaced.as_deref(),
        });
        let logged = match appended {
            Ok(logged) => logged,
            // It may be on the disk or not, so it must not be tried again
            // (see docs/lessons/005-saved-twice.md).
            Err(Error::Io(_)) => {
                let mut state = self.state_mut();
                state.local.as_mut().expect("a log").failed = true;
                return Err(Error::CommitUnknown);
            }
            Err(error) => return Err(error),
        };
        {
            let mut state = self.state_mut();
            let local = state.local.as_mut().expect("a log");
            local.branches = change.branches;
            let replaced = local.add(logged, change.replaced.as_deref());
            local.since.get_or_insert_with(Moment::now);
            match change.replaced {
                Some(_) => state.retired.take(replaced, false),
                None => state.retired.share(self.space.next()),
            }
        }
        // Only after the pages can be found, so that a GC that begins now keeps them.
        self.space.committed(change.pages.iter().map(|(id, _)| *id));
        Ok(value)
    }

    fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        let log = self.log.as_ref().expect("a log");
        log.lock().expect("log lock poisoned")
    }

    fn has_other_changes(&self) -> bool {
        let has = |local: &Local| local.has_other_changes || local.is_flushing_other_changes;
        self.state().local.as_ref().is_some_and(has)
    }

    /// Writes what the local log has into one segment, unless there is nothing. Returns
    /// whether it wrote one. If that fails, the log still has everything.
    pub async fn flush(&self) -> Result<bool> {
        if self.log.is_none() {
            return Ok(false);
        }
        let _turn = self.turns.take().await;
        self.flush_now().await
    }

    /// The caller has the turn. Remembers whether it failed, for the commits that find the
    /// log full.
    async fn flush_now(&self) -> Result<bool> {
        let flushed = async {
            self.settle().await?;
            let Some(taken) = self.take_for_flush().await? else {
                return Ok(false);
            };
            self.send_flush(taken).await?;
            Ok(true)
        };
        let flushed: Result<bool> = flushed.await;
        let failed = flushed.as_ref().err();
        self.state_mut().flush_failed = failed.map(|error| (Moment::now(), error.to_string()));
        flushed
    }

    /// Before a commit is written to the local log: if `flush_limit` bytes of pages wait there,
    /// waits for a flush, and fails if the storage does not take it.
    ///
    /// Without this, a storage that is away for hours leaves hours of commits on one disk, and
    /// then one flush with all of them, which is read into memory as a whole (see
    /// docs/lessons/068-a-size-that-only-a-comment-limited.md). Storage that is only slower
    /// than the commits makes them wait here, so they are as fast as it is.
    async fn make_room(&self) -> Result<()> {
        let Durability::Local(options) = &self.options.durability else {
            return Ok(());
        };
        let limit = options.flush_limit;
        // Whether the log is full, and if the last flush failed, how long ago and why.
        let look = || {
            let state = self.state();
            let waiting = state.local.as_ref().map_or(0, Local::bytes);
            // Then the commit fails anyway, and says that.
            let is_full = waiting >= limit && !state.taken_over;
            let failed = state.flush_failed.as_ref();
            let failed = failed.map(|(at, reason)| (at.elapsed(), reason.clone()));
            (is_full, waiting, failed)
        };
        let refused = |waiting, reason| Error::FlushLimit { waiting, reason };
        let (is_full, waiting, failed) = look();
        if !is_full {
            return Ok(());
        }
        let _turn = match (self.turns.try_take(), failed) {
            (Some(turn), _) => turn,
            // Someone asks the storage now, which can take as long as a request may. Nobody
            // else should wait for that.
            (None, Some((_, reason))) => return Err(refused(waiting, reason)),
            // A flush is on its way.
            (None, None) => self.turns.take().await,
        };
        let (is_full, waiting, failed) = look();
        if !is_full {
            return Ok(());
        }
        if let Some((ago, reason)) = failed
            && ago < ASK_AGAIN
        {
            return Err(refused(waiting, reason));
        }
        match self.flush_now().await {
            Ok(_) => Ok(()),
            Err(Error::TakenOver) => Err(Error::TakenOver),
            Err(error) => Err(refused(waiting, error.to_string())),
        }
    }

    /// Returns `None` if there is nothing to flush. The caller has the turn.
    async fn take_for_flush(&self) -> Result<Option<Taken>> {
        let _log_turn = self.log_turns.take().await;
        // A commit that is written and not synced is not in the state yet, and it must not be
        // in a file of the log before the one that begins here.
        self.settle_log().await;
        // What is changed after this is not in it.
        let time = now();
        let has_history = self.log().has_history();
        let (ids, at, branches) = {
            let mut state = self.state_mut();
            let state = &mut *state;
            let local = state.local.as_mut().expect("a log");
            if local.pages.is_empty() && local.branches == state.branches && !has_history {
                local.has_other_changes = false;
                local.is_flushing_other_changes = false;
                return Ok(None);
            }
            let is_needed = |id: &&PageId| !local.replaced.contains(id);
            let mut ids: Vec<_> = local.pages.keys().filter(is_needed).copied().collect();
            ids.sort_unstable();
            let at: Vec<_> = ids.iter().map(|id| local.pages[id].clone()).collect();
            local.flushing = Some(local.branches.clone());
            (ids, at, local.branches.clone())
        };
        // Changes from now on go into a new file, which this flush does not need.
        let database = self.state().database;
        let through = self.log().begin(&branches, database, time)?;
        let mut state = self.state_mut();
        let state = &mut *state;
        // The commits that replaced them are in this flush.
        state.retired.flushing.append(&mut state.retired.waiting);
        let local = state.local.as_mut().expect("a log");
        local.leave_out_replaced();
        local.is_flushing_other_changes |= std::mem::take(&mut local.has_other_changes);
        local.forget_left_out(&self.space);
        let since = local.since.take();
        local.flushing_since = local.flushing_since.or(since);
        Ok(Some(Taken {
            ids,
            pages: at,
            branches,
            through,
            time,
        }))
    }

    async fn send_flush(&self, taken: Taken) -> Result<()> {
        let pages = taken.pages.iter().map(|page| page.read());
        let pages = pages.collect::<Result<Vec<_>>>()?;
        let mut header = SegmentHeader {
            database: self.state().database,
            sequence: self.state().sequence + 1,
            writer: self.writer,
            log: self.log_id,
            time: taken.time,
            next_page_id: self.space.next(),
            branches: taken.branches,
            pages: taken.ids,
            lengths: Vec::new(),
            restored: Vec::new(),
        };
        let bytes = segment::encode(&mut header, &pages)?;
        let kind = Kind::Flush {
            through: taken.through,
        };
        self.state_mut().unsure = Some(Unsure {
            header,
            bytes,
            kind,
        });
        // If it is unsure, the next segment sends it again.
        self.send().await
    }

    /// Flushes after this long from now on, and no longer after `flush_interval` of the
    /// options. It only says when [`Self::flush_if_due`] flushes: a commit is safe once it is
    /// in the log, with any interval, so this can change while commits and a flush run.
    pub fn set_flush_interval(&self, interval: Duration) {
        self.flush_interval
            .store(millis(interval), Ordering::Relaxed);
    }

    /// Flushes if the oldest change that is not in a segment is older than `flush_interval`,
    /// or `flush_size` bytes of pages wait, or a flush may not have arrived. The server calls
    /// this often, such as every second.
    ///
    /// It also forgets the pages that commits replaced, once nothing reads them any more, and
    /// compacts when enough of them are forgotten: a GC, which did both before, is rare now.
    pub async fn flush_if_due(&self) -> Result<bool> {
        let flushed = self.flush_if_waited().await?;
        self.forget_retired();
        self.compact_if_due().await;
        Ok(flushed)
    }

    /// Forgets the pages that commits replaced and that nothing can read any more. See
    /// [`Retired`].
    fn forget_retired(&self) {
        let mut state = self.state_mut();
        if std::mem::take(&mut state.retired.is_shared) {
            self.space.keep_retired();
        }
        // Under the lock, so that nobody pins an older root from here on: every root that
        // can be pinned is from after these commits.
        self.space.retire(std::mem::take(&mut state.retired.ready));
        let dead = self.space.take_retired();
        state.forget(&dead);
        state.retired.forgotten += dead.len() as u64;
    }

    /// Compacts once [`FORGOTTEN_FOR_A_COMPACTION`] times as many pages were forgotten without
    /// a GC as one compaction moves. It only saves space, so if it fails, nothing is wrong.
    async fn compact_if_due(&self) {
        let moved = (self.options.compaction_bytes / PAGE_SIZE).max(1) as u64;
        let enough = moved * FORGOTTEN_FOR_A_COMPACTION;
        {
            let mut state = self.state_mut();
            if state.retired.forgotten < enough {
                return;
            }
            state.retired.forgotten = 0;
        }
        let _ = self.compact().await;
    }

    async fn flush_if_waited(&self) -> Result<bool> {
        let Durability::Local(options) = &self.options.durability else {
            return Ok(false);
        };
        // A commit whose client left after it was written, so that it does not wait for the
        // next commit to count.
        let has_unsynced = |local: &Local| !local.unsynced.is_empty();
        if self.state().local.as_ref().is_some_and(has_unsynced) {
            self.settle_log().await;
        }
        let due = {
            let mut state = self.state_mut();
            let local = state.local.as_mut().expect("a log");
            local.forget_left_out(&self.space);
            let interval = Duration::from_millis(self.flush_interval.load(Ordering::Relaxed));
            let is_old = |since: Moment| since.elapsed() >= interval;
            let is_due = local.bytes() >= options.flush_size || local.since.is_some_and(is_old);
            is_due || state.unsure.is_some()
        };
        if !due {
            return Ok(false);
        }
        self.flush().await
    }

    /// Writes a segment. Says why it is unsure. Opening uses this, as trying again to open
    /// does no harm.
    async fn segment_change<T>(
        &self,
        decide: impl FnOnce(&State) -> Result<(Change, T)>,
    ) -> std::result::Result<T, Sent> {
        let _turn = self.turns.take().await;
        self.settle().await.map_err(Sent::No)?;
        let (mut change, value) = decide(&self.state()).map_err(Sent::No)?;
        if change.nothing {
            return Ok(value);
        }
        let (mut ids, pages): (Vec<_>, Vec<_>) = {
            let mut pages = std::mem::take(&mut change.pages);
            pages.sort_by_key(|(id, _)| *id);
            pages.into_iter().unzip()
        };
        let mut header = SegmentHeader {
            database: self.state().database,
            sequence: self.state().sequence + 1,
            writer: self.writer,
            log: self.log_id,
            time: now(),
            next_page_id: self.space.next(),
            branches: std::mem::take(&mut change.branches),
            pages: std::mem::take(&mut ids),
            lengths: Vec::new(),
            restored: std::mem::take(&mut change.restored),
        };
        let bytes = segment::encode(&mut header, &pages).map_err(Sent::No)?;
        // Before sending, so that if this future is dropped, the next change knows.
        let kind = change.kind;
        self.state_mut().unsure = Some(Unsure {
            header,
            bytes,
            kind,
        });
        match self.send().await {
            // Someone else's segment is where this one should be, so it was not saved.
            Err(Error::TakenOver) => Err(Sent::No(Error::TakenOver)),
            // It may have arrived, and the next change saves it anyway. Whoever asked must not
            // try again, as that could make it twice (see docs/lessons/005-saved-twice.md).
            Err(error) => Err(Sent::Unsure(error)),
            Ok(()) => Ok(value),
        }
    }

    /// Before a change: fails if another writer took over, and saves an unsure change.
    async fn settle(&self) -> Result<()> {
        let is_unsure = {
            let state = self.state();
            if state.taken_over {
                return Err(Error::TakenOver);
            }
            state.unsure.is_some()
        };
        if is_unsure {
            match self.send().await {
                // Only the unsure change is unknown. This one is not sent.
                Err(Error::CommitUnknown) => return Err(Error::TakenOver),
                result => result?,
            }
        }
        Ok(())
    }

    /// Sends the unsure change, and takes it if it arrived. If this fails, it stays unsure.
    async fn send(&self) -> Result<()> {
        let (key, bytes) = {
            let state = self.state();
            let unsure = state.unsure.as_ref().expect("a change to send");
            (segment_key(unsure.header.sequence), unsure.bytes.clone())
        };
        let length = SegmentHeader::length(&bytes)?;
        let sent = Moment::now();
        if self.objects.put_new(&key, bytes.clone()).await? == Put::Exists {
            // It can be ours, from a try whose answer was lost.
            let found = self.objects.get(&key).await?;
            if found.as_ref() != Some(&bytes) {
                self.state_mut().taken_over = true;
                return Err(Error::TakenOver);
            }
        }
        // The place was free, but it may be free because reclaim deleted the segment of a
        // newer writer there. Reclaim only deletes what a checkpoint covers, and never the
        // newest checkpoint, so then there is one.
        // A variable, so that the lock is not held while waiting.
        let since_contact = self.state().contact.elapsed();
        if since_contact > self.options.retention / 2 && self.is_replaced().await? {
            // That writer may have read this segment, or not.
            self.state_mut().taken_over = true;
            return Err(Error::CommitUnknown);
        }
        let (header, database, kind) = {
            let mut state = self.state_mut();
            let unsure = state.unsure.take().expect("a change to send");
            state.apply(&unsure.header, length, &unsure.kind);
            state.contact = sent;
            (unsure.header, state.database, unsure.kind)
        };
        self.forget_retired();
        if let Some(cache) = &self.options.disk_cache {
            // The name may have been used before, by a segment that reclaim deleted.
            cache.forget(database, header.sequence);
            // What was just written is read soon, but what compaction moved is old.
            if !matches!(kind, Kind::Moved) {
                cache.store_segment(database, header.sequence, &bytes);
            }
        }
        // Only after the pages can be found, so that a GC that begins now keeps them.
        self.space.committed(header.pages.into_iter());
        if let Kind::Flush { through } = kind {
            {
                let mut state = self.state_mut();
                state.flushed_through = through;
                state.flushed_at = header.sequence;
            }
            // If this fails, the files stay, and the next flush uploads them with its own. A
            // restore only needs that they are in the first log after its time.
            let _ = self.upload_log().await;
        }
        self.checkpoint_if_due().await;
        Ok(())
    }

    /// Uploads the files of the log whose changes are in a segment, and deletes them. Does
    /// nothing if there are none. The caller has the turn.
    async fn upload_log(&self) -> Result<()> {
        // Never those after it, although they are not written to any more if a flush failed.
        // With the number of the flush, and not of the newest segment: a restore takes the
        // first log after a segment for the changes after it, and these are from before the
        // flush (see docs/lessons/043-a-late-upload-with-a-new-name.md).
        let (sequence, through) = {
            let state = self.state();
            (state.flushed_at, state.flushed_through)
        };
        let history = self.log().history_before(through)?;
        if let Some(history) = history {
            let size = match &history {
                History::File(_, end) => *end,
                History::Several(bytes) => bytes.len() as u64,
            };
            // Before, as it may arrive although this fails.
            if let Some(logs) = &mut *self.logs() {
                logs.insert(sequence, size);
            }
            // If it exists, it is this one, from a try whose answer was lost: only the writer
            // of the segment uploads it.
            let key = log_key(sequence);
            match history {
                History::File(path, end) => self.objects.put_file(&key, &path, end).await?,
                History::Several(bytes) => self.objects.put_new(&key, bytes).await?,
            };
        }
        self.log().delete_before(through)
    }

    fn logs(&self) -> std::sync::MutexGuard<'_, Option<BTreeMap<u64, u64>>> {
        self.logs.lock().expect("logs lock poisoned")
    }

    /// Whether another writer has taken over, as far as this one knows. It then never changes
    /// anything again, and what it reads gets older, so a server should stop using it.
    pub fn is_taken_over(&self) -> bool {
        self.state().taken_over
    }

    /// Fails with [`Error::TakenOver`] if another writer has taken over. Only a write finds
    /// out by itself, so a server calls this often, or one without writes would go on to read
    /// what is old.
    ///
    /// Asks nothing if a request has shown less than `after` ago that this is the newest
    /// writer. So a busy database has no more requests, and an idle one has one each time.
    pub async fn check_newest(&self, after: Duration) -> Result<()> {
        if self.is_taken_over() {
            return Err(Error::TakenOver);
        }
        if self.state().contact.elapsed() < after {
            return Ok(());
        }
        let _turn = self.turns.take().await;
        // An unsure segment of this writer would look like one of another.
        self.settle().await?;
        let (next, since_contact) = {
            let state = self.state();
            (segment_key(state.sequence + 1), state.contact.elapsed())
        };
        let sent = Moment::now();
        let is_written = self.objects.get_range(&next, 0, 0).await?.is_some();
        // Reclaim of the other writer may have deleted it, as in `send`.
        let is_replaced =
            is_written || since_contact > self.options.retention / 2 && self.is_replaced().await?;
        let mut state = self.state_mut();
        if is_replaced {
            state.taken_over = true;
            return Err(Error::TakenOver);
        }
        state.contact = sent;
        Ok(())
    }

    /// How long ago a request was sent that showed that this is the newest writer.
    pub fn since_contact(&self) -> Duration {
        self.state().contact.elapsed()
    }

    /// Whether another writer has a checkpoint newer than the newest segment of this one.
    async fn is_replaced(&self) -> Result<bool> {
        let newest = self.state().sequence;
        // After both names that a checkpoint of the newest segment can have.
        let after = format!("{}/", checkpoint_key(newest));
        let newer = self.objects.list("checkpoint/", Some(&after)).await?;
        Ok(!newer.is_empty())
    }

    /// The error for a page whose segment is gone. A writer that was replaced reads where its
    /// pages were, and the new one may have moved them, and deleted the segment.
    async fn missing_segment(&self) -> Error {
        match self.is_replaced().await {
            Ok(true) => {
                self.state_mut().taken_over = true;
                Error::TakenOver
            }
            Ok(false) => Error::CorruptObject("a segment with live pages is missing"),
            Err(error) => error,
        }
    }

    /// Saves the page map every `checkpoint_every` segments. A checkpoint only makes opening
    /// faster, and lets reclaim delete, so if it fails, the next segment tries again.
    async fn checkpoint_if_due(&self) {
        let due = {
            let state = self.state();
            state.sequence - state.checkpoint >= self.options.checkpoint_every
        };
        if due {
            let _ = self.write_checkpoint().await;
        }
    }

    /// Saves the page map of the newest segment, unless there is a checkpoint of it already,
    /// or another one is being written.
    async fn write_checkpoint(&self) -> Result<()> {
        let Some(_turn) = self.checkpoint_turns.try_take() else {
            return Ok(());
        };
        let mut checkpoint = {
            let state = self.state();
            if state.sequence == state.checkpoint {
                return Ok(());
            }
            Checkpoint {
                database: state.database,
                sequence: state.sequence,
                log: state.newest_log,
                time: now(),
                changed: state.changed,
                next_page_id: self.space.next(),
                branches: state.branches.clone(),
                segments: state
                    .segments
                    .values()
                    .map(|segment| segment.info)
                    .collect(),
                pages: Vec::new(),
                base: state.since.base,
                forgotten: Vec::new(),
            }
        };
        // First what changed since the base. If that is much, everything.
        let mut count = 0;
        let mut is_same = checkpoint.base != 0;
        if checkpoint.base != 0 {
            self.scan_pages(|state, found| {
                is_same = state.sequence == checkpoint.sequence;
                count += found.len();
                let moved = found
                    .iter()
                    .filter(|(id, at)| state.since.has_moved(*id, *at));
                checkpoint.pages.extend(moved);
                is_same
            });
            let state = self.state();
            if !is_same || state.sequence != checkpoint.sequence {
                // A new segment can move pages to where this checkpoint knows no segment. The
                // next segment is due for one too.
                return Ok(());
            }
            checkpoint.forgotten = state.since.forgotten.iter().copied().collect();
        }
        let changes = checkpoint.pages.len() + checkpoint.forgotten.len();
        let is_full = checkpoint.base == 0 || changes > count / FULL_CHECKPOINT_PART;
        // What was said since the old base. A full one has it, and what comes while it is
        // made stays for the next.
        let mut said = Since::default();
        if is_full {
            checkpoint.base = 0;
            checkpoint.pages.clear();
            checkpoint.forgotten.clear();
            {
                let mut state = self.state_mut();
                is_same = state.sequence == checkpoint.sequence;
                said.forgotten = std::mem::take(&mut state.since.forgotten);
                said.back = std::mem::take(&mut state.since.back);
                // From here on, also what only the new one can have. If it is not written
                // after all, that names pages that the old base does not have, which is
                // harmless.
                state.since.next = state.since.next.max(checkpoint.next_page_id);
            }
            // In parts, so the map can change meanwhile. A page that is forgotten or brought
            // back can be in it or not: forgotten, it is garbage that opening finds again,
            // and a page that is brought back is also in the segment of its restore, which
            // is a later one.
            self.scan_pages(|state, found| {
                is_same &= state.sequence == checkpoint.sequence;
                checkpoint.pages.extend_from_slice(found);
                is_same
            });
        }
        let result = match is_same {
            true => self.put_checkpoint(&checkpoint).await,
            false => Ok(false),
        };
        let mut state = self.state_mut();
        if !matches!(result, Ok(true)) {
            // The base is what it was, so this is still to be said.
            state.since.forgotten.append(&mut said.forgotten);
            state.since.back.append(&mut said.back);
        }
        if !result? {
            return Ok(());
        }
        if is_full {
            // What was forgotten meanwhile can be in this one, or not.
            state.since.base = checkpoint.sequence;
        } else {
            state.bases.insert(checkpoint.sequence, checkpoint.base);
        }
        state.checkpoints.insert(checkpoint.sequence);
        state.checkpoint = state.checkpoint.max(checkpoint.sequence);
        Ok(())
    }

    /// Returns whether it is there now.
    async fn put_checkpoint(&self, checkpoint: &Checkpoint) -> Result<bool> {
        let sequence = checkpoint.sequence;
        let key = match checkpoint.base {
            0 => checkpoint_key(sequence),
            base => checkpoint_on_key(sequence, base),
        };
        let bytes = checkpoint.encode()?;
        let size = bytes.len() as u64;
        // Another writer can be writing the same. Both are right.
        if self.objects.put_new(&key, bytes).await? == Put::Exists
            && self.objects.get(&key).await?.is_none()
        {
            return Err(Error::CorruptObject("a checkpoint went missing"));
        }
        self.checkpoint_sizes().insert(sequence, size);
        Ok(true)
    }

    /// Deletes the segments that died longer ago than the retention, and the checkpoints that
    /// a restore within the retention does not need. Writes a checkpoint first, if that lets it
    /// delete more. Returns how many objects it deleted.
    ///
    /// GC runs it, but a database that changes rarely does not run GC, so the server also
    /// should, every few minutes.
    pub async fn reclaim(&self) -> Result<usize> {
        match self.reclaim_turns.try_take() {
            Some(_turn) => self.reclaim_now().await,
            None => Ok(0),
        }
    }

    async fn reclaim_now(&self) -> Result<usize> {
        if self.state().taken_over {
            return Err(Error::TakenOver);
        }
        let retention = self.options.retention.as_millis() as u64;
        let before = now().saturating_sub(retention);
        let needs_checkpoint = {
            let state = self.state();
            let uncovered = |segment: &&Segment| {
                segment
                    .info
                    .died_at
                    .is_some_and(|died_at| died_at > state.checkpoint)
            };
            let mut segments = state.segments.values().filter(uncovered);
            segments.any(|segment| {
                // Pages are forgotten after every flush now, and then a segment dies at the
                // next one, which does not exist yet. That is not a segment that was deleted
                // long ago: it died just now, so without this, every reclaim would write a
                // checkpoint.
                let died_at = segment.info.died_at;
                match died_at.is_some_and(|died_at| died_at > state.sequence) {
                    true => retention == 0,
                    false => state.died_before(segment, before),
                }
            })
        };
        if needs_checkpoint {
            self.write_checkpoint().await?;
        }
        let (segments, checkpoints, keys) = {
            let state = self.state();
            let (segments, checkpoints) = state.to_reclaim(before);
            let key = |sequence: &u64| match state.bases.get(sequence) {
                Some(base) => checkpoint_on_key(*sequence, *base),
                None => checkpoint_key(*sequence),
            };
            let keys: Vec<_> = checkpoints.iter().map(key).collect();
            (segments, checkpoints, keys)
        };
        // First these, and all of them: a restore must never start from a checkpoint with pages
        // in a segment that is deleted.
        if !keys.is_empty() {
            self.objects.delete(&keys).await?;
        }
        if !segments.is_empty() {
            let keys: Vec<_> = segments
                .iter()
                .map(|segment| segment_key(*segment))
                .collect();
            self.objects.delete(&keys).await?;
        }
        {
            let mut state = self.state_mut();
            for sequence in &segments {
                state.segments.remove(sequence);
                if let Some(cache) = &self.options.disk_cache {
                    cache.forget(state.database, *sequence);
                }
            }
            for sequence in &checkpoints {
                state.checkpoints.remove(sequence);
                state.bases.remove(sequence);
            }
        }
        self.checkpoint_sizes()
            .retain(|sequence, _| !checkpoints.contains(sequence));
        let logs = self.reclaim_logs(before).await?;
        Ok(segments.len() + checkpoints.len() + logs)
    }

    /// Lists the logs and the checkpoints, for [`Self::status`]. Only the first time: after
    /// that, this store knows what it adds and deletes. The server calls this early, and
    /// reclaim does too, as it has to know the logs.
    pub async fn measure(&self) -> Result<()> {
        if self.logs().is_some() {
            return Ok(());
        }
        // Before listing: the logs of all segments up to this one are uploaded, or wait here.
        let (newest, through) = {
            let state = self.state();
            (state.sequence, state.flushed_through)
        };
        let is_waiting = self.log.is_some() && self.log().has_history_before(through);
        let checkpoints = self.objects.list_sizes("checkpoint/").await?;
        let sizes = checkpoints
            .iter()
            .filter_map(|(key, size)| Some((checkpoint_of(key)?.0, *size)));
        self.checkpoint_sizes().extend(sizes);
        let logs = self.objects.list_sizes("log/").await?;
        let listed = logs
            .iter()
            .filter_map(|(key, size)| Some((log_sequence(key)?, *size)));
        if !is_waiting {
            let first = logs.iter().find_map(|(key, _)| log_sequence(key));
            let since = self.find_logs_since(first, newest).await?;
            self.logs_since.store(since, Ordering::Relaxed);
        }
        // A flush can have uploaded one meanwhile, which may not be in the list. Then it is
        // only deleted after the next start.
        self.logs().get_or_insert_with(|| listed.collect());
        Ok(())
    }

    /// Since when no log is missing, or 0 if none seems to be. `first` is the oldest log.
    ///
    /// After the retention was made longer, a restore can seem to go back to a time whose log
    /// was deleted before (see docs/lessons/035-a-log-that-is-gone.md). So this looks for the
    /// last flush before `first`, back to the retention. Without a gap, there are few segments
    /// to read, as each flush has a log.
    async fn find_logs_since(&self, first: Option<u64>, newest: u64) -> Result<u64> {
        let retention = self.options.retention.as_millis() as u64;
        let oldest = match self.state().at(now().saturating_sub(retention)) {
            Ok((found, _)) => found.max(1),
            Err(_) => 1,
        };
        let mut end = first.map_or(newest, |first| newest.min(first - 1));
        let mut later: Option<SegmentHeader> = None;
        while end >= oldest {
            let start = oldest.max((end + 1).saturating_sub(headers::AT_ONCE as u64));
            let mut read = Vec::new();
            let mut headers = Headers::new(&self.objects, start..=end);
            while let Some(header) = headers.next().await {
                read.push(header?);
            }
            for header in read.into_iter().rev() {
                // Deleted, so no restore goes back further.
                let Some((header, _)) = header else {
                    return Ok(0);
                };
                if let Some(later) = &later
                    && later.branches != header.branches
                {
                    return Ok(later.time);
                }
                // Without a local log, a segment has every change itself.
                if header.log == 0 {
                    return Ok(0);
                }
                later = Some(header);
            }
            end = start - 1;
        }
        Ok(0)
    }

    fn checkpoint_sizes(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, u64>> {
        self.checkpoint_sizes.lock().expect("sizes lock poisoned")
    }

    /// What the store has, and what is not in the objects yet. Makes no request.
    pub fn status(&self) -> Status {
        // One lock after the other, so that no order between them can matter.
        let log_bytes = self.logs().as_ref().map(|logs| logs.values().sum::<u64>());
        let sizes = self.checkpoint_sizes().clone();
        let logs_since = self.logs_since.load(Ordering::Relaxed);
        let now = now();
        let retention = self.options.retention.as_millis() as u64;
        let state = self.state();
        let size = |segment: &Segment| {
            u64::from(segment.info.header_length) + u64::from(segment.info.pages_length)
        };
        let segments: u64 = state.segments.values().map(size).sum();
        let known = |sequence: &u64| sizes.get(sequence);
        let checkpoints: u64 = state.checkpoints.iter().filter_map(known).sum();
        let local = state.local.as_ref();
        let is_waiting =
            |local: &&Local| !local.pages.is_empty() || local.branches != state.branches;
        let waiting = local.filter(is_waiting);
        let since = waiting.and_then(|local| local.flushing_since.or(local.since));
        Status {
            stored_bytes: log_bytes.map(|logs| segments + checkpoints + logs),
            waiting_bytes: waiting.map_or(0, Local::bytes),
            waiting_for: since.map(|since| since.elapsed()),
            last_flush: state.last_flush,
            oldest_restore: state.oldest(now.saturating_sub(retention).max(logs_since)),
        }
    }

    /// Deletes the logs whose segment is older than `before`. A restore to that time or later
    /// needs only the changes after it, and those are in the log of a segment after it.
    async fn reclaim_logs(&self, before: u64) -> Result<usize> {
        self.measure().await?;
        let old: Vec<_> = {
            let (state, logs) = (self.state(), self.logs());
            let is_old = |sequence: &&u64| state.time_of(**sequence).is_none_or(|at| at < before);
            let logs = logs.iter().flatten().map(|(sequence, _)| sequence);
            // One after the newest segment was written while this ran.
            let known = logs.filter(|sequence| **sequence <= state.sequence);
            known.filter(is_old).copied().collect()
        };
        if !old.is_empty() {
            let keys: Vec<_> = old.iter().map(|sequence| log_key(*sequence)).collect();
            self.objects.delete(&keys).await?;
            if let Some(logs) = &mut *self.logs() {
                logs.retain(|sequence, _| !old.contains(sequence));
            }
        }
        Ok(old.len())
    }
}

impl<O: ObjectStore> S3Store<O> {
    /// Reads pages from the local log, or from segments.
    async fn read_any(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        let logged: Vec<_> = {
            let state = self.state();
            let local = state.local.as_ref();
            let at = |id| local.and_then(|local: &Local| local.page(id).cloned());
            ids.iter().copied().map(at).collect()
        };
        if logged.iter().all(Option::is_none) {
            return self.read_segments(ids).await;
        }
        let others = ids.iter().zip(&logged).filter(|(_, at)| at.is_none());
        let others: Vec<_> = others.map(|(id, _)| *id).collect();
        let mut others = self.read_segments(&others).await?.into_iter();
        let page = |at: Option<LogPage>| match at {
            Some(at) => Ok(at.read()?),
            None => Ok(others.next().expect("one for each")),
        };
        logged.into_iter().map(page).collect()
    }

    /// Reads pages that are in segments.
    async fn read_segments(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        let (database, places) = {
            let state = self.state();
            let place = |id: &PageId| {
                let location = *state.pages.get(id).ok_or(Error::PageNotFound(*id))?;
                let info = state.segments[&location.segment].info;
                let header_length = u64::from(info.header_length);
                let length = header_length + u64::from(info.pages_length);
                Ok((location, header_length, length))
            };
            let places = ids.iter().map(place).collect::<Result<Vec<_>>>()?;
            (state.database, places)
        };
        // Pages next to each other in a segment are read with one request.
        let mut order: Vec<_> = (0..ids.len()).collect();
        order.sort_by_key(|index| (places[*index].0.segment, places[*index].0.start));
        let mut pages = vec![None; ids.len()];
        let mut start = 0;
        while start < order.len() {
            let (first, header_length, segment_length) = places[order[start]];
            let mut end = start + 1;
            while end < order.len() {
                let (next, previous) = (places[order[end]].0, places[order[end - 1]].0);
                if next.segment != first.segment || u64::from(next.start) > previous.end() {
                    break;
                }
                end += 1;
            }
            let offset = header_length + u64::from(first.start);
            let length = places[order[end - 1]].0.end() - u64::from(first.start);
            let key = segment_key(first.segment);
            let bytes = match &self.options.disk_cache {
                Some(cache) => {
                    let (segment, objects) = (first.segment, &self.objects);
                    let read = cache.read(
                        objects,
                        &key,
                        database,
                        segment,
                        segment_length,
                        offset,
                        length,
                    );
                    read.await?
                }
                None => self.objects.get_range(&key, offset, length).await?,
            };
            let Some(bytes) = bytes else {
                return Err(self.missing_segment().await);
            };
            if bytes.len() as u64 != length {
                return Err(Error::CorruptObject(
                    "a segment is shorter than its header says",
                ));
            }
            for index in &order[start..end] {
                let at = places[*index].0;
                let page = &bytes[(at.start - first.start) as usize..][..at.length.into()];
                pages[*index] = Some(segment::unpack(page)?);
            }
            start = end;
        }
        Ok(pages.into_iter().map(|page| page.expect("read")).collect())
    }

    /// Moves the live pages of sparse and small segments into a new one, so that reclaim can
    /// delete them. Returns how many pages it moved.
    async fn compact(&self) -> Result<usize> {
        let pages = self.pages_to_compact(&self.options);
        if pages.is_empty() {
            return Ok(0);
        }
        self.move_pages(pages).await
    }

    /// The pages of the segments to compact, with where they are now. One that moves or is
    /// forgotten after this is left out when they are moved.
    fn pages_to_compact(&self, options: &S3Options) -> Vec<(PageId, Location)> {
        let chosen = self.state().to_compact(now(), options);
        let mut pages = Vec::new();
        if chosen.is_empty() {
            return pages;
        }
        self.scan_pages(|_, found| {
            let of_chosen = found.iter().filter(|(_, at)| chosen.contains(&at.segment));
            pages.extend(of_chosen.copied());
            true
        });
        // So that pages next to each other are read together.
        pages.sort_unstable_by_key(|(_, at)| (at.segment, at.start));
        pages
    }

    /// Goes through the page map in increasing order of page ID, and gives `each` one part
    /// after the other, with the state as it is then. Between two parts the lock is free, so
    /// that a map of any size holds nobody up for long: while one waits to change the state,
    /// nobody else can read it either.
    ///
    /// So this is not the map of one moment. A page that is added or forgotten meanwhile can
    /// be in it or not. It stops early if `each` returns false.
    fn scan_pages(&self, mut each: impl FnMut(&State, &[(PageId, Location)]) -> bool) {
        let mut after = None;
        let mut part = Vec::with_capacity(SCAN_PAGES);
        loop {
            let state = self.state();
            let from = match after {
                Some(id) => std::ops::Bound::Excluded(id),
                None => std::ops::Bound::Unbounded,
            };
            let pages = state.pages.range((from, std::ops::Bound::Unbounded));
            part.clear();
            part.extend(pages.take(SCAN_PAGES).map(|(id, at)| (*id, *at)));
            if !each(&state, &part) || part.len() < SCAN_PAGES {
                return;
            }
            after = part.last().map(|(id, _)| *id);
        }
    }

    /// Writes these pages into a new segment, unless they moved or GC forgot them meanwhile.
    async fn move_pages(&self, chosen: Vec<(PageId, Location)>) -> Result<usize> {
        let ids: Vec<_> = chosen.iter().map(|(id, _)| *id).collect();
        let pages = self.read_segments(&ids).await?;
        self.write_segment(|state| {
            // Only those that are still where they were: GC may have forgotten some since.
            let mut change = unchanged(state);
            change.kind = Kind::Moved;
            for ((id, location), page) in chosen.into_iter().zip(pages) {
                if state.pages.get(&id) == Some(&location) {
                    change.pages.push((id, page));
                }
            }
            let count = change.pages.len();
            // All of them were forgotten or moved: there is nothing to save.
            change.nothing = count == 0;
            Ok((change, count))
        })
        .await
    }
}

/// A segment that changes no branch. With a local log, it has the branches of the newest
/// segment, not those of the log.
fn unchanged(state: &State) -> Change {
    Change::of(&state.branches)
}

/// What opening found.
struct Loaded {
    state: State,
    next_page_id: u64,
}

/// Reads the checkpoint of a segment, on top of its base if it is not a full one. Also returns
/// what the next one on the same base has to say again. `None` if an object is not there.
async fn read_checkpoint(
    objects: &impl ObjectStore,
    sequence: u64,
    base: Option<u64>,
) -> Result<Option<(Checkpoint, Since)>> {
    let wrong_name = Error::CorruptObject("a checkpoint has the wrong name");
    let key = match base {
        Some(base) => checkpoint_on_key(sequence, base),
        None => checkpoint_key(sequence),
    };
    let Some(bytes) = objects.get(&key).await? else {
        return Ok(None);
    };
    let checkpoint = Checkpoint::decode(&bytes)?;
    if checkpoint.sequence != sequence || checkpoint.base != base.unwrap_or(0) {
        return Err(wrong_name);
    }
    let Some(base) = base else {
        let since = Since {
            base: sequence,
            next: checkpoint.next_page_id,
            ..Since::default()
        };
        return Ok(Some((checkpoint, since)));
    };
    let Some(bytes) = objects.get(&checkpoint_key(base)).await? else {
        return Ok(None);
    };
    let full = Checkpoint::decode(&bytes)?;
    if full.sequence != base {
        return Err(wrong_name);
    }
    // Written since the base, a page is in a later segment.
    let back = checkpoint.pages.iter().filter(|(_, at)| at.segment <= base);
    let since = Since {
        base,
        next: full.next_page_id,
        forgotten: checkpoint.forgotten.iter().copied().collect(),
        back: back.map(|(id, _)| *id).collect(),
    };
    Ok(Some((checkpoint.on(full)?, since)))
}

/// Reads the newest checkpoint and the segments after it. Returns `None` if there is nothing.
async fn load(objects: &impl ObjectStore) -> Result<Option<Loaded>> {
    let checkpoints = objects.list("checkpoint/", None).await?;
    // Only ours are here. If two writers made one of each kind for a segment, the full one.
    let mut bases: BTreeMap<u64, Option<u64>> = BTreeMap::new();
    for (sequence, base) in checkpoints.iter().filter_map(|key| checkpoint_of(key)) {
        let known = bases.entry(sequence).or_insert(base);
        *known = known.and(base);
    }
    let (mut state, mut next_page_id, mut database) = match bases.last_key_value() {
        Some((sequence, base)) => {
            let missing = Error::CorruptObject("the newest checkpoint went missing");
            let (checkpoint, since) = read_checkpoint(objects, *sequence, *base)
                .await?
                .ok_or(missing)?;
            let pages: BTreeMap<_, _> = checkpoint.pages.into_iter().collect();
            let mut live: HashMap<u64, u32> = HashMap::new();
            for location in pages.values() {
                *live.entry(location.segment).or_default() += 1;
            }
            let segment = |mut info: SegmentInfo| {
                let live = live.get(&info.sequence).copied().unwrap_or(0);
                // When it died is only known if it is in the checkpoint.
                info.died_at = match live {
                    0 => Some(info.died_at.unwrap_or(checkpoint.sequence)),
                    _ => None,
                };
                (info.sequence, Segment { info, live })
            };
            let state = State {
                database: checkpoint.database,
                sequence: checkpoint.sequence,
                newest_log: checkpoint.log,
                branches: checkpoint.branches,
                changed: checkpoint.changed,
                pages,
                segments: checkpoint.segments.into_iter().map(segment).collect(),
                checkpoint: checkpoint.sequence,
                checkpoints: bases.keys().copied().collect(),
                bases: (bases.iter())
                    .filter_map(|(sequence, base)| Some((*sequence, (*base)?)))
                    .collect(),
                since,
                contact: Moment::now(),
                unsure: None,
                taken_over: false,
                flushed_through: 0,
                flushed_at: 0,
                last_flush: None,
                flush_failed: None,
                local: None,
                retired: Retired::new(),
                #[cfg(test)]
                moved: 0,
            };
            (state, checkpoint.next_page_id, Some(checkpoint.database))
        }
        None => {
            let state = State {
                database: DatabaseId([0; 16]),
                sequence: 0,
                newest_log: 0,
                branches: BTreeMap::new(),
                changed: 0,
                pages: BTreeMap::new(),
                segments: BTreeMap::new(),
                checkpoint: 0,
                checkpoints: BTreeSet::new(),
                bases: BTreeMap::new(),
                since: Since::default(),
                contact: Moment::now(),
                unsure: None,
                taken_over: false,
                flushed_through: 0,
                flushed_at: 0,
                last_flush: None,
                flush_failed: None,
                local: None,
                retired: Retired::new(),
                #[cfg(test)]
                moved: 0,
            };
            (state, FIRST_PAGE_ID, None)
        }
    };
    let mut apply = |state: &mut State, header: SegmentHeader, length| {
        if *database.get_or_insert(header.database) != header.database {
            return Err(Error::CorruptObject("a segment is from another database"));
        }
        next_page_id = header.next_page_id;
        state.apply(&header, length, &Kind::Change);
        Ok(())
    };
    // The list shows if one is missing: those after it would be lost without this.
    let missing = Error::CorruptObject("a segment is missing, although later ones exist");
    let after = (state.sequence > 0).then(|| segment_key(state.sequence));
    let listed = objects.list("segment/", after.as_deref()).await?;
    let first = state.sequence + 1;
    let last = state.sequence + listed.len() as u64;
    if !(first..=last).map(segment_key).eq(listed) {
        return Err(missing);
    }
    let mut headers = Headers::new(objects, first..=last);
    while let Some(header) = headers.next().await {
        let Some((header, length)) = header? else {
            return Err(missing);
        };
        apply(&mut state, header, length)?;
    }
    // Another server can have written more since. Segments are written in order, so the first
    // that is not there is the end.
    while let Some((header, length)) = read_header(objects, state.sequence + 1).await? {
        apply(&mut state, header, length)?;
    }
    let Some(database) = database else {
        return Ok(None);
    };
    state.database = database;
    Ok(Some(Loaded {
        state,
        next_page_id,
    }))
}

/// Creates a database with an empty main branch. Returns `None` if someone else was faster.
async fn create(objects: &impl ObjectStore, writer: u64, log: u64) -> Result<Option<Loaded>> {
    let empty = Root {
        version: Version(0),
        page: None,
    };
    let mut header = SegmentHeader {
        database: DatabaseId(random_bytes()),
        sequence: 1,
        writer,
        log,
        time: now(),
        next_page_id: FIRST_PAGE_ID,
        branches: BTreeMap::from([(MAIN_BRANCH.to_owned(), empty)]),
        pages: Vec::new(),
        lengths: Vec::new(),
        restored: Vec::new(),
    };
    let bytes = segment::encode(&mut header, &[])?;
    let length = bytes.len();
    if objects.put_new(&segment_key(1), bytes).await? == Put::Exists {
        return Ok(None);
    }
    let mut state = State {
        database: header.database,
        sequence: 0,
        newest_log: 0,
        branches: BTreeMap::new(),
        changed: 0,
        pages: BTreeMap::new(),
        segments: BTreeMap::new(),
        checkpoint: 0,
        checkpoints: BTreeSet::new(),
        bases: BTreeMap::new(),
        since: Since::default(),
        contact: Moment::now(),
        unsure: None,
        taken_over: false,
        flushed_through: 0,
        flushed_at: 0,
        last_flush: None,
        flush_failed: None,
        local: None,
        retired: Retired::new(),
        #[cfg(test)]
        moved: 0,
    };
    state.apply(&header, length, &Kind::Change);
    Ok(Some(Loaded {
        state,
        next_page_id: FIRST_PAGE_ID,
    }))
}

/// Opens the local log, and takes what it has that the objects do not have yet. If another
/// writer wrote after the last segment of this log, what the log has is lost, and it is set
/// aside. Then a new file begins.
fn recover(options: &LocalLog, loaded: &mut Loaded) -> Result<Log> {
    let state = &mut loaded.state;
    let (mut log, recovered) = Log::open(&options.disk(), &options.directory, state.database)?;
    let mut local = Local::new(state.branches.clone());
    if !recovered.states.is_empty() {
        // The newest state that the objects have. States can repeat, for example when a branch
        // is created and deleted again, and then what comes after either is the same.
        let is_newest = |logged: &LoggedState| logged.branches == state.branches;
        let found = recovered.states.iter().rposition(is_newest);
        match found.filter(|_| state.newest_log == recovered.id) {
            Some(index) => {
                // Also of the changes that the newest state undid, such as those of a branch that
                // was deleted again: a restore finds their pages, so no others can have the
                // same IDs.
                for change in recovered
                    .states
                    .iter()
                    .filter_map(|state| state.change.as_ref())
                {
                    loaded.next_page_id = loaded.next_page_id.max(change.next_page_id);
                }
                for logged in recovered.states.into_iter().skip(index + 1) {
                    local.replay(logged);
                }
                // GC had forgotten these, and then a restore wrote them again. An old checkpoint
                // does not know the first. The bytes are the same, but reclaim can delete the
                // segment.
                let at = state.sequence + 1;
                for id in local.pages.keys() {
                    if let Some(location) = state.pages.remove(id) {
                        state.since.forget(*id);
                        state.lose(location.segment, at);
                    }
                }
                if !local.pages.is_empty() || local.branches != state.branches {
                    local.since = Some(Moment::now());
                }
            }
            None => log.set_aside()?,
        }
    }
    log.begin(&local.branches, state.database, now())?;
    state.local = Some(local);
    Ok(log)
}

/// Random enough that two databases, or writers, never get the same.
fn random_bytes<const N: usize>() -> [u8; N] {
    const { assert!(N.is_multiple_of(8)) };
    let mut bytes = [0; N];
    for (index, half) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        // Each of these has keys of its own, from the randomness of the system.
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        hasher.write_u32(std::process::id());
        hasher.write_usize(index);
        *half = hasher.finish().to_le_bytes();
    }
    bytes
}

impl<O: ObjectStore> S3Store<O> {
    /// What a commit changes, or why it cannot be made. It builds on the newest commit, which
    /// can be one that is not synced yet.
    fn decide_commit(&self, state: &State, branch: &str, commit: Commit) -> Result<(Change, Root)> {
        // Check everything first, so that a failed commit changes nothing.
        let ids = commit.pages.iter().map(|(id, _)| *id);
        let current = state.newest_root(branch);
        if !matches!(&current, Ok(root) if *root == commit.base) {
            self.space.release(ids);
            return Err(Error::Conflict {
                expected: commit.base.version,
                actual: current?.version,
            });
        }
        self.space.validate(&commit)?;
        let is_new = |id| commit.pages.iter().any(|(each, _)| *each == id);
        if let Some(id) = commit.root
            && !is_new(id)
            && !state.has_page(id)
        {
            return Err(Error::InvalidCommit("root page does not exist"));
        }
        let root = Root {
            version: Version(commit.base.version.0 + 1),
            page: commit.root,
        };
        let mut change = Change::of(state.newest());
        change.branches.insert(branch.to_owned(), root);
        change.pages = commit.pages;
        change.made_from = commit.made_from;
        change.replaced = Some(commit.replaced);
        Ok((change, root))
    }
}

impl<O: ObjectStore> PageStore for S3Store<O> {
    async fn branches(&self) -> Result<Vec<String>> {
        Ok(self.state().current().keys().cloned().collect())
    }

    async fn restore(&self, restore: Restore<'_>) -> Result<u64> {
        self.go_back(restore).await
    }

    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        let state = self.state();
        Ok(self.space.pin(state.root(branch)?))
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.change(|state| {
            let root = state.root(from)?;
            if state.current().contains_key(name) {
                return Err(Error::BranchExists(name.to_owned()));
            }
            let mut change = Change::of(state.current());
            change.branches.insert(name.to_owned(), root);
            Ok((change, root))
        })
        .await
    }

    async fn delete_branch(&self, name: &str) -> Result<()> {
        if name == MAIN_BRANCH {
            return Err(Error::DeleteMainBranch);
        }
        self.change(|state| {
            state.root(name)?;
            let mut change = Change::of(state.current());
            change.branches.remove(name);
            Ok((change, ()))
        })
        .await
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        Ok(self.space.allocate(runs))
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        self.read_any(ids).await
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        let (root, written) = self.write_commit(branch, commit).await?;
        self.sync_commit(written).await?;
        Ok(root)
    }

    async fn write_commit(&self, branch: &str, commit: Commit) -> Result<(Root, Written)> {
        if self.log.is_some() {
            let (root, number) = self.write_to_log(branch, commit).await?;
            return Ok((root, Written(number)));
        }
        let decide = |state: &State| {
            let (mut change, root) = self.decide_commit(state, branch, commit)?;
            change.kind = Kind::Commit(change.replaced.clone().unwrap_or_default());
            Ok((change, root))
        };
        let root = self.write_segment(decide).await?;
        Ok((root, Written::SAVED))
    }

    async fn sync_commit(&self, written: Written) -> Result<()> {
        match written {
            Written::SAVED => Ok(()),
            Written::ALL => {
                if self.log.is_some() {
                    self.settle_log().await;
                }
                Ok(())
            }
            Written(number) => self.sync_log(number).await,
        }
    }

    async fn newest_root(&self, branch: &str) -> Result<PinnedRoot> {
        let state = self.state();
        Ok(self.space.pin(state.newest_root(branch)?))
    }

    async fn used_pages(&self) -> Result<u64> {
        let state = self.state();
        let local = state.local.as_ref().map_or(0, Local::page_count);
        Ok((state.pages.len() + local) as u64)
    }

    async fn begin_gc(&self) -> Result<Gc> {
        // What comes during the GC is kept by it. See `Local::has_other_changes`.
        while self.has_other_changes() {
            self.flush().await?;
        }
        let state = self.state();
        let mut gc = self.space.begin_gc()?;
        // With a local log, also what the objects have, and what an unsure flush may have
        // made them have: if the disk is lost, that is the database. The pages of an unsure
        // flush are still in the log. Without a log, an unsure change has either a new root,
        // which is not anywhere yet, so nothing can forget it, or an old one that a restore
        // brought back.
        let unsure = state.unsure.as_ref().map(|unsure| &unsure.header.branches);
        let unsure = unsure.into_iter().flat_map(|branches| branches.values());
        let unsure = unsure.filter(|root| root.page.is_some_and(|page| state.has_page(page)));
        let local = state.local.as_ref().map(|local| &local.branches);
        let flushing = state
            .local
            .as_ref()
            .and_then(|local| local.flushing.as_ref());
        let known = [Some(&state.branches), local, flushing];
        let known = known.into_iter().flatten();
        let roots = known.flat_map(|branches| branches.values()).chain(unsure);
        gc.roots.extend(roots.filter_map(|root| root.page));
        Ok(gc)
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        // Without the lock for long: first the pages that no tree has, in parts. There are few
        // of them, and only those are looked at again, with the lock that keeps others out.
        let mut unreached = Vec::new();
        self.scan_pages(|_, found| {
            let ids = found.iter().map(|(id, _)| *id);
            unreached.extend(ids.filter(|id| !live.contains(id)));
            true
        });
        let dead = {
            let mut state = self.state_mut();
            let local = state.local.as_ref().map(|local| local.page_ids().copied());
            let local = local.into_iter().flatten().collect::<Vec<_>>();
            // One that came into the map after its part was looked at is not among them, so it
            // stays. The space knows which of them were committed, reserved or protected since
            // the GC began, and no restore can protect one between this and forgetting it.
            let stored = unreached.into_iter().chain(local);
            let dead = self.space.dead(gc, live, stored);
            state.forget(&dead);
            dead.len() as u64
        };
        // Pages were freed, so segments may be sparse now. Compaction only saves space, so if
        // it fails, GC did not. If its segment may have arrived, the next change saves it.
        let _ = self.compact().await;
        let _ = self.reclaim().await;
        Ok(dead)
    }
}
