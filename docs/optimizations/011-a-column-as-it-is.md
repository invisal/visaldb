# A column as it is

2026-12-28

Three small ones for statements that read many rows, found with samples of the stack.

## A result that can fail, for each value

Every expression was calculated into a value that is either borrowed or owned, inside a result
that can be an error. For `a + 1` that is right. But most of what a statement calculates for each
row is a column or a constant: there is nothing to calculate, nothing to own and nothing that can
fail. The result was still made, moved, checked and dropped, and in the samples that was more than
the work around it.

`Expression::plain` returns the value of a column or a constant as a reference. It is asked first
in three places: a condition that compares two of them (`status = 'open'`), the keys of
`GROUP BY`, and the argument of an aggregate that is neither `DISTINCT` nor sorted.

## An error for each byte

The length of a long text is a number of several bytes. Reading it used
`.ok_or(Error::CorruptRow(..))?` for each byte. `ok_or` makes its error before it knows whether
it is needed, and drops it again. Now it is `let Some(..) else`.

## The numbers

In the engine, without the server:

| | Before | After |
|---|--:|--:|
| `COUNT(*)` with a condition, 200,000 rows | 8,209 µs | 5,200 µs |
| `GROUP BY`, 200,000 rows in 10 groups | 22,995 µs | 18,470 µs |
| `GROUP BY`, 20,000 rows in 2,000 groups | 1,993 µs | 1,580 µs |
| Sum of 200,000 rows | 8,819 µs | 7,594 µs |
| Tickets for each day of a month | 9,442 µs | 7,589 µs |

## What did not change

`LIKE '%part%'` and `ILIKE`: their time is the search in the text.

## What is left

For a scan with a condition, a quarter of the time is now reading the lengths of the values
before the column that is wanted: a row has no table of where its columns begin, so each one
before it is skipped by its length.
