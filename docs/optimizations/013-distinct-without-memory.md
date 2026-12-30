# DISTINCT without memory for each row

2026-12-30

## The problem

`SELECT DISTINCT status FROM orders` reads 20,000 rows for 4 results, and asked for memory
80,103 times: 4 times for each row. `count(DISTINCT item)` on 200,000 rows asked 400,086 times.

For each row, DISTINCT made the row of the result, with a copy of each text, then encoded it
into a new buffer, and only then asked whether it was seen before. For most rows the answer is
yes, and all of it is thrown away.

## What I did

One buffer for the encoded row is kept from row to row. A row that was seen before is noticed
before anything is made for it.

For `SELECT DISTINCT`, this only works if the result has nothing but columns and constants
(`Expression::plain`). Anything else is calculated once, as before: `random()` and `nextval()`
give another value the second time.

## The numbers

In the engine, without the server:

| | Before | After | Allocations before | After |
|---|--:|--:|--:|--:|
| `DISTINCT`, 20,000 rows | 1,738 µs | 1,052 µs | 80,103 | 118 |
| `COUNT(DISTINCT)`, 200,000 rows | 15,966 µs | 12,456 µs | 400,086 | 1,088 |

## When it does not help

- `SELECT DISTINCT day % 7`: something is calculated, so the row is still made first.
- When most rows are different, as `SELECT DISTINCT id`: each one is new, and has to be stored.
