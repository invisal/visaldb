# Where an UPDATE spends its time

2026-12-31

Nothing changed in the code here. This says where the time of an `UPDATE` goes, and why it is
not the `UPDATE`.

## The problem

One statement without its commit, with one client. It is what one more statement adds to a
transaction: the time of a transaction of 200 statements less that of one of 10, by 190.

| | visaldb | PostgreSQL |
|---|--:|--:|
| `SELECT` of a row by its key | 27.1 µs | 20.0 µs |
| `INSERT` | 20.5 µs | 18.9 µs |
| `UPDATE` of a row of 40 bytes | 30.0 µs | 23.8 µs |
| `UPDATE` of a row of 600 bytes | 41.3 µs | 25.9 µs |

`INSERT` is the same, and `UPDATE` is 6 to 15 µs more than in PostgreSQL.

## Where it goes

Samples of the stacks of the server, with one client that runs 100 `UPDATE` of a random customer
in each transaction. 289 samples, so one is about 0.16 µs of a statement:

| Part | Samples | Share |
|---|--:|--:|
| The commit | 81 | 28% |
| Sending the answer (`send`) | 57 | 20% |
| Planning the statement | 47 | 16% |
| Finding the row | 37 | 13% |
| Reading the request | 19 | 7% |
| Changing the row | 17 | 6% |
| The rest: the protocol, the transaction | 31 | 11% |

- **The commit** is 13 µs for each row. 18 samples are `fdatasync`. The others are the 2 pages
  that each row changes: 16 build them, 27 write them to the log, and 13 of those start threads
  to pack and wait for them. PostgreSQL writes a record of the row.
- **Planning** is 7 µs: 14 samples read the definition of the table, 12 choose the way to the
  row, 10 bind the names. It is done for each run of a prepared statement, and PostgreSQL keeps
  its plan.
- **Finding the row** is 6 µs, and 15 of its 37 samples read a page from a segment, as the cache
  of 256 MB does not hold all tables. 10 of those 15 open the file, ask for its size and close
  it, for each read.
- **Changing the row** is 3 µs.

So finding and changing the row is 9 of 45 µs. There is nothing in the `UPDATE` itself that would
close the gap.

## What would help

The second column is my estimate from the samples, not a measurement.

| What | Worth, for an `UPDATE` | Size of the change |
|---|--:|---|
| A plan that is kept for a prepared statement | about 5 µs | Large. It is the first point of [what would help most](README.md#what-would-help-most), and helps every small statement |
| Fewer pages for a row: the internal page above a leaf changes only because the leaf has a new ID | about 5 µs | Very large. It is how the tree works |
| Segment files that stay open | about 1.4 µs, when the cache is smaller than the data | Small, but a file that is deleted must be closed too |

## How I measured

`perf` is not allowed for users on this computer (`kernel.perf_event_paranoid` is 4). So:

1. Build with symbols, in a folder of its own:
   `CARGO_PROFILE_DIST_STRIP=none CARGO_PROFILE_DIST_DEBUG=1 cargo build --profile dist --target-dir target/prof`.
2. Start the server through a program that first calls `prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY)`
   and then becomes the server, so that another program of the same user may read its stacks.
3. While pgbench runs, call `eu-stack -i -p <pid>` again and again, and pipe the result through
   `c++filt`, which knows the names of Rust.
4. Count the samples of the thread of the connection by the functions in them.

A sample takes about 0.4 s, so 150 seconds give about 400. That is enough for parts of 5% and
more, and not for less.
