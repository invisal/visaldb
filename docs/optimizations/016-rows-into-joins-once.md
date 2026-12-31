# Rows go into the joins once

2026-12-31

Found with samples of the stack of `EXISTS` for 10,000 rows: 16% of them were in
`Batches::add`, which only moves a row of the first table into the batch for the joins and
subqueries.

It made room for the row by writing NULL into every column of all tables, and then swapped the
columns of the first table with the row. So each value was written twice, and the NULLs that
came back in the swap a third time. A customer has 10 columns, of which one was needed.

Now each value is written once: NULL before the columns of the first table, the columns
themselves, moved, and NULL for what comes after them.

## The numbers

In the engine, without the server, twice each with the same result:

| Statement | Before | After |
|---|--:|--:|
| `EXISTS`, for 10,000 rows | 3,223 µs | 2,841 µs |
| Tickets of a team without a comment | 862 µs | 818 µs |
| 20,000 rows with 200,000, `GROUP BY` | 36,900 µs | 36,100 µs |
| The 10 authors with the most tickets | 17,800 µs | 17,300 µs |

## What is left for EXISTS

PostgreSQL needs 1,280 µs with the server. Of our samples, 29% decode the customers, which are
600 bytes each for one number, 27% read the orders and put them into a table of results, and
14% look each customer up there.

## How the samples were taken

`perf` is not allowed on this computer. `gdb` can run the tool, and an interrupt from outside
every 120 ms stops it for a `bt`. 100 to 150 stacks are enough to see where a tenth of the time
goes.
