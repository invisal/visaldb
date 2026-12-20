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

## Still not covered

- Several threads at the same moment. The simulation runs in one thread.
- What the simulated disk cannot do, such as damaging data that was saved long ago.
