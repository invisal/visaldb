# An index that no test read

Found in December 2026 while writing full-text search, by a test that asked `EXPLAIN` what the
planner did.

## What went wrong

The property test of the full-text index puts the same random documents into a table with an
index and into one without, runs random queries on both, and compares the rows. It passed the
first time it ran, with 40 seeds.

The tables had at most 40 rows. For so few rows the planner reads the whole table, which is the
cheapest way, and it is right to do so. So every query of the test read all rows of both tables.
The index was written to and never read. The code that makes ranges for the terms, and the code
that takes a row only once when several terms find it, did not run.

The examples had the same fault: a table of six rows, and a helper that compared the two tables.

## Impact

**None: found before the commit.** It would have been **minor to serious**: a test that says the
index changes no result, and proves it for no query. Any mistake in the ranges would have gone
to users with a green test.

It was found because four other tests looked at `EXPLAIN` for the name of the index, and
failed with `read all of docs, about 6 rows`.

## Why

The test compared results, and both ways gave the right result. A test of a fast way that also
passes when the slow way is taken cannot see that the fast way is never taken.

## The rule

- **A test of a fast way must show that the fast way ran.** The property test now counts the
  queries whose `EXPLAIN` names the index, and fails if they are fewer than a quarter of all.
- **Give the table enough rows that the planner wants the index.** Both tables get a few
  hundred rows without the words of the test.

This is the same as [a test that does nothing](006-test-that-does-nothing.md), in another
place: there the check was missing, here the thing that is checked.
