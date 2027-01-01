# A segment that is not there yet

Found in January 2027, by `only_the_checkpoints_that_a_restore_can_need_are_kept`, while pages
that a commit replaced began to be forgotten without a GC.

## What went wrong

Nothing yet, but it would have: every reclaim would have written a checkpoint, which is the whole
page map. The server runs reclaim every few minutes. A checkpoint is meant to be written after
100 segments.

## Impact

**Moderate.** Slow, and more to store, but the data was right.

- **Who:** every database that is written to, more so the larger it is: a checkpoint takes 1 to
  2 MB for each GB of pages.
- **When:** always, once pages are forgotten after every flush.
- **Repair:** none needed. The checkpoints that are too many are deleted after the retention.
- **Since:** never on `master`. The test failed before the change was done.

## Why

A segment whose last page is forgotten gets `died_at`: the segment after the newest, which does
not exist yet. Reclaim asks when that segment was written, to know whether the retention is
over. It gets no answer for a segment that is not there, and took that to mean one thing: the
segment was deleted, so it is older than the retention.

A segment that does not exist yet gives the same answer. So a segment that died a second ago
looked as if it had died long ago, and reclaim wrote a checkpoint to be allowed to delete it.

This was there before. A GC ran rarely, and the next segment came soon after it, so a reclaim
almost never ran in between. Forgetting after every flush made the rare case the usual one.

## The rule

**"Not there" has two meanings: gone, and not yet.** Ask which one it is before acting on it.

**What was rare can become usual.** When something runs far more often than before, look again
at what was only right because it was rare.

## Guarded by

`only_the_checkpoints_that_a_restore_can_need_are_kept`, which fails without the fix in
`reclaim_now` in `src/store/s3/mod.rs`.
