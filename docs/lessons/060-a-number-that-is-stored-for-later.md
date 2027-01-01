# A number that is stored for later is not the number that was used

Found in January 2027 by the first tests of queue tables: three messages had the `id` 1, 1025
and 2049.

## What went wrong

A normal table finds its highest row number again from its last row. A queue is sorted by
time, and its messages go away, so it stores a number: the highest that may have been used. To
write it only for one message in 1,024, it is stored 1,023 ahead.

Each transaction began with the stored number, as those of a normal table begin with the
number of the last row. So each one began 1,023 too high, and every transaction left 1,023
numbers out.

A second mistake was in the first fix. The numbers that the program remembers for a branch
were trusted whenever there were any. A branch that is dropped and created again from another
one has the same name, and the numbers of the old one would have been used for the messages of
the new one. Normal tables never had this, as they look at the last row each time.

## Impact

**Minor.** The first was seen by the first test. The second was found by thinking about the
fix, and no code with it was run.

## Why

Both times a number that is only a hint was read as the truth:

| Number | What it says | What it was taken for |
|---|---|---|
| Stored for the queue | No message has a higher one | The last one that was used |
| Remembered by the program for a branch | Numbers that this name has given out | Numbers that this branch has given out |

## The rule

**Say for each stored number whether it is a bound or a value, and from which side.** The
number of a queue is a bound from above. What the program remembers is the value, but only as
long as it is close to the bound: within one step below it (`take_number_above` in
`src/btree/write.rs`). After a restart it is not, and the next number is the one after the
bound.

**What is remembered by name is forgotten when the name gets another meaning.** `CREATE BRANCH`
and `DROP BRANCH` forget the numbers of that name (`forget_numbers_of`).
