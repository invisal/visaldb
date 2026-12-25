# The next page after a row

2026-12-25

## The problem

This is how an app asks for the next page, if it does not use `OFFSET`:

```sql
SELECT ... FROM tickets
WHERE team = 7 AND (created_at < $1 OR created_at = $1 AND id < $2)
ORDER BY created_at DESC, id DESC LIMIT 20;
```

There is an index on `(team, created_at)`. We began at the newest ticket of the team, and threw
away all rows until the place where the page begins. The deeper the page, the slower it was, which
is what this kind of page is meant to avoid.

## The idea

An `OR` says nothing certain about `created_at`, but both sides together do:

```text
created_at < $1                    → created_at <= $1
created_at = $1 AND id < $2        → created_at <= $1
either of them                     → created_at <= $1
```

So the planner takes the limits of each side, and keeps the widest. The read begins at `$1`. The
whole condition is still checked for each row, so the limit may be too wide, but never too narrow.

## The numbers

| | Before | After |
|---|--:|--:|
| Rows read, for 20 rows in the middle | 250 | 21 |
| Inside the engine | 189 µs | 43 µs |
| With the server | 224 µs | 103 µs |

PostgreSQL takes 209 µs, as it does not do this. There, people have to write
`(created_at, id) < ($1, $2)`.

## Where

`Limits::add_sides` in `src/sql/plan.rs`. The random test of all ways to read a table makes
conditions with `OR` like these.
