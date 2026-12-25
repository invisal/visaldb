# Page IDs in the history that was skipped

Found in December 2026 by the nightly simulation of S3, in recovery after a crash.

## What went wrong

A restore could give wrong data, without any error: a branch that was brought back had records
of another one.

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

## Why

S3 stores never use a page ID twice, as old pages stay in the history. Which ID is next is in
each segment, and in each change of the local log.

1. A flush. The next ID is 26.
2. Someone creates a branch, changes it, which writes pages 26 to 29, and deletes it.
3. The server crashes. The branches are what the flush has, so opening skipped these changes:
   there was nothing to do. It also skipped that the next ID is 30.
4. The log is uploaded, as the history has the branch. New commits get the IDs from 26 on.
5. A restore to the time of the branch finds that there is a page 26, and takes it. It is
   another page.

Opening twice, and every check of what the branches have, was fine. The simulation only noticed
because it checks that no page is in a segment and in the log.

## The rule

**What is undone still used something up.** When recovery skips a change, look at all that the
change has, not only at the state after it. Here, IDs are taken from every change of the log.

## Guarded by

`a_restore_finds_a_branch_that_was_deleted_before_a_crash`, and a seed in
`simulate_s3_with_seeds_that_failed`. Both fail without the fix.
