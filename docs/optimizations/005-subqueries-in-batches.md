# Subqueries for many rows at once

2026-12-25

## The problem

```sql
SELECT count(*) FROM tickets t WHERE t.team = 7
AND NOT EXISTS (SELECT 1 FROM comments c WHERE c.ticket = t.id);
```

The subquery uses a column of the row outside. We had two ways:

- **Run it for each row.** Each run is planned again. That costs about 6 µs, and the lookup itself
  only 1 µs.
- **Find the results for all rows at once**, without looking at the rows outside. That is best if
  nearly all of them are needed, and far too much for the 500 tickets of one team.

Between them was nothing. The common case is there: some hundred rows, and an index.

## The idea

Rows come in batches anyway. The values that the subquery needs from a batch become a small table,
and that is joined with the tables of the subquery:

```text
rows outside        values         joined with the subquery        results
t.id = 12           0: 12          0: found                        NOT EXISTS: false
t.id = 212    →     1: 212    →                              →     NOT EXISTS: true
t.id = 412          2: 412         2: found                        NOT EXISTS: false
```

This plans once for the batch. It is a normal join, so the planner of joins picks between a lookup
for each row and a hash table, with the counts that it has. `EXISTS` needs only one match, so the
join goes to the next row after the first one.

## Which way

1. The first row always runs alone. That says what one run costs.
2. If the rest costs less than about 15 runs, they run one by one, as planning would take longer.
3. Otherwise, a batch, or everything at once, by what is expected to be cheaper with the rows that
   are still to come.

It is not possible with `LIMIT` inside, or with a subquery inside that uses columns from further
out. Then they run one by one, as before.

A batch can calculate something that no single run would. If that is an error, the statement must
not fail: the batch is thrown away, and the rows run one by one. An error that is real comes again.

If all results are there, they are now also taken from the table of results without a copy for each
row, which halved the memory of the large `EXISTS`.

## The numbers

Inside the engine:

| Statement | Before | After | Allocations |
|---|--:|--:|--:|
| Tickets of a team without a comment | 3,089 µs | 795 µs | 41,786 → 11,201 |
| `EXISTS`, for 10,000 rows | 7,788 µs | 3,477 µs | 99,991 → 10,177 |

For 10 rows nothing changes. My first version used a batch there too, and was slower.

## Where

`plan_batch` in `src/sql/plan/subquery.rs`, `find_batch` in `src/sql/execute/subquery.rs`. Guarded
by `every_way_to_run_a_subquery_gives_the_same_results`: 600 random statements, each also with a
`LIMIT` that forces it to run one by one.
