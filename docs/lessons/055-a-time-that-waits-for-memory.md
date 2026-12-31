# A time that waits for memory

Found in December 2026, while making `LIKE '%part%'` faster.

## What went wrong

I measured `LIKE '%number 5000%'` on the 100,000 customers before and after a change, in runs
next to each other: 14.8 ms and 9.0 ms. That went into the note as the gain. An hour later, in
the whole list of statements, the same statement with the same code took 14.8 ms.

Six runs after the change: 9.0, 9.4, 11.3, 12.8, 13.1 and 14.8 ms. Three before it: 14.8, 15.9
and 15.9 ms. The change does help, but not by the 5.8 ms that I wrote down.

## Impact

**Minor.** Only our own time. The wrong number was in a note on a branch, and was corrected
before anyone read it.

- **Who:** whoever measures a statement that reads a large table in the memory tool.
- **When:** the rows are more than the processor keeps close. The customers are 60 MB.
- **Repair:** measure again, several times.
- **Since:** this one note. [Lesson 047](047-a-limit-that-slows-one-side.md) saw the same
  statement at 19.6 and 12.2 ms, and did not find out why.

## Why

A customer is 600 bytes, so a statement that looks at all of them goes through 60 MB, and most
of its time is waiting for memory. How long that takes depends on what the computer and the
process did before. Reading the rows alone, without any `LIKE`, took 5.6 ms in one run of the
tool and 9.2 ms in another.

The tool takes the fastest run within 40 ms. For a statement of 15 ms, that is the faster of two
or three, so one slow moment is in the result.

The search itself was steady where the table is small: `ILIKE` in the titles of the 500 tickets of
a team took 295 µs before and 195 to 200 µs after, in every run.

## The rule

**A statement that reads tens of MB is measured in several runs of the tool, before and after,
and the note says from where to where.** To see what a change of the work for each row is worth,
also measure it on rows that fit in the cache.

## Guarded by

Nothing. `docs/optimizations/012-a-whole-word-in-like.md` has the numbers of all runs.
