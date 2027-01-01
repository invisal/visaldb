# A cache that is new each second

Found in January 2027, in the first report of `bench/statements.py --against sqlite`: SQLite
read fewer rows in a second with 8 clients than with 1.

## What went wrong

`bench/src/bin/compare.rs` is the client for SQLite, Turso and MySQL, as pgbench is for
PostgreSQL. Like pgbench, it opened its connections anew for each measurement of a second.

In SQLite and Turso, the pages that were read belong to a connection, not to the database. So
each second began with no pages, and was over before they were all there. And I had divided
the 256 MB for pages among the clients: 32 MB each, less than the tables.

| Statement, SQLite | 1 client | 8 clients |
|---|--:|--:|
| 10 rows by part of the key | 222,000/s | 154,000/s |
| 5 rows by an index, sorted | 83,000/s | 39,000/s |
| The next 20 of the team, after a ticket | 22,000/s | 8,500/s |

Nothing is written there, so 8 clients must not be slower than 1.

## Impact

**Minor.** Only our own time. The numbers were in a first report that nobody else saw.

- **Who:** whoever measures a database that runs inside the process of its client.
- **When:** short measurements with a new connection each.
- **Repair:** measure again.
- **Since:** the first day of `compare`.

It would have made SQLite and Turso look several times slower than they are when many clients
read.

## Why

For a server, a new connection loses nothing: the pages are in the server, which stays. I took
the habit of pgbench over to databases that have no server. What made the two sides unequal
was not in a statement or a setting, but in how long a connection lived.

## The rule

**Find out where each side keeps what makes it fast, and keep that alive for the same time on
both sides.** For a server it is the server. For SQLite and Turso it is the connection.

**Readers that get slower with more clients are a sign of the measurement.** Look at that
before looking at the database.

## Guarded by

Nothing that runs. `compare` now gives every client one connection for all measurements (`main`
in `bench/src/bin/compare.rs`), and every connection of SQLite and Turso as many bytes for
pages as visaldb has for all.
