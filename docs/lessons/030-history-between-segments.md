# GC forgot what only the history needs

Found in December 2026 by the simulation in `src/store/s3/sim.rs`, before it was released.

## What went wrong

A restore worked, but the branch that it made could not be read: one of its pages was in no page
map.

## Why

A restore takes the pages of the last segment before the time, and what the log has after it.

1. A restore makes the branch `old`, whose tree has page 4. Only the log knows that branch yet.
2. A commit to `old` makes a new tree, which does not have page 4 any more.
3. GC runs. It keeps the pages of every branch now, and of every branch in the newest segment.
   None has page 4, so GC forgets it.
4. Reclaim saves a checkpoint of the newest segment, without page 4.
5. A restore to a time between 1 and 2 starts from that checkpoint, and page 4 is missing.

Before the log was kept as history, nobody could go back to a time between two segments, so this
was right.

## The rule

**When more of the past can be reached, look again at everything that deletes.** Its rule was only
right for what could be reached before.

In the code, GC flushes first if something else than a commit is only in the log
(`Local::has_other_changes`). Then the state is in a segment, and a later checkpoint is not used
for a time before it.

## Guarded by

`gc_keeps_what_a_branch_of_a_restore_had_before_the_next_flush`,
`a_restore_gives_exactly_what_there_was_at_any_time` and `simulate_s3_with_seeds_that_failed`.
