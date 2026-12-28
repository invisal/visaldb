# The same again is not flushed

Found in December 2026 by the nightly `simulate_s3_for_long`, with seed 1798415310809337377.

## What went wrong

The simulation said that another machine had found "a state that was never flushed". The state
was right. The model of the test was wrong, and the store was not.

## Impact

**Minor.** Only a test that failed. No data was wrong.

- **Who:** nobody. It was found before anyone could have it.
- **When:** with a local log: a branch is created, a flush with it fails after it was sent, the
  branch is deleted, and another machine takes over.
- **Repair:** none needed.
- **Since:** the model has asked the store whether it is flushed.

## Why

The steps of the seed:

1. A flush works. The segments and the log have the same.
2. A branch is created, in the log only.
3. A restore flushes first. The segment with the new branch is sent, and the request fails. It is
   unsure: it may have arrived.
4. The branch is deleted, in the log only.
5. GC runs and fails. The model asks `is_flushed`.

`is_flushed` compared the log with the segments that are sure. After step 4 they have the same
branches again, and no pages wait, so it said yes. The model then forgot every state but its
own, the one without the branch. But the unsure segment had arrived. The other machine does not
have the log, so it found the branch, which is what it should find.

The store itself does not make this mistake. A flush settles the unsure segment first, and only
then compares.

## The rule

**Equal to what is sure does not mean saved, while something is unsure.** A thing that went away
and came back looks like nothing happened. Ask what the other side may have, not only what it
has for certain.

## Guarded by

`is_flushed` says no while a segment is unsure. The seed is in `SEEDS_THAT_FAILED` of
`src/store/s3/sim.rs`.
