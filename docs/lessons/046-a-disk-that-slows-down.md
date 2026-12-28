# A disk that slows down on its own

Found in December 2026, when a change that made commits faster looked slower in TPC-C.

## What went wrong

Runs of 60 seconds with the same binary differed by 10% and more, and a faster binary lost
against a slower one: 1,535 transactions per second next to 1,740. I looked for the reason in the server
for a long time. It was the SSD.

## Impact

**Minor.** Only our own time, and numbers in a report that said less than they seemed to.

- **Who:** whoever compares two runs that write with several clients.
- **When:** runs of a minute or less, on this SSD. Others may differ.
- **Repair:** measure again, in another way.
- **Since:** the first benchmark with writes.

## Why

A program that does nothing but write 4 KB and call `fdatasync`, with the rate for every 2 seconds:

```
4951 4964 5041 4986 5031 5055 4987 4967 5006 5017 5026 4998 5012 4982 4956
5005 4990 4979 5012 4980 4956 5000 4994 5031 5021 5010 3617 1535 1523 1554
```

After about 50 seconds, a sync takes 0.65 ms and not 0.2 ms, for about 10 seconds. Then it is fast
again. With 16 KB for each write it is the same, so it is not the amount of data. The memory that
waits to be written (`Dirty` and `Writeback` in `/proc/meminfo`) stays flat. The device does work
of its own.

In the server, a sync was 0.35 ms in the good time, and 0.9 ms or more for 17 of every 47 seconds.
A run of 60 seconds has one or two of these, by chance. With 8 clients, every commit waits for
the sync, so the result follows the disk and not the code.

## The rule

**When two runs differ, measure the disk alone before the code.** A loop of write and sync for a
minute shows what the device does without us.

To compare two binaries where the disk decides:

- Run them one after the other several times (A, B, A, B), and compare the best or the median.
- Or count the time of each part in the server, and compare the parts that are not the sync.
- Or compare only the seconds in which the sync was fast.

## Guarded by

Nothing. `bench/statements.py` takes the best of several rounds, which helps for runs of a second.
`bench/benchbase.py` runs for a minute, and its result can be 20% off in either direction.
