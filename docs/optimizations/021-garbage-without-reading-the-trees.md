# Garbage without reading the trees

2027-01-01

## The problem

A GC reads every tree that is needed. It ran inside a commit, once a quarter more pages were in
use than were live, so one commit in many waited for work that grows with the database. The
first commit after opening always did.

## What changed

A commit says which pages it replaced. Those are forgotten after the flush that has the commit,
without reading a tree, see
[Pages that a commit replaced](../internals/03-segments.md#pages-that-a-commit-replaced). The GC
that reads the trees stays for what this leaves.

## Measured

`bench/src/bin/gc.rs`: a table of 2,000,000 rows, then 200,000 commits by one client that each
change one row. Before is `963c5c5`. Both were built in the repository, write to the same disk,
and ran one after the other, three times each.

| | Before | After |
|---|--:|--:|
| GCs that read the trees | 47 to 52 | 5 to 6 |
| Time in them, together | 1.4 to 1.7 s | 0.02 to 0.06 s |
| Commits in a second | 2,718 to 3,057 | 2,747 to 2,920 |
| Half of the commits took at most | 0.24 ms | 0.24 ms |
| 99.9% took at most | 19 to 20 ms | 20 ms |
| Pages in use at the end | 57,913 | 48,177 |
| On the disk | 1,054 to 1,061 MB | 959 to 962 MB |

The pages in use are of one run each.

## What it says

- **Fewer GCs:** about 9 of 10 are gone. The few that are left came while loading ended and for
  what the new way leaves.
- **Not faster:** the commits in a second are the same. Two runs of the same program differ by
  more than the two programs do. A commit waits for the disk, and the GC was 2% of the time.
- **Not steadier here:** with 170 MB of pages, a GC takes 30 ms, which is what a flush takes
  too, so the slowest commits are as slow as before. The time of a GC grows with the database,
  and this table is too small to show it.

## What was tried and changed

At first, a compaction ran for every 16 MB of pages that were forgotten, which is 3 times as
often as a GC compacted. Now it runs for every 64 MB. The runs with the first rule were 15% to
24% slower than before in two pairs, but the runs of one program differ by as much, so that is
not shown. The reason for 64 MB is the work: with 16 MB, a page is moved for every page that is
forgotten.
