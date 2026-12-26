# A crash while a file is created

Found in December 2026 by reading the code, and confirmed by the simulation.

> The store of one file (`src/store/file.rs`) was removed in December 2026, with the tests named
> below. The rule still holds for every store.

## What went wrong

If the power failed while a new file was created, we refused to open it later: "no valid root
slot". It had no data, but someone had to delete it by hand.

## Why

We only looked at whether the file was empty. A file can also be half written: too short, or with
sectors of zeros.

The name of a file is saved separately, by syncing its directory. If the program was killed before
that, the next one found a complete file and did not sync the directory. A power failure could then
lose the whole file, with everything that was committed in the meantime.

## The rule

**Every step can be the last one.** Whoever opens a file has to finish what another process began.

- A file counts as unfinished only if each sector is either zeros or exactly what we write first. Then
  it cannot have data. Everything else is an error and stays untouched, as it may be a damaged
  database or not ours.
- As long as the store has no changes, opening it syncs the directory.

## Guarded by

`simulate_random_faults`, `simulate_each_operation_failing`, `interrupted_creation_starts_again` and
`other_files_are_left_alone`.

**Not tested:** syncing the directory. The simulated disk only has the content of one file. LazyFS
would not help: it only loses the content of files that was not synced, and passes `create`, `link`
and `rename` to the real disk at once, so names always survive. It needs a tool below the file
system, such as `dm-log-writes` of Linux.
