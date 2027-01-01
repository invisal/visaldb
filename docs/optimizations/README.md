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
| 017 | 2026-12-31 | [The way of the row before](017-the-way-of-the-row-before.md) | A subquery that runs for each row takes the index of the row before, and counts nothing |
| 018 | 2026-12-31 | [One sync for several commits](018-one-sync-for-several-commits.md) | The next commit is written while the disk works for this one |
| 019 | 2026-12-31 | [What packing a page costs](019-what-packing-a-page-costs.md) | Not kept: a faster way to pack a changed page does not show with 8 clients |
| 020 | 2026-12-31 | [Where an UPDATE spends its time](020-where-an-update-spends-its-time.md) | Nothing to change: it is the commit, the answer and the plan, not the row |
| 021 | 2027-01-01 | [Garbage without reading the trees](021-garbage-without-reading-the-trees.md) | 9 of 10 GCs are gone, and commits are as fast as before |

## How to add one

1. Measure first: `python3 bench/statements.py --memory --plans`. See [001](001-find-what-is-slow.md).
2. Only improve what an app does often. A statement that is not in `bench/statements.py` and
   that nobody runs every day does not need a faster way.
3. A new way to find rows needs a random test that compares it with the slow way, and that
   counts how often the new way was really used ([lesson 006](../lessons/006-test-that-does-nothing.md)).
4. Run `slt` when the planner changes. No result may be wrong.
5. Write a note here, with the numbers.

## What is still slow

Next to PostgreSQL 17.6, one client, 2026-12-31, with the profile `dist`, on the computer where
the notes above were measured. In µs:

| Statement | visaldb | PostgreSQL | Why |
|---|--:|--:|---|
| `EXISTS`, for 10,000 rows | 2,929 | 1,414 | The results for all customers are found at once already, from all orders. 29% of the time decodes customers of 600 bytes for one number, 27% reads the orders into the table of results, 14% looks each customer up. See [016](016-rows-into-joins-once.md) |
| The comments of 20 tickets, by a list | 126 | 58 | In the engine it is 68 µs. A third is planning: 8 of the 20 ranges are counted, with two ways down the tree each. The rest reads 40 rows through the index |
| A count for each of 10 orders, in `SELECT` | 85, before [017](017-the-way-of-the-row-before.md) | 46 | The subquery runs for each order, as a batch only pays from about 15 rows. In the engine it is 45 µs now, and was 60. Each run still finds its tables and binds its names again |
| Page 6 of the team, with `OFFSET 100` | 107 | 61 | The 100 rows that are skipped are read from the table, as `deleted_at` is not in the index |
| The newest 20 of a team, with their author | 81 | 47 | In the engine it is 44 µs, and 20 of them are planning: the tickets are counted once for each order of the two tables |
| How many tickets a team has, not deleted | 334 | 213 | 500 rows through an index. Each one is looked up in the tree of the table. PostgreSQL has the place of the row in the index |
| `LIKE '%part%'`, 100,000 rows | 11,698 | 7,491 | Reading 60 MB of customers. See [012](012-a-whole-word-in-like.md) and [lesson 055](../lessons/055-a-time-that-waits-for-memory.md) |
| The first 10 of 20,000, without an index | 1,461 | 1,115 | 65% of the time decodes all columns of each row, and only `total` and `id` say whether it is one of the 10 |
| `GROUP BY`, 200,000 rows in 10 groups | 18,555 | 14,003 | Half is decoding the rows. A quarter finds the group: the key is encoded, hashed and compared for each row. See [011](011-a-column-as-it-is.md) |
| 20 tickets with a count of comments | 414 | 318 | All 500 tickets of the team are read with their titles, to sort them by `id`. See [015](015-first-rows-before-the-joins.md) |
| 1,000 rows by a range of the key | 455 | 328 | Only 190 µs of it is finding them. The rest is sending |
| Rows by key, and most small statements | 29 to 34 | 21 to 25 | About 4 µs is the statement, and 3 of them plan it again. The server needs 3 system calls for a statement: wait, receive, send. See [009](009-a-row-by-its-key.md) |

## What would help most

1. **A plan that is kept.** A prepared statement is planned again for each run, with counts in
   the tree. That is 40 to 75% of the time in the engine of the statements of a page: 8 of 19 µs
   for the newest 20 tickets of a team, 20 of 44 µs with their author, 34 of 45 µs for the next
   page after a ticket. A plan depends on the values, so what can be kept is its shape: which
   index, which order of the tables. The ranges are made from the values of each run.
2. **The index first, the rows later.** With `ORDER BY ... LIMIT 20` that no index gives, read
   what the order needs from the index, and the rows of the 20 only. 20 tickets with a count of
   comments would go from 307 to about 50 µs in the engine.
3. **Decode what decides first.** For the first 10 rows of 20,000 without an index, decode the
   columns of `ORDER BY`, and the others only if the row is one of the first so far.

With 8 clients, small statements that read reach 0.6 to 0.85 times the speed of PostgreSQL. A
row that is written with its commit reaches 0.9 times since
[018](018-one-sync-for-several-commits.md), and 10 statements that write in one transaction 0.5
to 0.95 times. For those, the limit is the work of the processor in the turn of a commit, for
the 2 pages that each row changes, see [019](019-what-packing-a-page-costs.md) and
[020](020-where-an-update-spends-its-time.md).

The whole report was made without a memory limit on the server, see
[lesson 047](../lessons/047-a-limit-that-slows-one-side.md). Two runs of it differ by up to 10%
for one statement, so a difference of that size between two reports says nothing.
