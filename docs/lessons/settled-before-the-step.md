# A step chosen before the change that settled

Found in December 2026, by the first run of the nightly simulations in CI, after about 12,000
simulations of S3.

## What went wrong

`simulate_s3_for_long` panicked in its model, not in the store: "no entry found for key".

1. Step 90 deletes `branch32`, and the answer is lost: the delete may be saved or not.
2. Step 91 is chosen with the branches of the model, which still has `branch32`: restore it to
   an earlier time, and keep what it has now as `branch91`.
3. Before the restore, the store settles step 90: `branch32` is deleted after all. The model
   settles it too.
4. The restore fails with a network error. For such an error, the model assumes that the
   restore may have happened, and works out what `branch91` would have: what `branch32` has
   now. It has nothing.

The store was right. It refuses a restore into a branch that does not exist before it sends
anything, so nothing could have been restored.

## Why

The step was chosen from the state before a change settled, and its result was worked out
from the state after. Between the two, what the step was about can disappear. The fixed seeds
of `cargo test` never had a lost answer to a delete just before a restore of the same branch.

## The rule

**When a simulation fails, first find out whether the store or the model is wrong.** Here a
print of the last steps showed it in one run. Then make the model say what the store must do in
that case, not only stop panicking: a successful restore of a branch that is gone now fails the
test.

**Keep each seed that found something**, in a test that always runs it.

## Guarded by

`simulate_s3_with_seeds_that_failed`, which runs the seed and fails without the fix.

## Again: a check for one mode in the other

The next nightly failed in the model too: after a network error, the store had an unsure
segment that the model did not know. The seed was one with a local log. A flush failed, which
leaves an unsure segment, and the model rightly ignores it there, as it changes no content.
Two steps later a commit failed to read a page. The check for that error compared the store
with the model's unsure change, which only the mode without a log keeps.

The store was right again. **A simulation with modes needs each check to say which mode it is
for.** With a local log, the check is now that the failed step left the unsure segment as it
was. The seed is in `SEEDS_THAT_FAILED` too.
