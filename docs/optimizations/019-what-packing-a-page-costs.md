# What packing a page costs

2026-12-31

Nothing changed in the code here. This says what I measured and tried, so that nobody has to
find it out again.

## The problem

After [018](018-one-sync-for-several-commits.md), a commit has the turn for about 200 µs with 8
clients, and half of that packs about 40 pages for the log. Each row of a random `UPDATE` changes
2 pages or more: its leaf, and the internal page above it, where only the ID of the leaf differs.

## What I measured

One page alone, in a release build, on one thread with nothing else running:

| Part | ns |
|---|--:|
| LZ4 with the older page as its dictionary | 826 |
| LZ4 of a whole page | 620 |
| Unpacking a changed page again, to check it | 89 |
| Unpacking a whole page again | 505 |
| CRC-32 of a page | 67 |
| A changed page, all of it | about 1,200 |
| A whole page, all of it | 1,386 |

In the server with 8 clients, a page takes 2.3 to 2.8 µs of the turn, about twice that. All 12
processors are busy there, and the pages are not in the cache of the processor.

**A quarter of the pages are packed whole.** A page is written as the difference to an older one
only if that one is in the same file of the log. Under this load, 16 MB of pages are reached
within a second, and the server looks once a second whether a flush is due. So there is a flush
every second, and each flush begins a new file. I counted the segments while the benchmark ran:
one more each second.

## What I tried

| What | Result |
|---|---|
| LZ4 and CRC-32 built for speed, not for size, in the profile `dist` | Packing took 121 µs a turn, and 115 µs before. No change |
| Finding the difference by comparing the page with the older one at the same places, written as the same LZ4 block | 243 ns for a page, and not 826. A changed page takes 612 ns, and not about 1,200. It also takes fewer bytes for `UPDATE`: 260 for a page, and not 370. In the server, `UPDATE` with 8 clients was 61,200 and 62,700 statements per second, and 59,900 to 61,100 before. That is within what two runs differ by |
| Packing on one thread only | 33 pages: 81 µs, and 83 µs with 2 threads. 52 to 59 pages: 115 to 141 µs, and 104 to 117 µs with 4 threads |

I took the second one out again. It is 70 lines for a second way to write the same block, and
the benchmark does not show it.

Comparing at the same places only fits when rows are changed where they are. For `INSERT`, where
rows move, 2 of 17 pages fit, and the others still need LZ4.

## Why it did not help

The search of LZ4 was 826 of about 1,200 ns for a changed page, but changed pages are not all of
the turn: a quarter of the pages are whole, building is 50 µs, and starting and joining the
threads costs about as much as they save below 50 pages. And since 018, half of a cycle is the
statements themselves, see [020](020-where-an-update-spends-its-time.md).

## What is left

- **A flush every second.** With fewer flushes, fewer pages are packed whole, and there are
  fewer segments to write. When to flush also decides how much is lost with the local disk, so
  I did not touch it.
- **Checking each page by unpacking it** is 0.1 to 0.5 µs of a page. It finds a mistake in
  packing while the page is still there, so it stays.
