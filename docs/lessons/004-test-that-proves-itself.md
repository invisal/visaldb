# A test that only proved itself

## What went wrong

We thought that writing after a failed sync can damage data, and refused all changes until a restart. The
simulation then failed without the rule, which looked like proof.

But it failed because it checked for **the rule**: any change after a failed sync counted as an
error. It never showed lost or damaged data. Without that check, nothing was lost in 24,416
simulations, so we removed the rule.

## The rule

**Check for the damage that users would see, not for how we avoid it.** For storage that means:

- What was reported as committed is there.
- What was not is there completely, or not at all.
- Everything can be read.

If a test fails, look at which check failed before you call it a proof.

Also break the code on purpose, once for each fix, and see whether a test notices. That showed us a
real gap, described in [Pages of a commit that failed](003-pages-of-a-failed-commit.md).
