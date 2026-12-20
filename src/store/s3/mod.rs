//! A store in S3, or in anything else with an [`ObjectStore`]. The design is in `docs/s3.md`.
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

mod checkpoint;
mod encoding;
mod segment;
#[cfg(test)]
pub(crate) mod sim;
#[cfg(test)]
mod tests;
mod turn;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{BuildHasher, Hasher, RandomState},
    sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use checkpoint::{Checkpoint, Location, SegmentInfo};
use encoding::DatabaseId;
use segment::SegmentHeader;
use turn::Turns;

use super::{
    Commit, Error, Gc, MAIN_BRANCH, ObjectStore, PAGE_SIZE, Page, PageId, PageStore, PinnedRoot,
    Put, Result, Root, Version, space::Space,
};

/// IDs start here, so that no page has ID 0.
const FIRST_PAGE_ID: u64 = 1;

/// Opening reads the segments after the newest checkpoint, so it reads at most this many.
const CHECKPOINT_EVERY: u64 = 100;

fn segment_key(sequence: u64) -> String {
    format!("segment/{sequence:020}")
}

fn checkpoint_key(sequence: u64) -> String {
    format!("checkpoint/{sequence:020}")
}

/// Milliseconds since 1970.
fn now() -> u64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.map_or(0, |time| time.as_millis() as u64)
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
}

impl Default for S3Options {
    fn default() -> Self {
        Self {
            small_segment_bytes: 1 << 20,
            small_segment_age: Duration::from_secs(60 * 60),
            compaction_bytes: 16 << 20,
        }
    }
}

pub struct S3Store<O> {
    objects: O,
    options: S3Options,
    /// Put in every segment that this writes, so that its bytes are its own.
    writer: u64,
    space: Space,
    /// Never locked while waiting for a request.
    state: RwLock<State>,
    turns: Turns,
}

struct State {
    database: DatabaseId,
    /// The newest segment.
    sequence: u64,
    branches: BTreeMap<String, Root>,
    /// Where each page is. The newest record of an ID wins.
    pages: HashMap<PageId, Location>,
    segments: BTreeMap<u64, Segment>,
    /// The sequence of the newest checkpoint, or 0.
    checkpoint: u64,
    /// Only changed by who has the turn.
    unsure: Option<Unsure>,
    taken_over: bool,
    /// How many pages compaction moved, for tests.
    #[cfg(test)]
    moved: usize,
}

/// A segment that is still in the objects.
struct Segment {
    info: SegmentInfo,
    /// How many of its pages the page map has. Not saved, as the page map says it.
    live: u32,
}

/// A change whose segment was sent, but which may not have arrived.
struct Unsure {
    header: SegmentHeader,
    bytes: Vec<u8>,
    /// Pages that compaction moved into it.
    moved: HashSet<PageId>,
}

impl State {
    fn root(&self, branch: &str) -> Result<Root> {
        self.branches
            .get(branch)
            .copied()
            .ok_or_else(|| Error::BranchNotFound(branch.to_owned()))
    }

    /// Takes what a segment has, after the ones before it. A page in `moved` that GC forgot
    /// meanwhile stays forgotten.
    fn apply(&mut self, header: &SegmentHeader, header_length: usize, moved: &HashSet<PageId>) {
        let sequence = header.sequence;
        let mut live = 0;
        for (slot, id) in header.pages.iter().enumerate() {
            if moved.contains(id) && !self.pages.contains_key(id) {
                continue;
            }
            let location = Location {
                segment: sequence,
                slot: slot as u32,
            };
            if let Some(old) = self.pages.insert(*id, location) {
                self.lose(old.segment, sequence);
            }
            live += 1;
            #[cfg(test)]
            if moved.contains(id) {
                self.moved += 1;
            }
        }
        let info = SegmentInfo {
            sequence,
            time: header.time,
            slots: header.pages.len() as u32,
            header_length: header_length as u32,
            // One without live pages, such as one that only changed branches, is dead at once.
            died_at: (live == 0).then_some(sequence),
        };
        self.segments.insert(sequence, Segment { info, live });
        self.branches = header.branches.clone();
        self.sequence = sequence;
    }

    /// GC found these pages dead.
    fn forget(&mut self, ids: &[PageId]) {
        for id in ids {
            if let Some(location) = self.pages.remove(id) {
                self.lose(location.segment, self.sequence);
            }
        }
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

    /// The pages to compact, with where they are now: those of segments with less than half
    /// of their pages live, and of small ones once there are enough of them.
    fn to_compact(&self, now: u64, options: &S3Options) -> Vec<(PageId, Location)> {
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
            if live * 2 < u64::from(segment.info.slots) {
                // The emptiest first: the fewest pages to copy for each segment freed.
                sparse.push((live * 1000 / u64::from(segment.info.slots), *sequence, live));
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
        if chosen.is_empty() {
            return Vec::new();
        }
        let pages = self
            .pages
            .iter()
            .filter(|(_, at)| chosen.contains(&at.segment));
        let mut pages: Vec<_> = pages.map(|(id, at)| (*id, *at)).collect();
        // So that pages next to each other are read together.
        pages.sort_unstable_by_key(|(_, at)| (at.segment, at.slot));
        pages
    }

    /// Checks that the counts of live pages and `died_at` agree with the page map.
    #[cfg(test)]
    fn check(&self) {
        let mut live: HashMap<u64, u32> = HashMap::new();
        for location in self.pages.values() {
            let segment = &self.segments[&location.segment];
            assert!(
                location.slot < segment.info.slots,
                "a page in a missing slot"
            );
            *live.entry(location.segment).or_default() += 1;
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
    /// Those of `pages` that compaction moved, and which are not new.
    moved: HashSet<PageId>,
    /// Then no segment is sent.
    nothing: bool,
}

impl<O: ObjectStore> S3Store<O> {
    /// Opens the database in `objects`, or creates it if there is nothing. Then no one else
    /// can change it any more: whoever opens it last has it.
    pub async fn open(objects: O) -> Result<Self> {
        Self::open_with(objects, S3Options::default()).await
    }

    pub async fn open_with(mut objects: O, options: S3Options) -> Result<Self> {
        // Someone else may create or open it at the same time, and then this starts again.
        for _ in 0..3 {
            let writer = u64::from_le_bytes(random_bytes());
            let loaded = match load(&objects).await? {
                Some(loaded) => loaded,
                None => match create(&objects, writer).await? {
                    Some(loaded) => loaded,
                    None => continue,
                },
            };
            let store = Self {
                objects,
                options: options.clone(),
                writer,
                space: Space::without_reuse(loaded.next_page_id),
                state: RwLock::new(loaded.state),
                turns: Turns::default(),
            };
            // A segment that changes nothing, so that an older writer can no longer write.
            let claim = store.change_reporting(|state| Ok((unchanged(state), ())));
            match claim.await {
                Err(Sent::No(Error::TakenOver)) => objects = store.objects,
                Err(failed) => return Err(failed.into()),
                Ok(()) => return Ok(store),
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
    fn check(&self) {
        self.state().check();
    }

    #[cfg(test)]
    fn moved(&self) -> usize {
        self.state().moved
    }

    /// The segment of the unsure change, for tests.
    #[cfg(test)]
    fn unsure_sequence(&self) -> Option<u64> {
        let state = self.state();
        state.unsure.as_ref().map(|unsure| unsure.header.sequence)
    }

    /// Waits for the turn, settles an unsure change, and then saves the change that `decide`
    /// returns. If `decide` fails, nothing is sent.
    async fn change<T>(&self, decide: impl FnOnce(&State) -> Result<(Change, T)>) -> Result<T> {
        match self.change_reporting(decide).await {
            Err(Sent::Unsure(_)) => Err(Error::CommitUnknown),
            Err(Sent::No(error)) => Err(error),
            Ok(value) => Ok(value),
        }
    }

    /// Like `change`, but says why it is unsure. Opening uses this, as trying again to open
    /// does no harm.
    async fn change_reporting<T>(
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
        let header = SegmentHeader {
            database: self.state().database,
            sequence: self.state().sequence + 1,
            writer: self.writer,
            time: now(),
            next_page_id: self.space.next(),
            branches: std::mem::take(&mut change.branches),
            pages: std::mem::take(&mut ids),
        };
        let bytes = segment::encode(&header, &pages).map_err(Sent::No)?;
        // Before sending, so that if this future is dropped, the next change knows.
        let moved = change.moved;
        self.state_mut().unsure = Some(Unsure {
            header,
            bytes,
            moved,
        });
        match self.send().await {
            // Someone else's segment is where this one should be, so it was not saved.
            Err(Error::TakenOver) => Err(Sent::No(Error::TakenOver)),
            // It may have arrived, and the next change saves it anyway. Whoever asked must not
            // try again, as that could make it twice (see docs/lessons/saved-twice.md).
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
            self.send().await?;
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
        if self.objects.put_new(&key, bytes.clone()).await? == Put::Exists {
            // It can be ours, from a try whose answer was lost.
            let found = self.objects.get(&key).await?;
            if found.as_ref() != Some(&bytes) {
                self.state_mut().taken_over = true;
                return Err(Error::TakenOver);
            }
        }
        let header = {
            let mut state = self.state_mut();
            let unsure = state.unsure.take().expect("a change to send");
            state.apply(&unsure.header, length, &unsure.moved);
            unsure.header
        };
        // Only after the pages can be found, so that a GC that begins now keeps them.
        self.space.committed(header.pages.into_iter());
        self.checkpoint_if_due().await;
        Ok(())
    }

    /// Saves the page map every `CHECKPOINT_EVERY` segments. A checkpoint only makes opening
    /// faster, so if it fails, the next segment tries again.
    async fn checkpoint_if_due(&self) {
        let checkpoint = {
            let state = self.state();
            if state.sequence - state.checkpoint < CHECKPOINT_EVERY {
                return;
            }
            let mut pages: Vec<_> = state.pages.iter().map(|(id, at)| (*id, *at)).collect();
            pages.sort_unstable_by_key(|(id, _)| *id);
            Checkpoint {
                database: state.database,
                sequence: state.sequence,
                time: now(),
                next_page_id: self.space.next(),
                branches: state.branches.clone(),
                segments: state
                    .segments
                    .values()
                    .map(|segment| segment.info)
                    .collect(),
                pages,
            }
        };
        let Ok(bytes) = checkpoint.encode() else {
            return;
        };
        let key = checkpoint_key(checkpoint.sequence);
        if let Ok(Put::Created) = self.objects.put_new(&key, bytes).await {
            self.state_mut().checkpoint = checkpoint.sequence;
        }
    }
}

impl<O: ObjectStore> S3Store<O> {
    /// Moves the live pages of sparse and small segments into a new one, so that reclaim can
    /// delete them. Returns how many pages it moved.
    async fn compact(&self) -> Result<usize> {
        let chosen = self.state().to_compact(now(), &self.options);
        if chosen.is_empty() {
            return Ok(0);
        }
        self.move_pages(chosen).await
    }

    /// Writes these pages into a new segment, unless they moved or GC forgot them meanwhile.
    async fn move_pages(&self, chosen: Vec<(PageId, Location)>) -> Result<usize> {
        let ids: Vec<_> = chosen.iter().map(|(id, _)| *id).collect();
        let pages = self.read(&ids).await?;
        self.change(|state| {
            // Only those that are still where they were: GC may have forgotten some since.
            let mut change = unchanged(state);
            for ((id, location), page) in chosen.into_iter().zip(pages) {
                if state.pages.get(&id) == Some(&location) {
                    change.moved.insert(id);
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

fn unchanged(state: &State) -> Change {
    Change {
        branches: state.branches.clone(),
        pages: Vec::new(),
        moved: HashSet::new(),
        nothing: false,
    }
}

/// What opening found.
struct Loaded {
    state: State,
    next_page_id: u64,
}

/// Reads the newest checkpoint and the segments after it. Returns `None` if there is nothing.
async fn load(objects: &impl ObjectStore) -> Result<Option<Loaded>> {
    let checkpoints = objects.list("checkpoint/", None).await?;
    let (mut state, mut next_page_id, mut database) = match checkpoints.last() {
        Some(key) => {
            let missing = Error::CorruptObject("the newest checkpoint went missing");
            let checkpoint = Checkpoint::decode(&objects.get(key).await?.ok_or(missing)?)?;
            if *key != checkpoint_key(checkpoint.sequence) {
                return Err(Error::CorruptObject("a checkpoint has the wrong name"));
            }
            let pages: HashMap<_, _> = checkpoint.pages.into_iter().collect();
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
                branches: checkpoint.branches,
                pages,
                segments: checkpoint.segments.into_iter().map(segment).collect(),
                checkpoint: checkpoint.sequence,
                unsure: None,
                taken_over: false,
                #[cfg(test)]
                moved: 0,
            };
            (state, checkpoint.next_page_id, Some(checkpoint.database))
        }
        None => {
            let state = State {
                database: DatabaseId([0; 16]),
                sequence: 0,
                branches: BTreeMap::new(),
                pages: HashMap::new(),
                segments: BTreeMap::new(),
                checkpoint: 0,
                unsure: None,
                taken_over: false,
                #[cfg(test)]
                moved: 0,
            };
            (state, FIRST_PAGE_ID, None)
        }
    };
    while let Some((header, length)) = read_header(objects, state.sequence + 1).await? {
        if header.sequence != state.sequence + 1 {
            return Err(Error::CorruptObject("a segment has the wrong name"));
        }
        if *database.get_or_insert(header.database) != header.database {
            return Err(Error::CorruptObject("a segment is from another database"));
        }
        next_page_id = header.next_page_id;
        state.apply(&header, length, &HashSet::new());
    }
    // A segment after the last one found would be lost without this.
    let after = (state.sequence > 0).then(|| segment_key(state.sequence));
    if !objects.list("segment/", after.as_deref()).await?.is_empty() {
        return Err(Error::CorruptObject(
            "a segment is missing, although later ones exist",
        ));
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

/// Returns the header of a segment and its length, or `None` if there is no such segment.
async fn read_header(
    objects: &impl ObjectStore,
    sequence: u64,
) -> Result<Option<(SegmentHeader, usize)>> {
    let key = segment_key(sequence);
    let Some(start) = objects.get_range(&key, 0, PAGE_SIZE as u64).await? else {
        return Ok(None);
    };
    let length = SegmentHeader::length(&start)?;
    let bytes = if length <= start.len() {
        start
    } else {
        let bytes = objects.get_range(&key, 0, length as u64).await?;
        bytes.ok_or(Error::CorruptObject("a segment went missing"))?
    };
    Ok(Some((SegmentHeader::decode(&bytes)?, length)))
}

/// Creates a database with an empty main branch. Returns `None` if someone else was faster.
async fn create(objects: &impl ObjectStore, writer: u64) -> Result<Option<Loaded>> {
    let empty = Root {
        version: Version(0),
        page: None,
    };
    let header = SegmentHeader {
        database: DatabaseId(random_bytes()),
        sequence: 1,
        writer,
        time: now(),
        next_page_id: FIRST_PAGE_ID,
        branches: BTreeMap::from([(MAIN_BRANCH.to_owned(), empty)]),
        pages: Vec::new(),
    };
    let bytes = segment::encode(&header, &[])?;
    let length = bytes.len();
    if objects.put_new(&segment_key(1), bytes).await? == Put::Exists {
        return Ok(None);
    }
    let mut state = State {
        database: header.database,
        sequence: 0,
        branches: BTreeMap::new(),
        pages: HashMap::new(),
        segments: BTreeMap::new(),
        checkpoint: 0,
        unsure: None,
        taken_over: false,
        #[cfg(test)]
        moved: 0,
    };
    state.apply(&header, length, &HashSet::new());
    Ok(Some(Loaded {
        state,
        next_page_id: FIRST_PAGE_ID,
    }))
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

impl<O: ObjectStore> PageStore for S3Store<O> {
    async fn root(&self, branch: &str) -> Result<PinnedRoot> {
        let state = self.state();
        Ok(self.space.pin(state.root(branch)?))
    }

    async fn create_branch(&self, name: &str, from: &str) -> Result<Root> {
        self.change(|state| {
            let root = state.root(from)?;
            if state.branches.contains_key(name) {
                return Err(Error::BranchExists(name.to_owned()));
            }
            let mut change = unchanged(state);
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
            let mut change = unchanged(state);
            change.branches.remove(name);
            Ok((change, ()))
        })
        .await
    }

    async fn allocate(&self, runs: &[u64]) -> Result<Vec<PageId>> {
        Ok(self.space.allocate(runs))
    }

    async fn read(&self, ids: &[PageId]) -> Result<Vec<Page>> {
        let places = {
            let state = self.state();
            let place = |id: &PageId| {
                let location = *state.pages.get(id).ok_or(Error::PageNotFound(*id))?;
                let header_length = state.segments[&location.segment].info.header_length;
                Ok((location, header_length as usize))
            };
            ids.iter().map(place).collect::<Result<Vec<_>>>()?
        };
        // Pages next to each other in a segment are read with one request.
        let mut order: Vec<_> = (0..ids.len()).collect();
        order.sort_by_key(|index| (places[*index].0.segment, places[*index].0.slot));
        let mut pages = vec![None; ids.len()];
        let mut start = 0;
        while start < order.len() {
            let (first, header_length) = places[order[start]];
            let mut end = start + 1;
            while end < order.len() {
                let (next, previous) = (places[order[end]].0, places[order[end - 1]].0);
                if next.segment != first.segment || next.slot > previous.slot + 1 {
                    break;
                }
                end += 1;
            }
            let count = (places[order[end - 1]].0.slot - first.slot + 1) as usize;
            let offset = segment::slot_offset(header_length, first.slot as usize);
            let key = segment_key(first.segment);
            let bytes = self
                .objects
                .get_range(&key, offset, (count * PAGE_SIZE) as u64);
            let missing = Error::CorruptObject("a segment with live pages is missing");
            let bytes = bytes.await?.ok_or(missing)?;
            if bytes.len() != count * PAGE_SIZE {
                return Err(Error::CorruptObject(
                    "a segment has fewer pages than its header",
                ));
            }
            for index in &order[start..end] {
                let slot = (places[*index].0.slot - first.slot) as usize;
                let page = bytes[slot * PAGE_SIZE..][..PAGE_SIZE].try_into();
                pages[*index] = Some(Page::new(page.expect("one page")));
            }
            start = end;
        }
        Ok(pages.into_iter().map(|page| page.expect("read")).collect())
    }

    async fn commit(&self, branch: &str, commit: Commit) -> Result<Root> {
        self.change(|state| {
            // Check everything first, so that a failed commit changes nothing.
            let ids = commit.pages.iter().map(|(id, _)| *id);
            let current = state.root(branch);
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
                && !state.pages.contains_key(&id)
            {
                return Err(Error::InvalidCommit("root page does not exist"));
            }
            let root = Root {
                version: Version(commit.base.version.0 + 1),
                page: commit.root,
            };
            let mut branches = state.branches.clone();
            branches.insert(branch.to_owned(), root);
            let change = Change {
                branches,
                pages: commit.pages,
                moved: HashSet::new(),
                nothing: false,
            };
            Ok((change, root))
        })
        .await
    }

    async fn used_pages(&self) -> Result<u64> {
        Ok(self.state().pages.len() as u64)
    }

    async fn begin_gc(&self) -> Result<Gc> {
        let state = self.state();
        let mut gc = self.space.begin_gc()?;
        gc.roots
            .extend(state.branches.values().filter_map(|root| root.page));
        Ok(gc)
    }

    async fn finish_gc(&self, gc: Gc, live: &HashSet<PageId>) -> Result<u64> {
        let dead = {
            let mut state = self.state_mut();
            let dead = self.space.dead(gc, live, state.pages.keys().copied());
            state.forget(&dead);
            dead.len() as u64
        };
        // Pages were freed, so segments may be sparse now. Compaction only saves space, so if
        // it fails, GC did not. If its segment may have arrived, the next change saves it.
        let _ = self.compact().await;
        Ok(dead)
    }
}
