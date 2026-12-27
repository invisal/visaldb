# A record has no size of its own

Found in December 2026 while writing the prefix of a node, by reading the code that splits a
node before any test ran.

## What went wrong

A node now stores what all its keys start with once, and a record has only the rest of its key.
The code that splits a full node was from before that. It added up the sizes of the records,
cut at half the bytes, and said in a comment why both halves fit: the records fitted before one
was added, and one record is at most a quarter of a page.

That is no longer true. Take a leaf of 400 keys that all start with the same 20 bytes. A record
is 10 bytes, and the page is full. A new key comes that is smaller than all of them and starts
with other bytes. No prefix is left. The half with the new key has 200 records that are now 30
bytes each, which is 6,000 bytes for a page of 4,084.

Merging two small nodes had the same fault the other way round: the sum of two sizes said
nothing about the node with all the records, which can be larger or smaller than the sum.

## Impact

**None: found before the code ran.** It would have been **serious but loud**: the split
asserted that each part fits, so the server would have stopped on such an insert, and again on
every try of the same insert. No data would have been wrong. It needs a full page with a long
prefix and a new key at its edge that shares less, which a full-text index has at every page
where one term ends and the next begins.

## Why

With a prefix, what a record takes depends on the other records in the same node. A size that
is added up record by record is the size in one certain node, and it is silently used for
another.

## The rule

- **Build it to know that it fits.** A split builds both parts and takes the first place where
  both fit. A merge builds the node and gives up if a record does not go in.
- **Say why a place always exists.** If the new key is between two old ones, it starts with the
  old prefix, and the old sizes hold. If it is the first or the last, it can be alone in its
  part, and the other part is the old node.
- **A sum of sizes is only a first guess, or a limit.** The split still uses one to choose
  where to try first. The merge uses the least that the records can take to give up early,
  which is safe because no node with all of them takes less.
- **Tests need keys that share their start.** Random keys share nothing, and every test from
  before passed with them. The tests of the node now also use keys made from a few parts.
