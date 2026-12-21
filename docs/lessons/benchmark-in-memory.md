# A benchmark that ran in memory

Found in December 2026, when comparing the tree with page counts against the commit before it.

## What went wrong

The old commit was built in a worktree under `/tmp`, and the new one in the repository. The new
one looked 93% slower for a commit of each row, and 20% faster for everything else. Neither was
true: the change made no real difference to either.

## Why

`bench` puts its files in `target/data` of the crate it was built from (`CARGO_MANIFEST_DIR`), so
that they are not in `/tmp`, which is often in memory. A copy built under `/tmp` writes to `/tmp`,
and there `fsync` costs almost nothing. The two runs measured two different disks, and the
results looked like a change in the code.

## The rule

**Build both sides of a comparison where they write to the same disk**, such as a worktree in
`target/` of the repository, and run them one after the other several times. If a result changes
much more than the change could explain, check the setup before the code.

## Guarded by

Nothing in the code. `df` on the data directory of both copies shows it.
