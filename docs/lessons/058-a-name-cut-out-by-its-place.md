# A name cut out by its place

Found in January 2027, when every statement of the tests was parsed by the old parser and by
our own, and the results were compared.

## What went wrong

A column without `AS` is named by the text of its expression. Two kinds of columns had the
wrong name:

| Statement | Name before | Name now |
|---|---|---|
| `SELECT DISTINCT ON (dev) dev, n FROM s` | `on (dev) dev` | `dev` |
| `SELECT 1 IS DISTINCT FROM NULL` | `1 is distinct` | `1 is distinct from null` |

## Impact

**Minor.** Only the name of a column in a result.

- **Who:** a client that reads the first column of `DISTINCT ON` by its name, or a view that
  has such a column without `AS`.
- **Since:** `DISTINCT ON`, in December 2026.
- **Repair:** none needed. A view is read again from its text, so it has the new name.

## Why

sqlparser did not say where an item starts and ends. So the text was found by words: an item
started after `SELECT` or `DISTINCT`, and ended before `FROM`. `ON (dev)` comes between
`DISTINCT` and the item, and `IS DISTINCT FROM` has a `FROM` that ends nothing.

No test read these names, because a test asks for the values.

The new parser knows the first and the last token of each item, so there is nothing to find.

## The rule

**Do not find a part of a statement again by the words around it. Whoever read it knows where
it is.** This is [lesson 019](019-text-read-twice.md) from the other side.

**When code is replaced, run both on everything there is and compare.** Of 139,265 statements,
this found what no test asked.

## Guarded by

`a_column_is_named_by_its_own_text` in `src/sql/parse.rs`.
