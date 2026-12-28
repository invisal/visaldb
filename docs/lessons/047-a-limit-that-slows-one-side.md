# A limit that slows one side

Found in December 2026, at the last measurement of a night of work on speed.

## What went wrong

I ran `bench/statements.py` under the memory limit that I use for builds
(`systemd-run --scope -p MemoryMax=8G`). In the report, visaldb was 8% slower with 8 clients than
before the work, and `LIKE '%part%'` took 19.6 ms and not 12.2 ms. The same binary, started
without the limit a few minutes later, was faster than before in every one of these.

## Impact

**Minor.** Only our own time. The wrong numbers did not go into a note.

- **Who:** whoever measures under a limit that holds only one of the two servers.
- **When:** `bench/statements.py` or `bench/benchbase.py` inside a scope of systemd.
- **Repair:** measure again without it.
- **Since:** this one run.

## Why

The script starts visaldb itself, so the server is inside the scope. PostgreSQL and pgbench run in
Docker, which is outside. So the limit is for one side only.

The same binary and the same tables, median of 3 x 1 s:

| | Inside the scope | Outside |
|---|--:|--:|
| A row by key, 8 clients | 148,913/s | 190,593/s |
| `SELECT 1`, 8 clients | 226,075/s | 275,522/s |
| `LIKE '%part%'`, 1 client | 19,572 µs | 12,505 µs |
| How many tickets a team has, 1 client | 365 µs | 283 µs |

I did not find out which part of the limit does it. The server has 350 MB, far from 8 GB. But
the files that it writes and reads count for the limit too, as long as Linux keeps them in memory,
and a run writes several GB. The two columns also differ in what ran before: the whole benchmark
inside, only these statements outside.

## The rule

**A limit must hold both sides of a comparison, or neither.** Build under the limit, then measure
with `--no-build`, in the way the numbers that you compare with were made.

## Guarded by

Nothing. The report does not say under which limits it ran.
