# Each value of the first column

2026-12-30

## The problem

```sql
SELECT CAST(created_at AS date), count(*) FROM tickets
WHERE created_at >= '2026-05-01' AND created_at < '2026-06-01'
GROUP BY CAST(created_at AS date) ORDER BY 1;
```

The only index with `created_at` is `tickets_by_team (team, created_at)`. It is sorted by team
first, so the tickets of May are in 200 places, one for each team. Without a condition on the
team, the planner did not look at the index at all, and read all 100,000 rows of the table for
10,000 that match. PostgreSQL reads the whole index, which is small, and was 4.5 times as fast.

## The idea

If the statement said which teams there are, the index would be good:

```sql
... WHERE team IN (0, 1, 2, ..., 199) AND created_at >= ...
```

That is one range of the index for each team, and nothing is read that does not match. And the
teams are easy to find: hop from the first entry of one team to the first of the next, as
[002](002-hop-from-group-to-group.md) does for `GROUP BY team`.

```text
index on (team, created_at):

  team 0: Jan Feb Mar Apr [May] Jun ... | team 1: Jan ... [May] ... | team 2: ...
  ^ hop                    ^^^^^ read   ^ hop              ^^^^^ read
```

So the planner does this itself, while it plans: `plan/each.rs` reads the values of the first
column, and makes a way to read the index with them, as if they were in the statement.
`EXPLAIN` says `each team`:

```text
search tickets by index tickets_by_team (each team, created_at in a range) in 200 places,
without reading the table, about 10000 rows
```

## When it is used

| | |
|---|---|
| The first column of an index, or of the primary key, has no condition | |
| The second one has: a value, a list or a range | |
| Finding the values costs less than the best other way | A hop costs 15, a range 5, so at most 1 value for 20 rows that the other way reads |
| The table is no time series, for the primary key | Its blocks are not sorted like this |

Before it hops, it looks at 4 places of the index to guess how many values there are. With too
many, it does not begin. If the guess was wrong, it stops at the same limit, so planning never
costs more than the way it wanted to beat.

Rows where the first column is NULL are a group like any other.

## The numbers

In the engine, without the server:

| Statement | Before | After | Rows read |
|---|--:|--:|--:|
| Tickets for each day of a month | 10,233 µs | 1,612 µs | 100,000 → 10,200 |
| The same, only `count(*)` | 8,777 µs | 363 µs | 100,000 → 200 |
| The tickets of one hour, 20 rows | 8,800 µs | 368 µs | 100,000 → 220 |
| `SELECT name FROM customers WHERE id = 5005`, with the key `(area, id)` | 9,100 µs | 25 µs | 100,000 → 11 |

## When it does not help

- Many values in the first column: `lines` has the key `(order_id, number)` and 20,000 orders,
  so `WHERE number = 3` still reads everything. That is right: 20,000 hops cost more.
- The hops are made again for each run, about 1.5 µs for each value. For 200 teams that is most
  of the 363 µs above. An index on `created_at` alone is still faster.
- A condition on the third column only.

## Traps

- The values are found while planning, so `EXPLAIN` reads the index too.
- What the hops read counts for conflicts, like any read: a new team that someone else adds is
  between two keys that were read.

## Where

`src/sql/plan/each.rs`. Guarded by `every_way_to_read_gives_the_same_rows`, which runs each
random query this way too and counts how often, and by
`an_index_finds_rows_without_a_condition_on_its_first_column`.
