# A rejected commit can come back

Found in December 2026 by the simulation in `src/sql/sim.rs`, in one of about 10,000 runs.

> The store of one file (`src/store/file.rs`) was removed in December 2026, with the tests named
> below. The rule still holds for every store.

## What went wrong

The power failed during commit 21. Its slot was on the disk, but one of its pages was not, so
opening the file rejected the slot and used commit 20. Everyone saw that commit 21 was not there.
After the next crash, it was.

## Why

We only skipped the slot, and left it on the disk. It was still valid, except that the checksum of
its pages did not match. The next commit was number 21 again and used the same pages. When a
client tries the same change again, they even have the same content. That commit wrote the
missing page, and the power failed before it wrote its slot. Now the old slot matched.

No commit that was reported as saved could get lost, as each of those overwrites the slot. But a
program that looked after the first crash, and saw that nothing was saved, was wrong later.

## The rule

**Whoever decides that something does not count has to remove it**, and before anyone sees the
decision. `FileStore::load` erases a rejected slot after the good one is safe.

The local log of the S3 store does the same: it cuts off the damaged end of the file.

## Guarded by

`a_rejected_commit_stays_away`, and the simulation of SQL when it runs for long.
