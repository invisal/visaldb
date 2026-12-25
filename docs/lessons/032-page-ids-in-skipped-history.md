# Page IDs in the history that was skipped

Found in December 2026 by the nightly simulation of S3, in recovery after a crash.

## What went wrong

Someone restored a deleted branch, and got data of `main` in it. There was no error.

## Impact

**Serious, but rare.** Wrong data after a restore, and nothing said so.

- **Who:** every database with a local log, in files or in S3.
- **When:** a branch is created, changed and deleted, the server crashes before the next flush,
  and later someone restores to a time when the branch was there. All of these are needed.
- **What is damaged:** the restored branch. The simulation also had a new commit that got the ID
  of a page that a restore had brought back, so changes after the restore are at risk too.
- **Repair:** none. The fix keeps it from happening again, but IDs that were used twice stay so.
- **Since:** restores to any commit (`ec74996`, 24 December 2026), so for a day on `master`. There
  was no release yet.

## What you need to know first

- **Data is in pages, and each page has a number, its ID.** A change never writes over a page. It
  writes a new one, with the next free ID.
- **An ID must never be used twice.** Old pages stay in the history, so that a restore can go back
  to them. It finds them by their ID.
- **A commit is first only in the local log.** Every few seconds, a flush saves what is new in a
  segment, and then the log is uploaded as history.
- **The counter**, which says what the next free ID is, is saved in both: in each segment, and in
  each change of the log.

## Why

A branch `dev` lived only between two flushes:

```text
              what happens                    branches      counter
  flush       saved in a segment              main          26
  log 1       create dev                      main, dev     26
  log 2       change dev: writes 26 to 29     main, dev     30
  log 3       delete dev                      main          30
  CRASH
```

After a crash, opening looks for the place in the log from which it has to go on. It compares the
branches with those of the last flush, and takes the last place where they are the same:

```text
  segment     main   counter 26
                |
                |  the same branches, so nothing is missing: skip all three
                v
  log 3       main   counter 30   <- this was skipped too
```

For the branches this is right: `dev` is gone, and `main` never changed. But the counter went back
from 30 to 26, although pages 26 to 29 exist. They are in the log, which is uploaded as history.
So the next commit on `main` gets the same IDs:

```text
  page ID              26       27       28       29
  history of dev       dev      dev      dev      dev
  new commit           main     main     ...
                       ^^^^ two different pages with one ID
```

Now someone restores to the time of log 2, to get `dev` back:

```text
  the history says     dev begins at page 26
  the restore asks     is there a page 26?   yes, the one of main
  so it takes that     and dev has the data of main
```

A restore only writes a page again if there is none with its ID, as pages with the same ID were
always the same page.

Nothing else showed it. Opening was fine, and every branch had the right data until the restore.
The simulation noticed because it checks that no page is in a segment and in the log at once.

## The fix

Opening still skips the changes, but takes the counter from all of them:

```text
  before    counter = 26, as in the segment
  now       counter = the highest of 26, 26, 30 and 30 = 30
```

It is in `recover` in `src/store/s3/mod.rs`.

## The rule

**What is undone still used something up.** Deleting `dev` undid what it had, but not that it had
used four IDs. When recovery skips a change, look at all that the change has, not only at the state
after it.

## Guarded by

`a_restore_finds_a_branch_that_was_deleted_before_a_crash`, and a seed in
`simulate_s3_with_seeds_that_failed`. Both fail without the fix.
