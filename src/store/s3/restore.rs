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
//! With a local log, the state between two segments is known too: the log of each flush is
//! uploaded, and has every change since the flush before, with its time and its pages. So a
//! restore continues from the last segment with the first log after it, up to the time. The
//! pages that this needs and that no segment has are written again.
//!
//! Reclaim waits meanwhile, and a GC keeps the pages, as they are protected until a branch has
//! them.

use super::{log::read_history, *};
use crate::store::{Restore, RestoreTo, space::Protected};

/// Most page map entries in one segment, so that its header does not get too large.
const MOST_ENTRIES: usize = 1 << 20;

/// How many segments before the one that was found can have the log with the newest change. One
/// request lists 1000 names, and the first log after the segment should be among them.
const LOOK_BACK: u64 = 500;

/// The database as it was at some time.
struct Past {
    branches: BTreeMap<String, Root>,
    /// Of the last segment before.
    pages: HashMap<PageId, Location>,
    /// Made after that segment. A later one can have them too.
    logged: Vec<(PageId, Page)>,
    /// The time of the change that brought the branches to what they are.
    changed: u64,
}

fn deleted() -> Error {
    let reason = "the history of that time has been deleted";
    Error::InvalidQuery(reason.to_owned())
}

impl State {
    /// The last segment at or before `time`, in milliseconds, and the checkpoint from which to
    /// build its page map, or 0 to start from nothing.
    pub(super) fn at(&self, time: u64) -> Result<(u64, u64)> {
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

    /// The earliest time that a restore can go back to, if none can go back before `cutoff`:
    /// that, or when the database was created. `None` if some of the history after it is
    /// missing, as after the retention was made longer.
    pub(super) fn oldest(&self, cutoff: u64) -> Option<u64> {
        if self.at(cutoff).is_ok() {
            return Some(cutoff);
        }
        self.time_of(1).filter(|created| *created > cutoff)
    }

    /// Adds a page back to the page map, in segment `at`. The caller has checked that the
    /// segment of the page is there.
    pub(super) fn bring_back(&mut self, id: PageId, location: Location, at: u64) {
        let segment = self.segments.get_mut(&location.segment);
        let segment = segment.expect("a page is in a known segment");
        segment.live += 1;
        segment.info.died_at = None;
        self.since.bring_back(id);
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
        let saved = {
            let _turn = self.turns.take().await;
            self.settle().await?;
            if self.log.is_some() {
                // If that failed, better no restore than one that is less exact.
                self.upload_log().await?;
            }
            self.state().sequence
        };

        let mut past = self.past(restore.time, saved).await?;
        let root = past.branches.get(restore.from).copied();
        let root = root.ok_or_else(|| Error::BranchNotFound(restore.from.to_owned()))?;
        let logged = std::mem::take(&mut past.logged);
        let is_logged = |page| logged.iter().any(|(id, _)| *id == page);
        if let Some(page) = root.page
            && !past.pages.contains_key(&page)
            && !is_logged(page)
        {
            return Err(Error::CorruptObject("an old root is in no segment"));
        }
        self.check_old_segments(&past.pages).await?;
        // Until the end, as the branch is what keeps the pages after that.
        let logged_ids = logged.iter().map(|(id, _)| *id);
        let (_protected, mut missing) = self.bring_back(logged_ids, past.pages)?;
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
            // No GC can forget one that is there now.
            change.pages = logged;
            change.pages.retain(|(id, _)| !state.is_kept(*id));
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

    /// Reads what the database was at `time`. Segment `saved` has every change up to then.
    async fn past(&self, time: u64, saved: u64) -> Result<Past> {
        let (found, base) = self.state().at(time)?;
        let mut past = Past {
            branches: BTreeMap::new(),
            pages: HashMap::new(),
            logged: Vec::new(),
            changed: 0,
        };
        if base > 0 {
            let on = self.state().bases.get(&base).copied();
            let Some((checkpoint, _)) = read_checkpoint(&self.objects, base, on).await? else {
                return Err(self.missing_history().await);
            };
            let info = checkpoint.segments.iter().rev();
            let written = info.clone().find(|info| info.sequence == base);
            if written.map_or(checkpoint.time, |info| info.time) > time {
                // Its segment is deleted, and only now we know when it was.
                return Err(deleted());
            }
            past.changed = checkpoint.changed;
            past.branches = checkpoint.branches;
            past.pages = checkpoint.pages.into_iter().collect();
        }
        let mut headers = Headers::new(&self.objects, base + 1..=found);
        while let Some(header) = headers.next().await {
            let Some((header, _)) = header? else {
                return Err(self.missing_history().await);
            };
            if header.branches != past.branches {
                past.changed = header.time;
            }
            past.pages.extend(header.places());
            past.branches = header.branches;
            past.pages.extend(header.restored);
        }
        self.continue_with_log(&mut past, found, saved, time)
            .await?;
        Ok(past)
    }

    /// Goes on from the state of segment `found` to that of `time`, with the first log after
    /// it. That one has every change since then: a flush whose log was not uploaded leaves it to
    /// the next. If there is none, the database had no local log, nothing changed, or the log is
    /// gone, and that is an error.
    async fn continue_with_log(
        &self,
        past: &mut Past,
        found: u64,
        saved: u64,
        time: u64,
    ) -> Result<()> {
        // A flush has everything until its time. Opening and compaction write segments too, but
        // with the state of the last flush, while the log can have more.
        let is_exact = past.changed == time && self.state().time_of(found) == Some(time);
        let last_change = |states: &[LoggedState]| {
            let mut changes = states.iter().filter(|state| state.change.is_some());
            changes.next_back().map(|state| state.time)
        };
        // Also some before it, as the last of those has the newest change before the segment.
        let start = found.saturating_sub(LOOK_BACK);
        let mut keys = self.objects.list("log/", Some(&log_key(start))).await?;
        // Later ones only have later changes. They can also be of another server that has taken
        // over, whose pages can have the same IDs as some of this one.
        keys.retain(|key| *key <= log_key(saved));
        let before = keys.partition_point(|key| *key <= log_key(found));
        let mut states = match keys.get(before) {
            Some(key) => self.history(key).await?.ok_or_else(deleted)?,
            None => Vec::new(),
        };
        // If the log begins with what the segment has, nothing came in between.
        let is_complete = states
            .first()
            .is_some_and(|state| state.branches == past.branches);
        // It can also begin before the segment. Then all that is before it is there already.
        let until = states.iter().rposition(|state| state.time <= time);
        states.truncate(until.map_or(0, |last| last + 1));
        if let Some(changed) = last_change(&states) {
            past.changed = changed;
        } else if let Some(key) = keys[..before].last()
            && let Some(states) = self.history(key).await?
        {
            // A segment only knows when it was flushed.
            past.changed = last_change(&states).unwrap_or(past.changed);
        }
        if states.is_empty() {
            return match is_complete || is_exact {
                true => Ok(()),
                false => self.check_nothing_is_missing(past, found, saved).await,
            };
        }
        let mut local = Local::new(BTreeMap::new());
        for state in states {
            local.replay(state);
        }
        past.branches = std::mem::take(&mut local.branches);
        for (id, page) in &local.pages {
            if !local.replaced.contains(id) && !past.pages.contains_key(id) {
                past.logged.push((*id, page.read()?));
            }
        }
        past.logged.sort_unstable_by_key(|(id, _)| *id);
        Ok(())
    }

    /// Fails if there can have been changes after segment `found` that no log has.
    /// Reclaim can delete a log before the segments around it, and a longer retention then
    /// allows a time in between. Or the disk was lost before the log was uploaded.
    async fn check_nothing_is_missing(&self, past: &Past, found: u64, saved: u64) -> Result<()> {
        // Not only the next one: opening after a crash first writes a segment without changes.
        // But none after `saved`: those have only later changes, and their log can still be on
        // its way.
        let mut headers = Headers::new(&self.objects, found + 1..=saved);
        while let Some(header) = headers.next().await {
            let Some((header, _)) = header? else {
                return Err(self.missing_history().await);
            };
            if header.branches == past.branches {
                continue;
            }
            // Without a local log, every change is a segment, so there was none before this.
            if header.log == 0 {
                return Ok(());
            }
            let reason = "the history of that time has been deleted or lost";
            return Err(Error::InvalidQuery(reason.to_owned()));
        }
        Ok(())
    }

    /// Every state in an uploaded log, or `None` if it does not exist.
    async fn history(&self, key: &str) -> Result<Option<Vec<LoggedState>>> {
        let database = self.state().database;
        let bytes = self.objects.get(key).await?;
        bytes.map(|bytes| read_history(bytes, database)).transpose()
    }

    /// The error when an old object is gone. After opening, segments that were deleted after
    /// the newest checkpoint still seem to be there.
    async fn missing_history(&self) -> Error {
        match self.missing_segment().await {
            Error::CorruptObject(_) => deleted(),
            error => error,
        }
    }

    /// Fails if a page that is not in use now is in a segment that reclaim has deleted.
    ///
    /// Reclaim only deletes what no restore within the retention needs. But the retention can
    /// have been shorter before, and the full checkpoint that a newer one is read on top of is
    /// kept for that one, with pages of segments that are gone. After opening, a segment that
    /// was deleted since the newest checkpoint still seems to be there, so only asking for it
    /// tells. A segment with pages in use is never deleted, so only the dead ones are asked for.
    async fn check_old_segments(&self, pages: &HashMap<PageId, Location>) -> Result<()> {
        let dead: BTreeSet<u64> = {
            let state = self.state();
            let unused = pages.iter().filter(|(id, _)| !state.has_page(**id));
            let is_dead = |segment: &u64| {
                let known = state.segments.get(segment);
                known.is_none_or(|segment| segment.info.died_at.is_some())
            };
            unused.map(|(_, at)| at.segment).filter(is_dead).collect()
        };
        for segment in dead {
            let first = self.objects.get_range(&segment_key(segment), 0, 1).await?;
            if first.is_none() {
                return Err(deleted());
            }
        }
        Ok(())
    }

    /// Adds the pages that GC has forgotten since to the page map, and returns them. No GC
    /// forgets any of `pages` or `logged` until what this returns is dropped.
    pub(super) fn bring_back(
        &self,
        logged: impl Iterator<Item = PageId>,
        pages: HashMap<PageId, Location>,
    ) -> Result<(Protected, Vec<PageId>)> {
        // Before looking, so that no GC forgets one after that.
        let ids = pages.keys().copied().chain(logged).collect();
        let protected = self.space.protect(ids);
        let mut state = self.state_mut();
        // The old root can have pages that a commit replaced since, and that wait to be
        // forgotten. From here on they wait for a GC, which knows what is protected.
        state.retired.share(self.space.next());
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
        Ok((protected, missing.into_iter().map(|(id, _)| id).collect()))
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
