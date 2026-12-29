# A stack that only fits when optimized

Found in December 2026 by `a_trigger_that_runs_itself_ends_with_an_error` on macOS, where it
failed in every run of the CI for days. On Linux it passed, so the failure was taken for one of
macOS.

## What went wrong

The server of the tests ended with `stack overflow` when a trigger ran itself, instead of
saying `too many triggers run inside of each other`.

## Impact

**Minor.** Only the tests. It was found before the first release.

- **Who:** a server that is built without optimization, which only the tests are.
- **When:** 32 triggers run inside of each other.
- **What happened:** the whole server ended, for all clients.
- **Repair:** none needed.
- **Since:** triggers run, on 2026-12-24.

## Why

At most 32 triggers run inside of each other, and a thread of the server had 8 MB of stack.
Nobody had measured how much 32 of them need:

| Build | Stack that 32 triggers need, on Linux |
|---|---|
| with optimization, as distributed | between 0.5 and 1 MB |
| without, as the tests of `cli` run the server | between 6 and 8 MB |

So on Linux it fitted by chance, and on macOS, where the same code needs a little more, it did
not. Without optimization, a future is built on the stack before it moves to the heap, and each
statement of a trigger is one.

## The rule

**A limit that protects the stack is a count, and the stack is in bytes: measure how many bytes
the count needs, in the build that needs the most.** A limit that holds with 10% to spare holds
by chance.

**A test that fails on one system only is not a problem of that system** until someone has
looked.

## Guarded by

The same test, on Linux and macOS. A thread of the server now has 32 MB, of which only what is
used takes memory: 4 times what the tests need, and more than 30 times what a distributed
server needs.
