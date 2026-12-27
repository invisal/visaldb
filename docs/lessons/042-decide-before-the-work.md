# Decide before the work, not after

Found in December 2026 while adding aggregates on the columns of a time series, by a test that
counts the rows that a query reads.

## What went wrong

A block of a time series can be added to the groups of a query as whole columns. That is not
possible for every block, so the function returns `false`, and the caller reads the block as
rows.

The first version did this:

1. Read and decode the columns of the block.
2. Find the groups of the block.
3. If there are too many groups, return `false`.

So a block with too many groups was read and decoded, thrown away, and read again as rows.

## Impact

**Minor, and found before the commit.** Every result was right. Queries of that kind would
have been slower than before the change, by the time of decoding each block twice. No test that
compares results can see that.

## Why

The function had one way out for "I cannot do this", and it was used wherever the code found
a reason. Nobody asked what had been spent by then.

The test that found it does not compare results. It says how many rows a query may read:
2,460 came out, and 1,260 were expected.

## The rule

- **A function that can say "not me" says so before it spends anything.** Everything that
  decides is calculated first, from what is known without reading. Here: the times of a block
  are in its seal, so the groups can be counted before the block is read.
- **A fallback needs a test of its cost, not only of its result.** The results of a fallback
  are right by definition. Count what it reads.
