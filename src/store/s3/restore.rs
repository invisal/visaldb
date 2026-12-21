//! Going back to an earlier state.
//!
//! The header of a segment has the root of every branch, and a root with its pages is a whole
//! database. So a restore reads no pages. It only has to know where the pages of that time
//! are, as GC may have forgotten them since:
//!
//! 1. Find the last segment at or before the time.
//! 2. Build the page map of that segment: from the checkpoint before it, and the headers after
//!    that one.
//! 3. Bring back what the page map of today lacks, in memory and in a segment of its own. That
//!    changes no branch, so if the restore fails after it, this is only garbage.
//! 4. Point a branch to the old root, like any other change.
//!
//! Reclaim waits meanwhile. A GC keeps the pages, as the old root is pinned.

use super::*;
use crate::store::{Restore, RestoreTo};

/// Most page map entries in one segment, so that its header does not get too large.
const MOST_ENTRIES: usize = 1 << 20;

/// The database as it was after one segment.
struct Past {
    branches: BTreeMap<String, Root>,
    pages: HashMap<PageId, Location>,
    /// The time of the segment that brought the branches to what they are. In a segment after
    /// it, they did not change.
    changed: u64,
}

fn deleted() -> Error {
    let reason = "the history of that time has been deleted";
    Error::InvalidQuery(reason.to_owned())
}

impl State {
    /// The last segment at or before `time`, in milliseconds, and the checkpoint from which to
    /// build its page map, or 0 to start from nothing.
    fn at(&self, time: u64) -> Result<(u64, u64)> {
        let mut segments = self.segments.iter().rev();
        let segment = segments.find(|(_, segment)| segment.info.time <= time);
        let segment = segment.map_or(0, |(sequence, _)| *sequence);
        // The segment of a checkpoint can be deleted. Then it is older than the retention.
        let is_before = |sequence: &&u64| self.time_of(**sequence).is_none_or(|at| at <= time);
        let checkpoint = self.checkpoints.iter().rev().find(is_before);
        let found = segment.max(checkpoint.copied().unwrap_or(0));
        if found == 0 {
            return Err(match self.segments.contains_key(&1) {
                true => Error::InvalidQuery("the database did not exist at that time".to_owned()),
                false => deleted(),
            });
        }
        let base = self.checkpoints.range(..=found).next_back();
        let base = base.copied().unwrap_or(0);
        // The one after it shows that there was none in between. With a longer retention than
        // before, some of them can be missing.
        let last = (found + 1).min(self.sequence);
        if (base + 1..=last).any(|sequence| !self.segments.contains_key(&sequence)) {
            return Err(deleted());
        }
        Ok((found, base))
    }

    /// Adds a page back to the page map, in segment `at`. The caller has checked that the
    /// segment of the page is there.
    pub(super) fn bring_back(&mut self, id: PageId, location: Location, at: u64) {
        let segment = self.segments.get_mut(&location.segment);
        let segment = segment.expect("a page is in a known segment");
        segment.live += 1;
        segment.info.died_at = None;
        if let Some(old) = self.pages.insert(id, location) {
            self.lose(old.segment, at);
        }
    }
}

impl<O: ObjectStore> S3Store<O> {
    /// See [`PageStore::restore`].
    pub(super) async fn go_back(&self, restore: Restore<'_>) -> Result<u64> {
        let now = now();
        if restore.time > now {
            return Err(Error::InvalidQuery("that time is in the future".to_owned()));
        }
        let retention = self.options.retention.as_millis() as u64;
        if restore.time < now.saturating_sub(retention) {
            return Err(Error::InvalidQuery(format!(
                "that time is longer ago than the retention of this database, which is {}",
                show(self.options.retention)
            )));
        }
        // Before the work, and again when the branch changes.
        check_names(self.state().current(), &restore)?;
        // From here on, nothing that this needs is deleted.
        let _reclaim_turn = self.reclaim_turns.take().await;
        // So that a time just now finds the changes of just before.
        self.flush().await?;
        if self.log.is_none() {
            let _turn = self.turns.take().await;
            self.settle().await?;
        }

        let past = self.past(restore.time).await?;
        let root = past.branches.get(restore.from).copied();
        let root = root.ok_or_else(|| Error::BranchNotFound(restore.from.to_owned()))?;
        if root
            .page
            .is_some_and(|page| !past.pages.contains_key(&page))
        {
            return Err(Error::CorruptObject("an old root is in no segment"));
        }
        // Until the end, as the branch is what keeps the pages after that.
        let (_pin, mut missing) = self.bring_back(root, past.pages)?;
        missing.sort_unstable();
        for ids in missing.chunks(MOST_ENTRIES) {
            // If this is unsure, nothing has changed, so whoever asked can try again.
            self.segment_change(|state| Ok((entries(state, ids), ())))
                .await?;
        }

        self.change(|state| {
            let branches = state.current();
            check_names(branches, &restore)?;
            let mut change = Change::of(branches);
            match restore.to {
                RestoreTo::New(name) => {
                    change.branches.insert(name.to_owned(), root);
                }
                RestoreTo::Same { keeping } => {
                    let current = state.root(restore.from)?;
                    if let Some(name) = keeping {
                        change.branches.insert(name.to_owned(), current);
                    }
                    let restored = Root {
                        // It is a change like any other, so transactions notice it.
                        version: Version(current.version.0 + 1),
                        page: root.page,
                    };
                    change.branches.insert(restore.from.to_owned(), restored);
                }
            }
            Ok((change, ()))
        })
        .await?;
        Ok(past.changed)
    }

    /// Reads what the database was at `time`.
    async fn past(&self, time: u64) -> Result<Past> {
        let (found, base) = self.state().at(time)?;
        let mut past = Past {
            branches: BTreeMap::new(),
            pages: HashMap::new(),
            changed: 0,
        };
        if base > 0 {
            let Some(bytes) = self.objects.get(&checkpoint_key(base)).await? else {
                return Err(self.missing_history().await);
            };
            let checkpoint = Checkpoint::decode(&bytes)?;
            let info = checkpoint.segments.iter().rev();
            let written = info.clone().find(|info| info.sequence == base);
            past.changed = written.map_or(checkpoint.time, |info| info.time);
            if past.changed > time {
                // Its segment is deleted, and only now we know when it was.
                return Err(deleted());
            }
            past.branches = checkpoint.branches;
            past.pages = checkpoint.pages.into_iter().collect();
        }
        let mut headers = Headers::new(&self.objects, base + 1..=found);
        while let Some(header) = headers.next().await {
            let Some((header, _)) = header? else {
                return Err(self.missing_history().await);
            };
            let sequence = header.sequence;
            if header.branches != past.branches {
                past.changed = header.time;
            }
            past.branches = header.branches;
            for (slot, id) in header.pages.iter().enumerate() {
                let slot = slot as u32;
                let segment = sequence;
                past.pages.insert(*id, Location { segment, slot });
            }
            past.pages.extend(header.restored);
        }
        Ok(past)
    }

    /// The error when an old object is gone. After opening, segments that were deleted after
    /// the newest checkpoint still seem to be there.
    async fn missing_history(&self) -> Error {
        match self.missing_segment().await {
            Error::CorruptObject(_) => deleted(),
            error => error,
        }
    }

    /// Adds the pages that GC has forgotten since to the page map, and returns them. No GC
    /// forgets any of `pages` until the returned pin is dropped.
    fn bring_back(
        &self,
        root: Root,
        pages: HashMap<PageId, Location>,
    ) -> Result<(PinnedRoot, Vec<PageId>)> {
        let mut state = self.state_mut();
        let missing: Vec<_> = pages
            .iter()
            .filter(|(id, _)| !state.has_page(**id))
            .map(|(id, location)| (*id, *location))
            .collect();
        // Reclaim only deletes what was dead at the checkpoint before the oldest time that a
        // restore can go back to. So this is only for a retention that was shorter before.
        let is_known = |(_, at): &(PageId, Location)| state.segments.contains_key(&at.segment);
        if !missing.iter().all(is_known) {
            return Err(deleted());
        }
        let at = state.sequence + 1;
        for (id, location) in &missing {
            state.bring_back(*id, *location, at);
        }
        // For a GC that began before, which does not know this root. One that begins later
        // finds the pin. Both need the state, so neither can be in between.
        self.space.committed(pages.into_keys());
        let pin = self.space.pin(root);
        Ok((pin, missing.into_iter().map(|(id, _)| id).collect()))
    }
}

/// A segment that brings these pages back. It says where they are now, as compaction may have
/// moved some.
fn entries(state: &State, ids: &[PageId]) -> Change {
    let mut change = unchanged(state);
    change.kind = Kind::Restored;
    let place = |id: &PageId| state.pages.get(id).map(|location| (*id, *location));
    change.restored = ids.iter().filter_map(place).collect();
    change
}

/// Fails if a branch is missing, or one with a new name exists.
fn check_names(branches: &BTreeMap<String, Root>, restore: &Restore<'_>) -> Result<()> {
    let new = match restore.to {
        RestoreTo::New(name) => Some(name),
        RestoreTo::Same { keeping } => {
            if !branches.contains_key(restore.from) {
                return Err(Error::BranchNotFound(restore.from.to_owned()));
            }
            keeping
        }
    };
    match new {
        Some(name) if branches.contains_key(name) => Err(Error::BranchExists(name.to_owned())),
        _ => Ok(()),
    }
}

fn show(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let units = [(24 * 3600, "days"), (3600, "hours"), (60, "minutes")];
    let unit = units.iter().find(|(length, _)| seconds >= 2 * length);
    let (length, name) = unit.unwrap_or(&(1, "seconds"));
    format!("{} {name}", seconds / length)
}
