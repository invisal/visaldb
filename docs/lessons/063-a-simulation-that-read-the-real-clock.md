# A simulation that read the real clock

Found in January 2027, by CI, with the commit that added `TAKE`:
`a_seed_always_gives_the_same_run` failed on Linux and on macOS. Two runs of one seed of the
queue workload had 407 and 417 commits.

## What went wrong

A simulation has its own clock, which moves 1 ms each time a client has its turn. The store
read it. A transaction did not: `WriteTxn` and `Snapshot` took their start from
`SystemTime::now()`, and `TAKE` decides with that start which leases are over.

The queue of the workload has `LEASE 1 SECONDS`. On my computer a run of a seed takes much less
than a second, so no lease ever ended, and both runs were the same. On the computers of CI a
run takes longer, and how many leases ended was a matter of how fast that computer was.

## Impact

**Minor.** Only tests.

- **Who:** nobody who uses the database. CI failed for every change.
- **What it hid:** on a fast computer the workload never saw a lease that ended, which it was
  written to see. And a seed that failed could not have been repeated.
- **Repair:** none needed.
- **Since:** `756f9b3`, for an hour.

## Why

`now()`, `CURRENT_DATE` and the cutoff of a series read the same start before, and no workload
noticed: nothing they decide changes within the seconds of a run. `TAKE` was the first
statement whose result is another one a second later.

I ran the test on one computer, which was fast. A test of "always the same" that runs in one
place only says that this place is always the same.

## The rule

**In a simulation, every clock is the clock of the simulation.** Before a feature that decides
by time goes into a workload, look for each `SystemTime::now()` and `Instant::now()` that it
can reach.

**A time in a workload must be short in the time of the simulation, not in real time.** A
lease of 1 second is 1,000 turns of a client, and a session has up to 2,500.

## Guarded by

`a_seed_always_gives_the_same_run` in `src/sql/sim.rs`, now that transactions start at
`time_now` of `src/store/s3/mod.rs`, which is the clock of the simulation when there is one.
