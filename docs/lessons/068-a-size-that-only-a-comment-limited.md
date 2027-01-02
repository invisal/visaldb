# A size that only a comment limited

Found in January 2027, by reading the code for a review of how the database is laid out in S3.
No one had it.

## What went wrong

A flush writes everything that the local log has into one segment. The client for S3 says in a
comment that "a segment is at most a few tens of MB", and gives each request 60 s for that.
Nothing made it true.

A commit is safe once it is in the local log, so commits go on while S3 cannot be reached. After
hours without it, such as with a key that expired, the log has hours of changes. The first flush
then takes all of them:

- It reads every page into memory at once. With more than fits, the system ends the server. The
  next start replays the log and flushes again, so it ends again.
- With less, the segment and the log of the flush are each one request, which has to arrive in
  60 s.
- Above 4 GB of pages, it fails with `too many pages for one segment`, and each try after that
  has more.

None of these ends by itself. Meanwhile every commit was confirmed, and was on one disk only.

## Impact

**Serious**, if it had happened: a database that can no longer flush, with its newest changes
only on a local disk. It needed S3 to be away for long enough, and enough changes meanwhile. Found
before anyone had it, and not reproduced: it is from reading the code.

## Why

The flush was measured with S3 working, where 16 MB or 10 s is all that ever waits. What it takes
grows with the time that S3 is away, and no test kept S3 away for long while changes went on.

## The rule

**A size that something counts on needs a limit in the code, not in a comment.** If the only
limit is "it is flushed before it gets large", ask what happens while it cannot be flushed.

**What cannot be made safe must be refused, not collected.** `flush_limit` (256 MB) is how much
may wait. A commit that finds more flushes first, and fails if that fails.

## Guarded by

In `src/store/s3/tests.rs`: `a_commit_flushes_first_when_the_log_is_full`,
`a_full_log_takes_no_commit_while_the_storage_fails` and
`a_commit_waits_for_the_flush_that_is_on_its_way_when_the_log_is_full`.

Not guarded: that a flush of 256 MB fits in memory and in one request on a slow line. The time
for a request now grows with its size (`attempt_timeout` in `s3/src/lib.rs`), which is not
tested against a real S3.
