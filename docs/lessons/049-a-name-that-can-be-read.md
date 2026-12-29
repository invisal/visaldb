# A name that can be read is not on the disk

Found in December 2026 by `src/store/dir/on_fake_disk.rs`, the first test of the objects in a
directory on a disk that loses what was not synced. It failed on its first run, with seed 17.

## What went wrong

A database in a directory could lose objects that were confirmed, with the directory that had
them, if the power failed some time after a crash.

## Impact

**Serious, but very rare.** It needs a crash at one certain moment, and later a power failure.

- **Who:** a database in a directory. Not one in S3.
- **When:** the program ends between creating a directory and the sync of its name, such as
  `segment/` at the first flush of a new database. It starts again, works on, and the power
  fails. Or the sync of that name fails with an error, and the power fails later.
- **What is damaged:** everything in that directory: segments, checkpoints or uploaded logs.
- **Repair:** none.
- **Real disks:** we believe that ext4 and XFS do not lose such a directory, as their journals
  keep the order of changes to names. POSIX allows it, and we do not rely on more.
- **Since:** `DirObjects` exists. It was found before anyone reported it.

## Why

A put creates the directories that are missing, and syncs the one above each, so that the new
name is safe. It only did so for directories that it created itself.

1. A put creates `db/`. The program ends before the sync of its name.
2. The program starts again. `db/` is there: Linux has it in memory.
3. A put creates `db/1/` and `db/1/log/` in it, syncs those names, writes the object and
   confirms it. Nobody syncs the name of `db/`, as it was not missing.
4. The power fails. `db/` is not on the disk, so nothing in it is.

The same after a sync that failed: the directory stayed, and the next put found it.

Names of objects had the same weakness. The program ends between the link and the sync of the
directory. After the start, the object can be read and listed, and a put of the same key says that
it exists. The store builds on what it finds, as it can in S3. No story of the store lost data
this way when we tried, because the next put in the same directory saves the name too. But
that is luck, not a rule.

This is [lesson 037](037-a-disk-that-forgets.md) again, mistakes 1 and 2, in the other half of the
storage. We had fixed the log and only read the code of the objects.

## The rule

**What can be read after a start is not on the disk, also names.** Whoever opens a directory
syncs it, and every directory in it, before anyone builds on what is there.

**After a failed sync of a new name, take the name away**, a directory like a link. Otherwise
the next try finds it and skips the sync.

**Reading the code is not a test.** A second place with the same kind of work needs the same
test as the first.

## Guarded by

`an_object_that_was_confirmed_survives_any_failure` and
`every_operation_of_the_disk_goes_wrong_once_in_a_directory`. The planted mistakes for
`src/store/dir.rs` in `mistakes/list.toml` leave out each sync and each clean-up in turn.
