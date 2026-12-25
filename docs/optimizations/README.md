# Optimizations

What made visaldb faster, why it was slow before, and what each change is worth. Each note has
the numbers from before and after, and says when the change does **not** help, so that nobody has
to find that out again.

| # | Date | Note | In one line |
|---|---|---|---|
| 001 | 2026-12-25 | [Find what is slow for no reason](001-find-what-is-slow.md) | Rows read next to rows returned says more than the time |
| 002 | 2026-12-25 | [Hop from group to group](002-hop-from-group-to-group.md) | `GROUP BY status` reads 4 rows, not 100,000 |
| 003 | 2026-12-25 | [The next page after a row](003-next-page-after-a-row.md) | Every side of an `OR` can still say where to begin |
| 004 | 2026-12-25 | [Begin near the last key](004-begin-near-the-last-key.md) | Rows of one index range are often in the same few leaves |
| 005 | 2026-12-25 | [Subqueries for many rows at once](005-subqueries-in-batches.md) | Join the rows with the subquery, do not run it for each |
| 006 | 2026-12-25 | [Count rows, not values](006-count-rows.md) | `count(id)` is `count(*)` if `id` is never NULL |
| 007 | 2026-12-25 | [Less work for each row](007-less-work-for-each-row.md) | Do not build what is thrown away |

## How to add one

1. Measure first: `python3 bench/statements.py --memory --plans`. See [001](001-find-what-is-slow.md).
2. Only improve what an app does often. A statement that is not in `bench/statements.py` and
   that nobody runs every day does not need a faster way.
3. A new way to find rows needs a random test that compares it with the slow way, and that
   counts how often the new way was really used ([lesson 006](../lessons/006-test-that-does-nothing.md)).
4. Run `slt` when the planner changes. No result may be wrong.
5. Write a note here, with the numbers.

## What is still slow

Next to PostgreSQL 17.6, one client, 2026-12-25:

| Statement | visaldb | PostgreSQL | Why |
|---|--:|--:|---|
| `EXISTS`, for 10,000 rows | 3,802 µs | 450 µs | We ask for each row. It could begin with the subquery, and look up its 2,000 customers |
| 20 tickets with a count of comments | 1,291 µs | 314 µs | We join and group all 500 tickets of the team, and then keep 20. It could stop after 20, as they are sorted by the key |
| Tickets for each day of a month | 9,031 µs | 2,259 µs | The index begins with the team, which has no condition. It could hop from team to team, as in 002 |
| `GROUP BY`, 200,000 rows in 10 groups | 24,603 µs | 12,861 µs | Each row encodes its key, and looks it up |
| 1,000 rows by a range of the key | 575 µs | 286 µs | Only 190 µs of it is finding them. The rest is sending |
| Rows by key, and most small statements | 32 µs | 22 µs | About 5 µs is the statement. The rest is the way through the server |

With 8 clients, most statements that write reach 0.3 to 0.9 times the speed of PostgreSQL. And the server
needs [much more memory than its cache](001-find-what-is-slow.md#how-much-memory-a-statement-needs)
after many writes.
