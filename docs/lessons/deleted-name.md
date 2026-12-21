# A deleted object frees its name

Found in December 2026 while designing reclaim for `S3Store`, before it was written.

## What went wrong

Nothing yet, but it would have: a writer that another one replaced could have reported a commit
as saved that no reader would ever see.

## Why

`S3Store` stops old writers with names. Each segment is created only if its name is free, and
the new writer creates the next name when it opens. So the old writer's next segment always found
its name taken, and failed with `TakenOver`.

Reclaim deletes old segments, and then their names are free again:

1. Writer A is paused, at segment 50.
2. Writer B opens, claims segment 51, writes on, and writes a checkpoint at 200.
3. An hour later, reclaim deletes segment 51, which died at once.
4. A wakes up and creates segment 51. The name is free, so it works.
5. Opening starts at checkpoint 200, so nobody reads segment 51.

## The rule

**A fence made of names stops working where names are deleted.** Something must stay that the old
writer can see. Here that is the newest checkpoint: deleting a segment needs a checkpoint after it,
and the newest is never deleted. A writer that has had no proof for half of the retention that it
is the newest looks for a newer checkpoint after it creates a segment.

## Guarded by

`a_writer_back_from_a_long_pause_cannot_write_where_reclaim_deleted`, which fails without the
check, and the stale writers of `simulate_s3_with_random_faults`.
