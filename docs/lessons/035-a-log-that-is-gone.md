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
knows when that change was. The time of the last flush itself still works.

At first, the exact time of any segment worked. That was wrong too: opening and compaction also write
segments, with the state of the last flush, while the log already had more. So a restore to just that
millisecond could still give older data without an error. Found by failing each operation of the disk.

The first fix looked at every segment and log up to the newest. The simulation of SQL showed two
mistakes in that, once it restored while others work:

- A restore to just now could fail while another flush was still uploading its log, although that
  log only had later changes.
- A server that was replaced, and did not know it yet, could read a log of the new one. The pages in
  it have IDs that the old one also uses. This one was there before the fix. Nothing of it could
  get into S3, but whoever used the old server could see wrong data or a strange error.

Now a restore ignores all that is newer than the segment that it waited for itself.

## Guarded by

`a_restore_with_a_longer_retention_says_that_the_log_is_deleted`,
`a_restore_does_not_read_the_log_of_a_server_that_took_over`, `simulate_sql`, and the tests in
`every_step`.
