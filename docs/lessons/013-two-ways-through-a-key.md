# A new kind of value in keys

Found in December 2026 by a random test, when `TIMESTAMPTZ` was added.

## What went wrong

Keys with a `TIMESTAMPTZ` could be written and read, but not skipped: every key with one before
the value that was needed gave `unknown value type`. It never got into a commit.

## Why

`src/relational/key.rs` has two ways through a key: `decode_value` reads a value, and `skip_value`
only goes past it. Both look at the first byte, which is a number. For a new `Value` or `Type`, the
compiler names each `match` that misses it. For a new number it cannot, as `_` takes it.

## The rule

**The compiler only finds the places that know a kind by its type.** For a new kind of value,
also search for the byte of an old one, such as `FLIPPED_DATE`, and for lists of types in
`matches!`, which miss it silently.

The random test must know the new kind too. Here its last kind was `_`, so the new one took the
place of the blobs until the number of kinds was changed as well.

## Guarded by

`keys_round_trip_and_sort_like_their_values`, which reads and skips a value of every kind.

## A limit can get a key of another kind

A decimal number has two kinds of keys: a small one for columns with at most 18 digits, and
a large one for the others. The number itself says which one it gets, and one that does not
fit into the small kind gets the large one.

For `price < 1e30`, the planner cuts the limit to the largest number that the column could
have. When numbers got 36 digits, it nearly cut to that many. In a column with the small
kind, this limit would have had a key of the large kind, which sorts before all the others,
and the query would have found nothing.

**Rule:** all keys of a column have the same kind, also those that are only a limit. So the
planner cuts to what the column can store, and `Column::accept_key` refuses the rest.

**Tests:** `numbers_without_a_limit_keep_their_digits` (`s < 1234...`) and
`indexes_find_the_same_numbers_as_reading_all`.
