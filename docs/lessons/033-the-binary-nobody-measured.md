# The binary that nobody measured

Found in December 2026, when looking for why the server needs so much memory.

## What went wrong

The binaries that we distribute for Linux were up to 11 times slower with 8 clients than the ones
that we measured: 20,000 rows by key per second, and not 150,000.

## Impact

**Moderate.** Everything was slow with several clients, but the data was right.

- **Who:** everyone with a distributed binary for Linux.
- **When:** several clients at once.
- **Repair:** a newer binary.
- **Since:** the first musl build. There was no release yet.

## Why

They are linked with musl, so that they run on every Linux. In its `malloc`, all threads wait
for one lock. The benchmarks build with `cargo build --release`, which uses glibc here. Nothing
ever compared the two, and all tests passed, as nothing was wrong but the time.

## The rule

**Measure what you distribute, not only what you build.** Another target, profile or C library can
change the speed more than any work on the code.

## Guarded by

Nothing yet. CI tries the musl binary, but does not measure it. The server now brings its own
allocator (`cli/src/main.rs`), so the one of the C library no longer matters.

The benchmarks also built the profile `release`, and we distribute `dist`, which is 10 to 15%
faster for small statements. Since December 2026, `bench/benchbase.py` builds `dist` (`BUILD`).
