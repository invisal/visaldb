# Trying again what may be saved already

Found in December 2026 by the simulation in `src/sql/sim.rs`.

## What went wrong

Some changes were made twice, such as a row that was inserted two times.

## Why

With group commit, one client saves the changes of others together with its own.

1. A saves the changes of A, B and C. The store has them.
2. Before A can tell the others, its connection breaks, and A is gone.
3. B and C are still in the queue, so they think that nobody saved their changes.
4. They try again, and make them twice.

This cannot happen with a local file, because `FileStore` never waits between saving and telling the
others. A store far away, such as S3, always does.

## The rule

**Only try again what is certainly not saved.** There are three results, not two: saved, not saved,
and unknown. Unknown must go to the user, who can look whether the change is there.

In the code, `Saving` in `src/database.rs` gives the others `Error::CommitUnknown` if whoever saves
for them is dropped before the result is known.

**For a new store:** if its `commit` returns an error, the others in the group try again. So it may only
return one if the change did not become visible. If it cannot know that, for example after a timeout, it
must return `Error::CommitUnknown`, and then the others get that too. `S3Store` does this when the answer
to a segment is lost: the segment may have arrived, and the next change saves it anyway.

## Guarded by

`others_do_not_try_again_if_saving_was_interrupted`, `others_do_not_try_again_when_the_store_does_not_know`
and `simulate_sql`.
