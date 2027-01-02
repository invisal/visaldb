# The longer of two clocks

Found in January 2027, by CI: `a_seed_always_gives_the_same_run` failed again, a day after
[063](063-a-simulation-that-read-the-real-clock.md). Two runs of one seed were the same, but one
had 705 requests and the other 704.

## What went wrong

`Moment::elapsed` gives the longer of two times: one of the system's clock, which is the clock of
the simulation when there is one, and one of an `Instant`, which is always real.

The store asks for newer checkpoints, with one more request, if it has not heard for half of the
retention that it is the newest writer. In the simulation the retention is 1,500 ms of its own
clock. When the computer of CI stood still for 750 real ms, the store asked too. Each request can
also draw a random number, so one more can change everything after it.

## Impact

**Minor.** Only tests. CI failed now and then, and a seed that failed could not always be repeated.

## Why

063 made the start of a transaction use the clock of the simulation. `Moment` seemed to do so
already, as half of it did.

A computer that is only slow does not show it: with 15% of a CPU the test passed, as no single
wait was long enough. One that stands still does: frozen for 0.8 s after every 0.5 s, the test
failed within 2 seconds.

## The rule

**To look for real clocks, look for each `Instant` and `elapsed`, not only for `now`.** The longer
of two clocks is a real clock if one of them is.

**Test that a seed repeats while its process is frozen now and then** (`kill -STOP`, then
`kill -CONT`). That is what a busy computer does.

## Guarded by

`real_time_does_not_pass_in_a_simulation` in `src/store/s3/tests.rs`.
