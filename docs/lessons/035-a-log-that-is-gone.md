# A log that is gone

Found in December 2026 by `src/store/s3/sim/every_step.rs`, in its check with a longer retention.

## What went wrong

A restore to 10:05 gave the state of 10:02, without an error.

## Impact

**Serious, but rare.** Wrong data after a restore, and only the time of the last change showed it.

- **Who:** databases with a local log, in files or in S3.
- **When:** the retention was made longer, and then someone restored to a time before the old one.
  Or the disk was lost before a log was uploaded, and someone restored to a time that it had.
- **What is damaged:** nothing that was there. Only the restored branch is older than asked for.
- **Repair:** delete that branch. The changes in between are gone.

## Why

A restore takes the last segment before the time, and goes on with the first log after it.

1. Reclaim deletes the logs older than the retention. It keeps the newest checkpoint before that
   time and the segments after it, which are older.
2. The retention is made longer, so a restore may go back to between those segments.
3. There is no log for that time. The restore took that for "nothing changed since the segment".

A missing log is normal if nothing changed, or if there was no local log. So it was no error.

## The rule

**"There is none" and "it was deleted" must not look the same.** If something can be missing for a
good reason, look for a sign that it was there. Here, that is the first segment after it with other
branches: if a server with a local log wrote it, there were changes that a log should have.

It is not enough to look at the next segment only. Opening after a crash first writes one that
changes nothing, and then flushes what the log had.

The price: if a disk was lost, a restore to just before the first lost change fails too, as nobody
knows when that change was. The time of the segment itself still works.

## Guarded by

`a_restore_with_a_longer_retention_says_that_the_log_is_deleted`, and the tests in `every_step`.
