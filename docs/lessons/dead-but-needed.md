# Dead but needed

Found in December 2026 while writing restores, in reclaim, which was written before them.

## What went wrong

Restoring to a time could have given an older state, without any error.

## Why

Reclaim deleted a segment once all of its pages had been dead for longer than the retention. A
segment has more than pages: its header says what the branches were. A change that writes no
page, such as deleting the last row of a database or dropping a branch, makes a segment that is
dead at once.

1. At 9:00, the last rows are deleted. That segment has no pages.
2. Nothing changes until 14:00. The retention is an hour, so reclaim deletes the segment of 9:00.
3. Someone restores to 13:30. The last segment before that is now the one of 8:59, and it still
   has the rows.

## The rule

**What makes an object garbage must look at everything in it.** Here, a restore starts from a
checkpoint, and reads every header after it. So reclaim only deletes what had died by the
checkpoint that the oldest possible restore starts from, and keeps all after it.

## Guarded by

`reclaim_keeps_the_state_of_the_oldest_time_that_a_restore_can_go_back_to`, and restores in
`simulate_s3_with_random_faults`. Both fail with the old rule.
