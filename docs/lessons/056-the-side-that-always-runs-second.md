# The side that always runs second

Found in December 2026, when comparing a change to the commit with the commit before it.

## What went wrong

I ran the old server and the new one in turns: old, new, old, new. With one client, the new one
was 3 to 10% slower for most statements that write. The change cannot do that: with one client,
both make the same writes and the same sync.

With the new one first, the same statements were between 0.88 and 1.09 times, and the same on
average. Two of them, `INSERT` with 2 indexes and `INSERT ON CONFLICT`, looked 20 to 29% slower
with 8 clients in one run each. With 24 rounds they were 1.11 and 1.07 times as fast.

## Impact

**Minor.** Only our own time. The wrong numbers did not go into a note.

- **Who:** whoever compares two builds with `old, new, old, new`.
- **When:** statements that write, with a few rounds of a second.
- **Repair:** measure again, in the other order.
- **Since:** this one comparison.

## Why

Each run begins by deleting the files of the run before it, which are several GB, and loads the
tables again. So the second of a pair runs while the disk still frees what the first wrote, and
the first run of all has a disk that did nothing before. I did not prove that this is the
reason. But the difference followed the order, and not the build.

A statement that fills a table, such as an `INSERT`, also depends on what ran before it in the
same run, and one slow moment of the disk
([lesson 046](046-a-disk-that-slows-down.md)) is a third of 3 rounds.

## The rule

**Swap the order, and believe only what both orders show.** A difference that turns around with
the order is the order. For a statement that looks worse alone, measure that one with many
rounds before looking for a reason in the code.

## Guarded by

Nothing. `bench/statements.py` compares with PostgreSQL in one order only, and says so nowhere.
