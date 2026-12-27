# A delete is also a read

Found in December 2026 while writing the seal of a time series, before it ran once. I read
`src/btree/track.rs` to see what a seal would be remembered as having read.

## What would have gone wrong

A seal reads the oldest 128,000 rows of a table, writes them into blocks, and deletes them. It
reads only up to a last row, so that rows which come meanwhile are outside of what it read, and
are no conflict. [The page on time series](../internals/05-timeseries.md#a-seal) says so, and I had written the scan that way.

Then the seal deletes its 128,000 keys with `delete`. And `delete` remembers each key as read,
because it returns whether the key was there. A transaction remembers 10,000 keys and ranges for
one ID (`MAX_READS`). After that it gives up and counts **the whole ID** as read.

So after 10,000 deletes the seal had "read" the whole table, also the end where new rows go. Every
insert that committed during a seal would have given it a conflict. On a table that gets rows all
the time, no seal would ever have been saved, and the table would have stayed a slow normal one.

## Impact

**None: it was found before the code ran.** It would have been **serious for speed and silent**:
no error and no wrong result, only a table that never gets small. A test with a seal of 600 rows
passes with the mistake. It needs more than 10,000.

## Why

`delete` and `insert` each read their key, for a good reason: what they return depends on what
was there. A few of them cost nothing. Many of them in one transaction fill the list, and then
the careful range of a scan before is worth nothing. The limit is per ID, and it is far away from
the code that deletes.

## The rule

A transaction that deletes many keys which **it has scanned itself** uses `delete_scanned` in
`src/btree/write.rs`. The scan already counts as having read them, so nothing more is remembered.
It is only right for such keys. For any other key it would hide a conflict, and its comment says
so.

When one transaction does more than 10,000 of anything to one ID, ask what it is remembered as
having read at the end, and test it with that many.
`a_large_seal_is_no_conflict_with_rows_that_are_added` seals 25,000 rows while a row is added.
