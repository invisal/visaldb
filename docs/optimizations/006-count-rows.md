# Count rows, not values

2026-12-25

## The problem

`count(*)` with a range reads no row, as the tree knows how many there are. `count(id)` read all of
them, only to see that none is NULL. Many libraries write `count("id")`.

## The idea

If the column is `NOT NULL` or in the primary key, the planner makes it a `count(*)`. Then
everything that is fast for that one works, also the [hops](002-hop-from-group-to-group.md).

Two cases must stay as they are: `count(DISTINCT a)`, and a column of the right side of a
`LEFT JOIN`, which is NULL for rows without a match.

## Where

`count_rows` in `src/sql/plan.rs`. Guarded by `counting_a_key_is_counting_rows`, which also checks
that both have the same plan.
