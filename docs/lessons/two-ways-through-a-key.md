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
