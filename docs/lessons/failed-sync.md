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

`FileStore::load` does this with the slot and the pages listed in it. That looks useless, but it
must not be removed. Pages of large commits are not listed, and need no second write: the slot is
only written after their sync succeeded.

## While the program keeps running

A commit whose sync failed returns an error, and the store stays at the version before it. The next
commit builds on that version and takes the same slot, so the last good commit is not overwritten.

So there is no need to stop or restart after a disk error. PostgreSQL has to, because it cannot tell
which earlier changes were lost. We can, as everything we build on was safe before.

## Guarded by

`simulate_random_faults`, which fails if `load` does not write the pages or the slot again, and
`writes_continue_after_a_failed_sync`.
