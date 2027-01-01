# A limit taken over from the parser before

Found in January 2027, when our own parser replaced sqlparser, by measuring the stack before
anything failed.

## What went wrong

The new parser took over the old limit: 300 expressions or queries inside of each other. With
300 levels of parentheses it needed 1.4 MB of the stack, and a thread has 2 MB unless it asks
for more. All tests passed.

## Impact

**Minor.** Found before it was committed.

- **Who:** a program that uses the library on a thread with a small stack, or deep inside its
  own calls.
- **When:** a statement with some hundred levels of parentheses, which only an attacker writes.
- **What would have happened:** the whole program ends with `stack overflow`.
- **Repair:** none needed.

## Why

The limit was right for sqlparser, for a reason that was not in our code: sqlparser uses
`stacker`, which gives the thread more stack when it runs low. So its limit only had to stop
endless input. Ours must also keep the statement inside the stack that is there.

| Build | Stack for one level | For 300 levels | For 200 levels |
|---|---|---|---|
| not optimized, first version | up to 5.5 KB | 1.66 MB | |
| not optimized, now | up to 3.6 KB | | 0.71 MB |
| optimized, now | up to 3.8 KB | | 0.77 MB |

Two things were not as expected:

- **The optimized build needs as much as the other one.** It puts the small functions of the
  grammar into one large one, and each level pays for all of its branches.
- **Most of a level was one type.** The node of an expression had 136 bytes, because a cast had
  its type inside. With the type in a box it has 48, and a level needs 40% less.

## The rule

**A limit that is taken over from other code protected that code. Measure what it protects
here.** This is [lesson 051](051-a-stack-that-only-fits-when-optimized.md) again: the limit is a
count, and the stack is in bytes.

**Measure both builds.** Which one needs more is not known before.

## Guarded by

`the_deepest_statement_needs_little_of_the_stack` in `src/sql/parser/mod.rs`. It reads the
deepest statement of each kind that the limit allows, and fails if one needs more than 1 MB.
