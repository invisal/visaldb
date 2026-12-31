# The first rows before the joins

2026-12-31

## The problem

```sql
SELECT t.id, t.title, count(c.id) FROM tickets t
LEFT JOIN comments c ON c.ticket = t.id
WHERE t.team = 7 GROUP BY t.id ORDER BY t.id DESC LIMIT 20;
```

A list of 20 tickets with the number of their comments. We looked up the comments of all 500
tickets of the team, made 500 groups, sorted them, and kept 20. PostgreSQL was 4 times as fast.

The same with a subquery, `SELECT t.id, (SELECT count(*) FROM comments ...) ... LIMIT 20`: it ran
for all 500.

## The idea

Which 20 tickets are in the result does not depend on the comments:

| | |
|---|---|
| Each ticket is in the result | A `LEFT JOIN` never removes a row, and neither does a subquery in `SELECT` |
| Each ticket is one group | `GROUP BY t.id` is by the whole primary key |
| The order is that of the tickets | `ORDER BY` only has columns of `tickets` |

So the 20 are chosen right after the tickets are read, and only they go through the join.
`EXPLAIN` has a new line:

```text
search tickets by index tickets_by_team (team =), about 500 rows
sort, and only keep the first 20 rows, before the rest
left join: search comments by index comments_by_ticket (ticket =), ... about 2 rows for each
group
sort, and only keep the first 20 rows
```

## When it is used

`SelectPlan::first_rows` decides. All of this must be so:

- A `LIMIT`, and an `ORDER BY` of columns of the first table only, which no index gives.
- Every join is a `LEFT JOIN` without a condition in `WHERE` on its table, and no subquery is in
  `WHERE`.
- With `GROUP BY`: by the whole primary key of the first table, and without `HAVING`.
- No `DISTINCT`, and no window function.

The rows that are kept go on in the order in which they were read, and equal ones are cut as the
sort at the end would cut them. So the result is the same row for row, also where the order
leaves a choice.

## The numbers

In the engine, without the server:

| Statement | Before | After | Rows read |
|---|--:|--:|--:|
| 20 tickets with a count of comments | 1,011 µs | 307 µs | 1,500 → 540 |
| The same with a subquery in `SELECT` | 1,180 µs | 342 µs | 1,496 → 538 |
| 20 tickets by title, `LEFT JOIN` their assignee | 462 µs | 328 µs | 1,000 → 513 |

## What is left

235 µs of the 307 are for reading the 500 tickets of the team through the index, with their
titles, to sort them by `id`. Only 20 titles are needed. Reading the index alone first, and the
rows of the 20 after that, would bring it to about 50 µs.

## When it does not help

- `JOIN` without `LEFT`: a ticket without a match is not in the result, so 20 tickets may not be
  enough.
- `ORDER BY count(c.id) DESC`: the order is only known after the join.
- A hash table for the other table: it is read once, whatever the tickets are. The work for
  each row is still less.

## Where

`First` in `src/sql/plan.rs`, `FirstRows` in `src/sql/execute/join.rs`. Guarded by
`the_first_rows_before_the_joins_give_the_same_rows`, which runs random queries both ways and
counts how often.
