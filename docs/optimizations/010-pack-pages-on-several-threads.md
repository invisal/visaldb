# Pack the pages of a commit on several threads

2026-12-28

## The problem

With 8 clients, `UPDATE` reached 49,000 statements per second, and TPC-C a third of PostgreSQL.
The processor was not busy.

## Why

Clients that commit at the same time are saved together: one of them takes the changes of all,
writes them to the log with one `fdatasync`, and the others wait. So what counts is how long one
such turn takes. Counters in the server, for `UPDATE` with 8 clients:

| Part of a turn | Before |
|---|--:|
| Packing about 98 pages for the log | 465 µs |
| `fdatasync` | 370 µs |
| Building the pages | 270 µs |
| All of it | about 1,100 µs |

A page goes into the log as what changed since its last version, packed with LZ4 and unpacked
again to check it. That is 5 µs for a page, one after the other, on the one thread that has the
turn. The other 7 threads wait for it.

## What I did

**From 12 pages on, they are packed by up to 4 threads** (`pack_all` in
`src/store/s3/log_pages.rs`). Packing a page needs only the page and its older version. Writing
them to the log stays in order, on one thread, so the bytes on the disk are the same as before.
A test compares them with packing one at a time.

The threads are started for each turn and end with it (`thread::scope`). There is no pool, and
nothing runs in the background. If a thread cannot be started, the pages are packed as before.

## The numbers

8 clients, statements per second:

| | Before | After |
|---|--:|--:|
| `UPDATE` | 49,000 | 56,000 |
| `UPDATE` of an indexed column | 39,000 | 47,000 |
| `UPDATE` next to a text of 9 KB | 36,000 | 44,000 |
| `INSERT` with 2 indexes | 47,000 | 52,000 |

A turn now takes about 755 µs: packing 203, `fdatasync` 227, and the rest is building pages and
taking the changes of the others.

TPC-C with 8 terminals: about 2,820 transactions per second, from 2,350, in the seconds where the
disk is fast. Over a whole minute the disk decides, see
[lesson 046](../lessons/046-a-disk-that-slows-down.md).

## When it does not help

- With one client, a turn has few pages, and no thread is started.
- Starting threads has a cost of its own. With 29 pages, packing still takes 112 µs with
  threads, where 29 pages alone would be about 145 µs. That is why it begins at 12 pages for
  each thread.

## What is left

With several clients, the turn is still the limit. What I found, and did not do, as each one
changes what is on the disk at which moment:

- **The next turn waits for the `fdatasync` of this one.** Its pages could be built and packed
  in that time. This changes the order of steps that crash safety depends on. Done in
  [018](018-one-sync-for-several-commits.md).
- **4 MB of zeros are written, and synced, when the log grows**, inside a turn. That is where
  the slowest commits come from. [Lesson 024](../lessons/024-a-sync-that-saves-the-size.md)
  says why the zeros are needed.
- **Each log file is copied** for the history. On a local disk, a second name for the same file
  would do. Together with the zeros, we write about 3 times the bytes of the log.
- **The first write of a transaction costs about 20 µs** more than the next ones: `INSERT` alone
  takes 22.5 µs, and 4.2 µs each when 10 are in one transaction.
