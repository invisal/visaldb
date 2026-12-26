# Another allocator

2026-12-25

## The problem

After the full benchmark, the server had 1,019 MB, with a cache of 256 MB for pages. It grew
when statements wrote, and never went down again.

## Why

I logged what `malloc` had given out, next to the memory of the process:

| | In use | Free, but kept | Process |
|---|--:|--:|--:|
| After loading the data | 187 MB | 125 MB | 313 MB |
| After 3 seconds of `UPDATE`, 8 clients | 271 MB | 352 MB | 623 MB |
| After everything, and 12 seconds of rest | 271 MB | 423 MB | 688 MB |

So nothing leaks: what is in use is the cache, and it stays the same. The rest is free memory that
glibc cannot give back. Each thread allocates in an area of its own. The pages that go into the
cache live long, and are between many small things that live for one statement. An area with one
page left in it stays.

## What I did

**mimalloc is the allocator of the server** (`cli/src/main.rs`). It keeps each size apart, so a
page is never between small things. The library itself has no allocator: that is up to the program
that uses it.

**The bytes of a page are an allocation of their own** (`src/store/page.rs`). With the 24 bytes
that belong to it, a page had 4,120 bytes, and the next size of mimalloc is 5,120. A fifth of the
cache was lost.

## The numbers

With 8 clients, the memory at the end of a test with writes, reads and large results:

| | glibc | mimalloc | and pages on their own |
|---|--:|--:|--:|
| Memory | 691 MB | 456 MB | 367 MB |
| `UPDATE` | 45,145/s | 50,687/s | 51,261/s |
| Sort 20,000 rows | 833/s | 1,020/s | 990/s |

After the full benchmark: **1,019 MB before, 354 MB now**. PostgreSQL has 284 MB.

The binaries for Linux that we distribute use musl, and there it matters much more:

| 8 clients | musl | musl with mimalloc |
|---|--:|--:|
| A row by key | 20,434/s | 156,207/s |
| The newest 20 of a team, with their author | 6,741/s | 59,344/s |
| Sort 20,000 rows | 82/s | 932/s |
| `UPDATE` | 17,758/s | 44,063/s |

See [lesson 033](../lessons/033-the-binary-nobody-measured.md).

## What did not help

- `MALLOC_ARENA_MAX=2` for glibc: less memory, but `UPDATE` was about 17% slower.
- `MIMALLOC_PURGE_DELAY=0`, to give memory back at once: 409 and not 460 MB, but `UPDATE` was 20%
  slower.
- Version 2 of mimalloc: 488 MB. Version 3 shares memory between threads better.
- jemalloc was not tried: it did not build here, as its script wants `gcc`.

## Traps

- **Compare the files before you compare the numbers.** One build failed, and the script copied the
  binary of the one before under the new name. Only the same size of both gave it away.
- **Run both versions at the same time when it is about writes.** This computer has slow moments of
  15 seconds, in which a write takes twice as long. One version after the other looked like half
  the speed. With both servers running, and one second for each in turn, there was no difference.
