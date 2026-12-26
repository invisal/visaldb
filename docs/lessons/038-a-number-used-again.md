# A number used again

Found in December 2026 while designing where users are stored, before any code.

## What went wrong

The list of users is one object, and each change creates the next number and deletes the one
before. Creating fails if the number is taken, so we believed that only one of two servers can win.
But the deleted number is free again:

1. Servers A and B have both read number 6.
2. A creates 7, then 8, and deletes 7.
3. B creates 7. This works, and B reports success, but everyone reads 8.

## Impact

**Serious, but nobody had it.** An admin takes someone's access away, is told that it worked, and
they still have it. It needs two servers on the same storage at once, as when one takes over.

## Why

"Create if it does not exist" only shows that nobody has the number *now*. It shows that nobody was
faster only if numbers are never deleted.

## The rule

After creating a number, list them again. If there is a higher one, ours was too late: delete it,
read the newest, and try again. The next number is always created before the old one is deleted, so
whenever a number is free again, a higher one is there to see.

`Roles::save` in `cli/src/serve/roles.rs` does this, and
`a_number_that_was_used_before_is_not_the_newest_list` checks it.
