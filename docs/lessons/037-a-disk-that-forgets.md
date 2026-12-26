# A disk that forgets

Found in December 2026 by `src/store/s3/log/on_fake_disk.rs` and `src/store/s3/sim/every_step.rs`,
the first tests with a disk that loses what was not synced.

## What went wrong

After a disk error or a crash, and then a power failure, the local log could lose confirmed changes,
or the database refused to open.

## Impact

**Serious, but very rare.** Most of these need two or three failures in a row.

- **Who:** every database with a local log, in files or in S3.
- **When:** see the list below. A server that only crashes, on a disk that works, was safe.
- **What is damaged:** the changes since the last flush. What is in segments is safe.
- **Repair:** none for changes that are lost. If the log is damaged before its end, moving it away
  opens the database as of the last flush.

## Why

There were five mistakes:

1. **The directory of the log was never synced into the one above it.** A new database could lose
   its whole log if the power failed soon after it was created. This needs no other failure.
2. **A record that was found when opening was trusted.** It may have been written, but never synced.
   Later changes were built on it, in the next file.
3. **A write that failed left half a record**, and then a new file came after it. Only the last file
   may have a torn end, so the database did not open again.
4. **A new file that failed stayed there.** Changes went on in the file before it. The next start
   took the state in the new file for the newest, and the changes were gone.
5. **Zeros over a torn end were trusted.** Opening wrote them, and the sync failed. The next try to
   open read zeros and saw nothing to do, but on the disk, the end was still torn. The first version
   of the fix for 2 and 3 had this mistake too.

2 and 5 are [lesson 001](001-failed-sync.md) again, which we knew, but only used elsewhere.

## The rule

**What can be read is not what is on the disk.** Whoever opens a file writes again what they need
from it, also zeros, and syncs that, before anything is built on it.

**A new name needs a sync of its directory**, and so does each new directory above it.

**After a failure, clean up before going on, or do not go on.** The log takes no change until what
the failed write left is gone.

## Guarded by

`what_the_log_confirmed_survives_any_failure`,
`opening_that_failed_leaves_nothing_that_only_looks_clean`, and
`every_request_goes_wrong_once_with_a_local_log`, which also lets each operation of the disk fail.

We removed each sync of the log in turn. The tests notice 8 of the 11. The other 3 are not needed, as
another sync comes before anything is confirmed: that of zeros ahead of the records, that of a new
ID, and that after setting old files aside.
