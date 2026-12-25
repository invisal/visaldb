# Find what is slow for no reason

2026-12-25

## The problem

A time alone does not say whether something is slow. 9 ms is fine for adding up 100,000 rows,
and far too much for a list of four statuses.

## What I did

`bench/statements.py` compares each statement with PostgreSQL. I added the ones that an app runs
all day, on the tables of a help desk with 100,000 tickets:

- **Pages of an app**: log in, the newest 20 of a team, the next page, a list with the names of
  the users, the comments of 20 tickets, search in titles.
- **Numbers for a dashboard**: how many are open, how many in each status, the last one of each
  team, those without a comment.
- **Changes of an app**: `INSERT ... RETURNING`, `INSERT` of 10 rows, `UPDATE ... RETURNING`.

And there is a new way to run it, which needs no Docker and takes a few seconds:

```sh
python3 bench/statements.py --memory          # memory and rows read
python3 bench/statements.py --memory --plans  # and why
```

For each statement it shows:

| | |
|---|---|
| Rows | How many it returned |
| Rows read | How many it took from a table or an index |
| Memory | The most that it had at one time, without the cache of pages |
| Allocations | How often it asked for memory |
| Time | Inside the engine, without the server |

**Rows read next to rows returned finds the bad plans.** This is what stood out:

| Statement | Rows | Rows read |
|---|--:|--:|
| How many in each status | 4 | 100,000 |
| Which statuses there are | 4 | 100,000 |
| The last ticket of each of 200 teams | 200 | 100,000 |
| The next 20 of a team, after a ticket | 20 | 250 |

**Allocations next to rows read finds slow loops.** One or more for each row is worth a look.

## How much memory a statement needs

Most need 4 to 60 KB. These need the most:

| Statement | Memory | For |
|---|--:|---|
| The 10 authors with the most tickets | 5.4 MB | A join of 110,000 rows, and 20,000 groups |
| `row_number()`, 20,000 rows | 3.7 MB | All rows have to be there |
| Sort 20,000 rows | 2.5 MB | The same |
| 20,000 rows with 200,000 | 1.5 MB | The hash table of the smaller side |
| `EXISTS`, for 10,000 rows | 0.9 MB, was 1.9 MB | See [005](005-subqueries-in-batches.md) |

The normal report also has the memory of the whole server, next to that of PostgreSQL.
It leaves out what Linux keeps of the files. Both have 256 MB for pages:

| | visaldb | PostgreSQL |
|---|--:|--:|
| With the data | 293 MB | 180 MB |
| After all statements, with 8 clients | 1,019 MB | 284 MB |

**That is too much, and not solved yet.** Only statements that write make it grow, mostly at once
when they begin. It was the same before these optimizations. At least 200 MB of it are not
in use: `malloc` of glibc keeps free memory for each thread. In a shorter test with only writes,
`MALLOC_ARENA_MAX=2` took it from 656 to 446 MB, but `UPDATE` was then about 17% slower. The binaries
that we distribute for Linux use musl, which has another `malloc`, so measure those too.

## Traps

- The statements must be prepared before the clock starts, as clients do. My first version parsed
  each time, and that hid what I was looking for in the fast ones.
- The new statements that write do it in a table of their own (`drafts`). Otherwise the ones after
  them would read other rows than before.
- The tool runs with a limit of 4 GB for its memory.
