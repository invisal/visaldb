# A test that did almost nothing

## What went wrong

The first version of the SQL simulation passed with 1,000 seeds, and looked convincing. But:

- Only about one in ten commits was saved together with others, so group commit was hardly tested.
- Garbage was almost never collected, because each run was too short.
- No update changed an indexed column, so indexes could not become wrong.
- If one client waited forever, nobody noticed, because the others continued.

## The rule

**Count what a random test really does, and let it fail if that is too little.** `simulate_sql` checks
how many commits, conflicts and disk errors there were, and that enough were saved together.

**Break the code on purpose** in each area that the test should cover. Four of nine mistakes were not
noticed at first, and that is how we found most of the gaps above.

## Tests that depend on timing

`cli/tests/crash.rs` kills the real server at random moments. When group commit told others "saved"
before the disk had it, the 3-second test noticed it only in 4 of 10 runs, because the bad moment is
short. The simulation noticed it every time.

So such a test is not enough for a mistake in a short moment: it needs a simulation, or a long run.
Also make sure a failed test stops everything it started: a server left running once made the next
command wait forever.

## Still not covered

- Several threads at the same moment. The simulation runs in one thread.
- What the simulated disk cannot do, such as damaging data that was saved long ago.
