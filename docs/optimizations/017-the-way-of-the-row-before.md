# The way of the row before

2026-12-31

## The problem

`SELECT o.id, (SELECT count(*) FROM lines l WHERE l.order_id = o.id) FROM orders o WHERE
o.customer = 1001` finds 10 orders, and runs the subquery for each of them. With so few rows,
that is cheaper than a batch, see [005](005-subqueries-in-batches.md). But each run is planned
again: 40 of the 61 µs of the statement were planning, with timers around its parts:

| Part, for all 11 plans | Time |
|---|--:|
| Finding the tables | 5.5 µs |
| Binding the names | 5.5 µs |
| Choosing a way to read | 29.1 µs |
| of which counting the rows of each way in the tree | 17.1 µs |

The ranges of a plan are made of the values of the row, so a plan cannot be used for the next
row as it is. But what the count is for can: it says which index is best, and that is the same
one for the next order.

## The idea

A subquery that runs for each row remembers how it found the rows of its table: which index,
how many of its columns had a value, and how many ranges (`LastWay` in `src/sql/plan.rs`). For
the next row, only that way is made, with the new values. No other way is made, and no rows are
counted. The number of rows of the row before is taken as the estimate.

It is planned in full again, and remembered again, if the new values do not fit: another number
of columns with a value, or of ranges, as with a value that is NULL.

Nothing is kept after the statement. So a change of a table or of an index needs no rule.

## The numbers

In the engine, without the server, twice each with the same result within 3 µs:

| Statement | Before | After |
|---|--:|--:|
| A count for each of 10 orders, in `SELECT` | 60 µs | 45 µs |
| The same for 4 orders | 29 µs | 24 µs |
| The same for 2 orders | 18 µs | 16 µs |
| `EXISTS` for each of 10 orders | 63 µs | 48 µs |
| A subquery that cannot be a batch, for 300 rows | 1,890 µs | 1,450 µs |
| The same for 30 orders, which is a batch | 92 µs | 95 µs |

With the server it was not measured: something else was running on the computer, and the times
of PostgreSQL moved by 30% too.

## When it does not help

- **A subquery with a join.** Only a single table is remembered. The order of the tables would
  have to be remembered too.
- **A batch, or all rows at once.** They are planned once anyway.
- **Values that are far from even.** If one customer has 5 orders and the next has 500,000, the
  index of the first can be the wrong one for the second. The result is right, but slower than
  it could be. A way that reads the whole table is never remembered, so this can only pick one
  index where another one was better.

## What is left

A run still costs 4.5 µs for one order: about 1 µs finds the tables and binds the names again,
1 µs makes the plan, and 2 µs reads. A plan with the values of the row as inputs, and not as
constants, would save the first two. That is what the batch has, and why it wins from about 15
rows.

## Where

`LastWay` in `src/sql/plan.rs`, kept in `ApplyStage` in `src/sql/execute/subquery.rs`. Guarded by
`every_way_to_run_a_subquery_gives_the_same_results`, which now also runs each subquery with
a full plan for every row, and counts how often the way of the row before was used: 36,047
times.
