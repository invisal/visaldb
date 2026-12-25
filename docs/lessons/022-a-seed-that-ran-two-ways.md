# A seed that ran two ways

Found in December 2026, when the simulation in `src/sql/sim.rs` moved from the store of one file
to segments.

## What went wrong

`a_seed_always_gives_the_same_run` failed now and then: the same seed made a few hundred commits
in one run, and twice as many in the next. A failure that a seed finds could then not be repeated.

## Why

GC begins from the pinned roots, and `Space::begin_gc` took them from a `HashMap`, whose order
is random in each process and each map. The order decides which pages GC reads first, and so
which pages stay in the cache of 64 pages. Then a later read was a request or not. The simulated
objects draw a random number for every request, to decide whether it fails, so one request more
moved every fault after it.

The store of one file had the same order, but its faults were counted differently, and a hit or
miss in the cache rarely changed what failed.

## The rule

**What a seeded test depends on must not come out of a `HashMap` or `HashSet` in their order.**
Sort it, or use a `BTreeMap`. It does not matter for correctness, only for repeating a run, and
so nothing else notices. Look for it where requests or reads are made, as each of them can draw
from the random numbers.

## Guarded by

`a_seed_always_gives_the_same_run`, which only fails sometimes. Run it a few times after changing
what GC or the cache does.
