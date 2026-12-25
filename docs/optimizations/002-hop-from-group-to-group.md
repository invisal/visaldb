# Hop from group to group

2026-12-25

## The problem

```sql
SELECT status, count(*) FROM tickets GROUP BY status;
```

There is an index on `status`, and only four statuses. We still read all 100,000 entries of it.

## The idea

In the index, all tickets with the same status are next to each other. And each node of the tree
knows how many rows are below it, so it can count between two keys without reading what is there.

```text
index on status:   closed closed closed ... closed | new new ... | open open ... | waiting ...
                   ^                                 ^              ^              ^
                   read this one,                    then find the first key after "closed", ...
```

So: read the first row of a group, find the first key after the group, and count what is between.
That is one hop for each group, and not one step for each row. The same works for:

| | |
|---|---|
| `SELECT DISTINCT status` | Only the first row of each |
| `count(DISTINCT status)` | The same |
| `SELECT team, max(created_at) ... GROUP BY team` | With an index on `(team, created_at)`, the last row of each group has it |
| `GROUP BY team ORDER BY count(*) DESC LIMIT 10` | Counts between the keys |

`EXPLAIN` says `hop from one group to the next, about 4 of them`.

## When it is used

A hop costs about as much as reading 15 rows. The planner looks at four places of the index to
guess how many rows a group has, and compares both ways. With 2 rows in each group, hopping would
be much slower.

The guess can be wrong. So there is a limit: after as many hops as reading everything would have
cost, the rest is read row by row. So the worst case should take about twice as long, not a hundred times.

It needs an index with all columns that the statement uses, with those of the group first.

## The numbers

Inside the engine:

| Statement | Before | After | Rows read |
|---|--:|--:|--:|
| How many in each status | 9,262 µs | 19 µs | 100,000 → 4 |
| Which statuses there are | 16,054 µs | 13 µs | 100,000 → 4 |
| The last ticket of each of 200 teams | 9,066 µs | 321 µs | 100,000 → 400 |
| How many of each team, the 10 with the most | 5,916 µs | 271 µs | 100,000 → 200 |

With the server, the first one is now 106 times as fast as in PostgreSQL 17, which has nothing like
this. Before, it took twice as long.

## Where

`src/sql/plan/hops.rs` decides, `src/relational/rows/groups.rs` hops, `src/sql/execute/hops.rs`
adds up. Guarded by `hops_from_group_to_group_find_the_same_as_reading_all_rows`.
