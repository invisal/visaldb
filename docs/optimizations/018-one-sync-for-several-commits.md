# One sync for several commits

2026-12-31

## The problem

With 8 clients, statements that write reached 0.45 to 0.85 times the speed of PostgreSQL, and a
single `UPDATE` with its commit 0.70 times. With one client it was 0.6 to 0.9 times.

## Why

Commits take turns. Whoever had the turn built the pages, packed them, wrote them to the log and
waited for `fdatasync`, and only then the next one began. Timers in the server, for `UPDATE` with
8 clients and 10 statements in each transaction:

| Part of a turn | µs |
|---|--:|
| `fdatasync` | 220 |
| Packing about 58 pages | 115 |
| Building the pages | 70 |
| Writing the record | 35 |
| Making the changes of the others again | 30 |
| Its own changes on the newest root | 15 |
| All of it | about 480 |

A turn saved only 2 to 3 transactions, as the other clients still ran their statements. A client
that was ready waited for the rest of the turn that ran, and then for its own: about 720 µs of a
cycle of 1,460 µs. In PostgreSQL the whole cycle is 690 µs. There, each client writes its own
record, and only the sync is one after the other.

So the processor did nothing while the disk worked, and the disk did nothing while the processor
worked.

## What I did

**A commit has the turn only while it uses the processor.** It writes its record to the log
file, gives the turn on, and then waits for the sync. The next commit builds on it and is written
after it, while the disk still works for the first.

| Step | Who | What |
|---|---|---|
| 1. Write | One commit at a time | Builds and packs the pages, and writes the record after the one before. No sync |
| 2. Sync | One sync at a time | `fdatasync` of the file. It saves every record that was written before it began |
| 3. Count | Whoever synced | The commits that the sync saved become visible, in their order, and their clients get the answer |

What keeps it safe:

- **A commit that is written does not count.** No transaction begins with it, no reader sees it,
  and no client has an answer. Only the next commit builds on it, and that one is after it in
  the file, so it is never safe without it. `PageStore::root` is as before, and the new
  `newest_root` is only for the commit that is written next.
- **The bytes on the disk are the same.** Records are written in order by one writer. The
  format of the log did not change, and every commit still has its record and its time, so a
  restore to any commit is as before.
- **A crash keeps the first ones or nothing.** Of several records that were written before one
  sync, a power failure can keep any number of the first. Opening reads the records in order,
  stops at the first that is not whole, and writes zeros over the rest, so a later record
  without the one before it never comes back.
- **A sync that fails loses all that waited for it.** Each of them gets `CommitUnknown`, the log
  takes no more changes, and the next file begins after zeros in their place. That is what one
  failed commit did before.
- **Other changes wait for the sync first.** A flush, a new branch and a restore only know what
  counts, so they sync what is written before they begin.
- **Conflicts know the commits that are written.** A transaction begins with the newest root
  that is safe. The keys of the commits after it are kept until those are safe, so it is checked
  against them when it commits, and its changes are made again after them.

There is no background job and no thread: the sync is done by the client that waits for it.

The store has two new functions for it, `write_commit` and `sync_commit`. `commit` is both, one
after the other, and a store without a local log does everything in the first.

## The numbers

The commit before the change and this one, built the same way, run in turns on the same disk
([lesson 056](../lessons/056-the-side-that-always-runs-second.md)). 8 clients, statements per
second, of two runs each:

| | Before | After | |
|---|--:|--:|--:|
| `UPDATE` 100 rows, with its commit | 8,100 to 8,400 | 10,900 to 11,400 | 1.35x |
| `UPDATE` a row, with its commit | 12,200 | 15,500 to 15,800 | 1.26x to 1.29x |
| `INSERT` a row, with its commit | 13,300 to 13,600 | 16,100 to 16,500 | 1.18x to 1.25x |
| `SELECT FOR UPDATE`, then `UPDATE` | 38,800 to 39,700 | 45,500 to 46,100 | 1.16x to 1.17x |
| `UPDATE` of a column in an index | 39,900 to 47,500 | 49,500 to 50,700 | 1.07x to 1.24x |
| `INSERT`, with 2 indexes | 55,200 | 61,400 | 1.11x |
| `INSERT` of 10 rows | 31,600 to 32,500 | 35,100 to 35,500 | 1.08x to 1.12x |
| `INSERT ON CONFLICT DO UPDATE` | 66,100 | 70,900 | 1.07x |
| `UPDATE` | 50,800 to 54,100 | 53,100 to 55,400 | 1.02x to 1.04x |
| `INSERT` | 105,100 to 106,200 | 104,200 to 104,900 | 0.99x |

Next to PostgreSQL, with 8 clients:

| | Before | After |
|---|--:|--:|
| `INSERT` a row, with its commit | 0.72x | 0.92x |
| `UPDATE` a row, with its commit | 0.70x | 0.88x |
| `UPDATE` 100 rows, with its commit | 0.65x | 0.80x to 0.90x |
| `UPDATE`, 10 in a transaction | 0.49x | 0.53x |

A turn is now about 200 µs: packing 100, building 50, writing 25, and the changes of the others
and its own 25. It saves 1.4 to 1.7 transactions. The sync is still 200 to 215 µs, next to it.

## When it does not help

- **With one client**, nothing is written while the disk works. All statements are the same as
  before, 0.99 to 1.00 times.
- **Where the processor is the limit.** With 10 statements in a transaction, a commit has about
  20 pages, and the turn is all processor now. `UPDATE` gained 2 to 4%. See
  [019](019-what-packing-a-page-costs.md).
- **Without a local log**, a commit is a segment, and nothing changed.

## What is left

- **A turn still builds, packs and writes.** Packing and writing could be a step of their own,
  after building, so that two commits use two processors. That needs the pages of a commit that
  is not written yet in memory, for the commit that builds on it. I estimate 15% for `UPDATE`
  with 8 clients, and did not do it.
- **A commit whose client left** after the write and before the sync counts with the next sync:
  of the next commit, or of the check for a flush that the server makes every second.
