# Where a page is does not say who has it

Found in January 2027, by the simulations, while checkpoints were made to have only what
changed since a full one. Nothing of it was committed.

## What went wrong

A checkpoint on top of a full one, its base, names the pages of the base that are no longer in
use. Which pages does the base have? My first rule asked where the page is: in a segment up to
the base, so the base has it. Two things make that wrong.

**Compaction moves pages.** A page of the base was moved to a segment after the base. Then it
was forgotten. Its place said "after the base", so it was not named. The base still had it at
its old place, in a segment that was dead and that reclaim deleted. After opening, the page map
had a page in a segment that did not exist.

| Step | Page map | Base says | Named as forgotten |
|---|---|---|---|
| Full checkpoint at segment 5 | page 9 in segment 3 | page 9 in segment 3 | |
| Compaction moves it | page 9 in segment 6 | page 9 in segment 3 | |
| It is forgotten | | page 9 in segment 3 | No: segment 6 is after the base |
| Reclaim deletes segment 3 | | page 9 in segment 3 | |
| Opening | page 9 in segment 3, which is gone | | |

The rule is now by the ID: a page ID is never used again, so the base can only have the pages
with an ID below its next page ID.

**A restore brings pages back to where they were.** Such a page is in a segment from before the
base, and the base does not have it, as it was forgotten then. So these are remembered and said
too (`Since::back`).

## A second one, in the same change

Reclaim keeps the full checkpoint that the oldest needed one is on top of. That full one is
older than everything that reclaim kept for, and has pages in segments that are deleted. Within
the retention, no restore starts from it alone. But the simulation opens the database again
with a longer retention, and then one did: it brought pages back from a segment that was gone,
and the branch that it made could not be read.

A restore now asks whether each dead segment that it brings pages back from still exists.

## Impact

**None.** Both were found before the change was committed, by
`every_operation_of_the_disk_goes_wrong_once_in_a_directory`, which stops a reclaim after each
of its steps and then restores with a longer retention.

## The lesson

- **Where something is now is not what an older copy says about it.** Whatever is derived from
  the place of a page has to hold after compaction moved it, and after a restore put it back.
  An ID that is never used again is the only thing about a page that does not change.
- **An object that is kept for another one is not what it was.** The full checkpoint was a
  state that a restore could go back to, until it was kept only as a base. Whoever finds it
  in the list cannot tell. So what is read from it has to be checked against what is still
  there.
- **Break the new rule on purpose.** Without naming forgotten pages, 3 tests fail, and without
  saying the pages that were brought back, 4 simulations do. Only that shows that a rule is
  guarded at all.
