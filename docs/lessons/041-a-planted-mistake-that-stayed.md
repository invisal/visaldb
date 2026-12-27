# A planted mistake that stayed

Found in December 2026 while testing `KEEP` of time series, by a search of the source before the
commit.

## What went wrong

To see whether the tests are good enough, I put mistakes into the code on purpose, one at a time:
a script changed a line, ran the tests, and put the line back. It put it back in a `finally`
block, which runs also when the tests fail.

One of the mistakes left the entry of a deleted seal in the tree. With it, the loop that deletes
old seals never ended: each round found the same 32 seals again. So a test never ended, and the
script waited for it. Then the session ended, and the script was killed. A killed program runs
no `finally`.

`src/relational/blocks.rs` was left with this line:

```rust
let _ = seal_key(blocks_id, seal.number);
```

where the entry of the seal is deleted. It compiles, and it looks like code.

## Impact

**None: it was found before the commit.** It would have been **serious**: old seals whose
columns are gone and whose entry is still there, so every query of the table fails with a
damaged block, and the loop that deletes them never ends.

It was found because the result of the script was missing, and I did not trust the files. The
whole test suite would have found it too, by never ending. That is luck: 15 other planted
mistakes of that run end normally, and one of them was found by no test at that time.

## Why

The mistake was in the real files, and only a running program knew how to take it out. Whatever
stops that program leaves the mistake in: a kill, a crash, a power cut, a timeout of the tool
that started it.

The script also ran in the background with its output through `cut`, which shows nothing until
the end. So there was no sign of which mistake was in.

## The rule

- **A planted mistake must be undone by the next run, not only by the same one.** The script now
  writes the file as it was to a place outside of the repository before it changes it, and its
  first step is to put such a file back. `mistakes/run.py` works on a copy of the repository,
  which is better still.
- **Before a commit after planting, look for it.** `git diff` of the files that were planted in,
  and the whole test suite. Both, as neither finds everything.
- **A test that never ends is a result.** The script gets a time limit for each mistake, and
  says so.

And for the code: a loop that goes on "while there is more to do" trusts that each round does
something. The loop that deletes old seals now has as many rounds as there are seals to delete,
and no more.
