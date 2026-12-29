# A sync after a failed sync proves nothing

Found in December 2026 by the simulation in `src/store/sim.rs`.

## What went wrong

Opening a file after a failed `fsync` could lose or damage data later, although the new
`fsync` reported success.

## Why

Linux keeps writes in memory first, and `fsync` moves them to the disk. If that fails, Linux can
mark the data as saved anyway. One can still read it, and the next `fsync` has nothing to do,
so it succeeds.

1. Commit 5 is written, and its `fsync` fails. On the disk, commit 4 is the newest.
2. The file is opened again. We read commit 5 from the memory of the system.
3. We call `fsync` to be sure. It succeeds, but commit 5 is still not on the disk.
4. Commit 6 overwrites the slot of commit 4, because we trust commit 5.
5. The power fails during commit 6. Now there is no good version left.

PostgreSQL had the same problem, known as "fsyncgate" (2018).

## The rule

**Only trust an `fsync` for data that was written since the last failed one.** If we need
something that another process wrote, we write the same bytes again, and then sync.

The store of one file did this with the slot and the pages listed in it, when it opened the
file. That store was removed in December 2026.

`DirObjects` follows the same rule. An object is synced before it gets its name, so its content
never depends on an old sync. If syncing the directory after the link fails, the name may be on
the disk or not, and syncing it again would prove nothing. So the link is removed, the put fails,
and the store sends the same bytes again, which are then written and synced anew.

## While the program keeps running

A commit whose sync failed returns an error, and the store stays at the version before it. The next
commit builds on that version and takes the same slot, so the last good commit is not overwritten.

So there is no need to stop or restart after a disk error. PostgreSQL has to, because it cannot tell
which earlier changes were lost. We can, as everything we build on was safe before.

## Guarded by

For the store of one file, `simulate_random_faults` and `writes_continue_after_a_failed_sync`,
removed with it. For `DirObjects`, `an_object_that_was_confirmed_survives_any_failure` and
`every_operation_of_the_disk_goes_wrong_once_in_a_directory`, on a disk whose syncs fail. Until
they came, it was only reading the code, and that had missed something: see
[lesson 049](049-a-name-that-can-be-read.md).
