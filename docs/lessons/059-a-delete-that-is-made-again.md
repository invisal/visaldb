# A delete that is made again does not say whether it deleted

Found in January 2027 while designing `TAKE` for queue tables, by reading how a commit is saved.
No code had it.

## What would have gone wrong

`TAKE` moves a message: it deletes the key `(visible_at, id)` and writes the key with the end
of the lease. The first design read the start of the queue without counting it as read, so that
two `TAKE` at the same time are no conflict, and counted nothing else as read either.

| | Transaction A | Transaction B, began before A committed |
|---|---|---|
| 1 | Takes message 7: deletes `(10:00, 7)`, writes `(10:30, 7)` | |
| 2 | Commits | |
| 3 | | Still sees `(10:00, 7)`. Takes it: deletes `(10:00, 7)`, writes `(10:31, 7)` |
| 4 | | Commits. Nothing that it read has changed, so there is no conflict |

After step 4 the queue has message 7 twice, at 10:30 and at 10:31. Two workers hold it, each
with a receipt that works, and the message is done twice or deleted once and done again.

## Impact

**Serious, and nobody had it.** It was found before the first line of `TAKE` was written.

## Why

A transaction that commits after others is not run again. Its changes are made again, key by
key, on the newest version (`rebase` and `apply` in `src/btree/write.rs`). A delete of a key
that is gone does nothing there, and does not fail. What makes this safe everywhere else is
that a delete counts as reading its key, so a change of the key by someone else is a conflict.

So the read is what protects a write. A design that takes reads away to avoid conflicts has to
say for each write what protects it now.

## The rule

**A write that depends on what was there needs a read that counts.** `TAKE` does not count the
start of the queue as read, but it counts the key of each message that it takes
(`take` in `src/relational/queue.rs` calls `rows::update`, which deletes with a read). The test
`a_message_that_two_took_is_a_conflict_for_the_second` takes one message in two transactions
and expects the conflict.

What keeps that conflict rare is apart from what makes it right: the messages that open
transactions hold (`src/held.rs`), and the keys that commits changed since a transaction began.
Both are hints. Without them every message is still taken once.
