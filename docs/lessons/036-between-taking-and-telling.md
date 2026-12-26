# Between taking and telling

Found in December 2026 by `threads_move_money_with_a_local_log`, in one of about 30 runs, while the
computer was busy.

## What went wrong

GC failed with "page 20211 not found".

## Impact

**Serious, but rare.** For a moment, the database in S3 missed pages.

- **Who:** every database with a local log, in files or in S3.
- **When:** a commit and the beginning of a GC both came within the few milliseconds in which a flush
  reads and compresses its pages.
- **What is damaged:** the state that this flush saved in S3. While the server runs, only GC fails.
  But if the disk is lost before the next flush, the database cannot be read completely. A restore
  to just that time can fail too.
- **Repair:** the next flush saves a complete state.

## Why

1. A flush takes the newest branches and their pages from the local log.
2. It reads the pages, and makes a segment of them. That takes a few milliseconds.
3. It remembers the segment as unsure. Only from here on did GC know its branches.

If a commit replaced some of the pages between 1 and 3, and a GC began there, no branch that GC knew
had them any more, so it forgot them. The segment then arrived with branches whose pages were gone.

The simulation could not find it. It lets others continue only where the code waits, and nothing
waits between 1 and 3.

## The rule

**Who takes something says so in the same step**, under the same lock. Not after the work that
follows.

**A failure that comes once is not bad luck until it is explained.** 24 more runs all passed.
Making the suspected gap 5 ms longer let 7 of 12 fail, which proved the reason, and later the fix.

## Guarded by

`gc_keeps_what_a_flush_has_just_taken`, which runs a GC exactly there.
