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
| 008 | 2026-12-25 | [Another allocator](008-another-allocator.md) | A third of the memory, and up to 11 times as fast with musl |
| 009 | 2026-12-28 | [A row by its key](009-a-row-by-its-key.md) | Do not make every way to read a table when one finds the row |
| 010 | 2026-12-28 | [Pack the pages of a commit on several threads](010-pack-pages-on-several-threads.md) | Clients that wait for a commit have processors that do nothing |
| 011 | 2026-12-28 | [A column as it is](011-a-column-as-it-is.md) | A column needs no result that can fail |
| 012 | 2026-12-30 | [A whole word in LIKE](012-a-whole-word-in-like.md) | After a `%`, look for all characters up to the next `%` at once |
| 013 | 2026-12-30 | [DISTINCT without memory for each row](013-distinct-without-memory.md) | Ask whether a row was seen before making it |
| 014 | 2026-12-30 | [Each value of the first column](014-each-value-of-the-first-column.md) | An index on `(team, created_at)` finds a month without a team: one range for each team |
| 015 | 2026-12-31 | [The first rows before the joins](015-first-rows-before-the-joins.md) | With `LEFT JOIN`, `ORDER BY` and `LIMIT 20`, only 20 rows need the join |
| 016 | 2026-12-31 | [Rows go into the joins once](016-rows-into-joins-once.md) | Do not write NULL where a value is moved to next |

## How to add one

1. Measure first: `python3 bench/statements.py --memory --plans`. See [001](001-find-what-is-slow.md).
2. Only improve what an app does often. A statement that is not in `bench/statements.py` and
   that nobody runs every day does not need a faster way.
3. A new way to find rows needs a random test that compares it with the slow way, and that
   counts how often the new way was really used ([lesson 006](../lessons/006-test-that-does-nothing.md)).
4. Run `slt` when the planner changes. No result may be wrong.
5. Write a note here, with the numbers.

## What is still slow

Next to PostgreSQL 17.6, one client, 2026-12-28, with the profile `dist`:

| Statement | visaldb | PostgreSQL | Why |
|---|--:|--:|---|
| 20 tickets with a count of comments | 307 µs in the engine | 322 µs | All 500 tickets of the team are read with their titles, to sort them by `id`. See [015](015-first-rows-before-the-joins.md) |
| `EXISTS`, for 10,000 rows | 3,508 µs | 1,376 µs | We ask for each row. It could begin with the subquery, and look up its 2,000 customers |
| The comments of 20 tickets, by a list | 130 µs | 55 µs | A third is planning, most of it the estimate of how many rows the keys have |
| `GROUP BY`, 200,000 rows in 10 groups | 18,872 µs | 14,043 µs | Each row encodes its key, and looks it up. See [011](011-a-column-as-it-is.md) |
| 1,000 rows by a range of the key | 454 µs | 332 µs | Only 190 µs of it is finding them. The rest is sending |
| Rows by key, and most small statements | 30 to 36 µs | 21 to 24 µs | About 4 µs is the statement. A third is sending, a quarter is planning it again. See [009](009-a-row-by-its-key.md) |

With 8 clients, small statements that read reach 0.5 to 0.7 times the speed of PostgreSQL, and
most that write 0.4 to 0.8 times. For those that write, the limit is the turn of a commit, see
[010](010-pack-pages-on-several-threads.md).

These numbers are from a run under a memory limit that held visaldb and not PostgreSQL, so
visaldb is somewhat better than this: see [lesson 047](../lessons/047-a-limit-that-slows-one-side.md).
The row for `LIKE` is measured without it.
