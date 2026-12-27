# A late upload with a new name

Found in December 2026 by `simulate_queue_for_long` at night, with seed 1798324918380651883.

## What went wrong

A restore to 10:05 gave the state of 10:02, without an error. A commit at 10:04 was missing.

## Impact

**Serious, but very rare.** Wrong data after a restore, and only the time of the last change showed
it.

- **Who:** databases with a local log, in files or in S3.
- **When:** the upload of a log failed after a flush. Then a restore began, and before it had its
  turn again, a commit came and another segment was written, such as one of a compaction. Any
  later restore to a time between that flush and the next one was then too old.
- **What is damaged:** nothing that was there. Only the restored branch is older than asked for.
- **Repair:** delete that branch. The log with the changes is in S3, under the number of the next
  flush, so a version with the fix restores right.
- **Since:** 24 December 2026, when a restore began to use the log. It was not released.

## Why

A restore takes the last segment before the time, and goes on with the first log after it. So the
number of a log says: all that is in here was before this segment, and it goes back to the log
before.

1. Flush writes segment 77. The upload of its log fails, which is allowed: the next one has it.
2. A commit goes into a new file of the log.
3. Compaction writes segment 78.
4. A restore uploads the log that is waiting, so that it is exact. It named it after the newest
   segment: `log/78`.
5. The next flush writes segment 79, and `log/79` has the commit.
6. A restore to a time after segment 77 takes `log/78` for the changes since then. It has only
   older ones, and they end at the same state as the segment, so nothing looks wrong.

The upload asked "what is the newest segment?" when it meant "which flush are these files of?".
Right after a flush, both are the same, and that was the only place when it was written.

## The rule

**A name that others calculate with is decided when the thing is made, not when it is sent.** If
something can be sent later, keep its name with it. "The newest" is another one by then.

In the code, the store remembers the segment of the last flush next to the file of the log that it
flushed through (`State::flushed_at`), and `upload_log` uses that.

## Guarded by

`a_log_that_is_uploaded_late_is_not_taken_for_later_changes`, and the simulations of SQL, which
restore while others work.
