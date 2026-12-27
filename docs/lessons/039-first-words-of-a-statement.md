# The first words of a statement

Found in December 2026 while adding `CREATE TIMESERIES TABLE`, by its first test with a `CHECK`.

## What went wrong

The parser does not know `CREATE TIMESERIES TABLE`. So `take_series` in `src/sql/parse.rs` takes
our words out of the tokens, and the parser gets a normal `CREATE TABLE`. I called it next to
`take_identity_options`, which does the same for another part.

Two lines above, `conditions` had already collected the text of each `CHECK`. It decides what a
statement is by its first two words, and `CREATE TIMESERIES` was none that it knew. It returned
no texts, and every `CHECK` in a time series was refused:

```text
not supported: this condition of a table
```

## Impact

**Minor, and nobody had it.** It was an error, and not a wrong result, and the first test with a
`CHECK` showed it before the change was committed.

## Why

Several helpers in `parse.rs` ask `start(tokens)` what kind of statement they have: `conditions`,
`view_query`, `take_identity_options`, and the converter itself. Each is right for the statements
that the parser knows. A statement that is rewritten is a `CREATE TABLE` only after the rewrite,
and each helper that ran before saw another one.

It could have been silent. `take_identity_options` also returns nothing for a statement that it
does not know, and then the options of `AS IDENTITY` would have been dropped without an error,
if a time series could have such a column.

## The rule

What rewrites a statement runs first, before anything looks at its words. `take_series` is now
the first call after the tokens exist, with a comment that says why.

When a new statement is made from an old one, give it every optional part of the old one in a
test: here a `CHECK` of a column, a `CHECK` of the table, a default, `IF NOT EXISTS`, a name with
a schema and one in quotes. `the_ways_to_write_a_time_series` does.
