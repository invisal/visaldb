# Less work for each row

2026-12-25

Three small ones, found by the number of allocations.

## The first 10 of 20,000

For `ORDER BY total DESC LIMIT 10`, we built each row of the result, and then saw that it comes
after the 10 that we have. Now only the sort key is calculated first. For most rows, that is all.

This is not done if the sort key is random, as it would be another one the second time.

## A text for each row

Reading a row made a new `String` for each text, also if `WHERE` then dropped the row. Now the text
goes into the memory of the one before.

The trap: a row that is kept takes the text with all of its memory. After a text of 1 MB, a short
one would keep 1 MB in the result. So memory that is much larger than the text is not used again.

## Numbers and times as text

Most clients get values as text. `write!("{:04}-{:02}-...")` is slow for this, so dates, times and
decimals are now written digit by digit, and integers without a `String` for each.

## The numbers

| | Before | After |
|---|--:|--:|
| The first 10 of 20,000: allocations | 40,092 | 2,435 |
| The first 10 of 20,000: time in the engine | 1,936 µs | 1,706 µs |
| `LIKE '%part%'`, 100,000 rows: allocations | 100,106 | 108 |
| 1,000 rows with 6 columns, with the server | 635 µs | 575 µs |
| 20,000 rows, sorted, with the server | 7,362 µs | 6,326 µs |

Fewer allocations did not make `LIKE '%part%'` measurably faster in the engine: a short text is
cheap to allocate, and the search takes most of the time.
