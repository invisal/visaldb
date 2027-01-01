# A fix that was not measured

Found in January 2027, in the first reports of `bench/statements.py --against sqlite`: SQLite
read fewer rows in a second with 8 clients than with 1.

## What went wrong

`bench/src/bin/compare.rs` is the client for SQLite, Turso and MySQL, as pgbench is for
PostgreSQL. Nothing is written by these statements, so 8 clients must not be slower than 1:

| `WHERE first column of the key = a value, 10 rows`, SQLite | 1 client | 8 clients |
|---|--:|--:|
| At first | 222,000/s | 154,000/s |
| After my first fix | 232,000/s | 159,000/s |
| After the second | 261,000/s | 1,547,000/s |

I found a reason that was true. `compare` opened its connections anew for each measurement of
a second, as pgbench does, and in SQLite the pages that were read belong to a connection. So
each second began with no pages. I gave every client one connection for all measurements, wrote
this note about it, and pushed both. I did not measure the statement again.

It was not the reason. SQLite counts the memory that it uses, and has one lock for that, for
all connections. A statement that returns several rows asks for memory often, so 8 clients
waited for each other. Its documentation says to turn the counting off
(`SQLITE_DEFAULT_MEMSTATUS=0`). One run with it off, and one with it on, showed it in a minute.

## Impact

**Minor.** Only our own time, and one wrong report.

- **Who:** whoever reads the SQLite report of the run of `50c28a9`. There, SQLite is up to
  10 times too slow with 8 clients in the statements that read a few rows.
- **Repair:** run it again. The report now says that the counting is off.
- **Since:** the first day of `compare`, for a few hours.

## Why

The first reason explained the numbers, so I stopped looking. A reason that fits is not yet the
reason. And the fix was for a measurement, so the measurement itself was the test, and it was
there to run.

## The rule

**A fix is done when the number that showed the mistake has changed.** Run that one statement
again before writing down why it was slow.

**Readers that get slower with more clients share something.** Look for the lock before
looking at the disk or the cache.

**Find out where each side keeps what makes it fast, and keep that alive for the same time on
both sides.** This was the first fix, and it stays: for a server it is the server, for SQLite
and Turso it is the connection.

## Guarded by

Nothing that runs. `Sqlite::open` in `bench/src/bin/compare.rs` turns the counting off, and
`main` there gives every client one connection for all measurements.
