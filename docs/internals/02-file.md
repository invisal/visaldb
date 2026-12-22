# A database in one file

`src/store/file.rs` and `src/store/space.rs`. The file holds the pages of
[01](01-pages-and-rows.md) and the root of each branch. Only one process can have it open: it
is locked when it is opened.

**Read [the lessons](../lessons/README.md) before you change `file.rs`.** Some steps there
look unnecessary, and the damage only shows after a disk error or a power failure.

## Layout

All integers are little-endian. Page `n` is at byte `n * 4096`.

```text
page 0    root slot
page 1    root slot
page 2..  pages of the trees, and free pages
```

The file never gets smaller. New pages use the space of pages that GC freed.

## Root slots

Each slot holds the whole state: every branch and its root page. A change writes the
older of the two slots, so the newer one is never at risk. The slot of a change is
`sequence % 2`.

```text
magic "visaldb\0"(8) | format version(4) = 1 | page size(4) = 4096
| sequence(8) | next page ID(8)
| branch count(4) | per branch: name length(2) | name | version(8) | root page ID(8), 0 if empty
| written count(4) | written checksum(4) | per written page: page ID(8)
| zeros ... | CRC-32 of everything before(4), in the last 4 bytes
```

- **sequence** grows by one with every change to any branch. The slot with the higher one
  is newer.
- **next page ID**: no page has this ID or a higher one.
- **version** of a branch grows by one with each of its commits.
- **written** lists the pages of the commit, with one CRC-32 of their content, one page after
  another. See [Commit](#commit).
- All branches must fit into one slot. If they do not, creating another branch is an error.

## Commit

One change at a time, under a lock:

1. Check that the branch is still at the root that the transaction started from. If not,
   the commit is a conflict, and its page IDs are free again.
2. Write the new pages. Pages with consecutive IDs are written together, up to 256 at once
   (1 MB).
3. Write the slot, and wait for the disk once.

A commit of up to 128 pages lists them in its slot. Power may fail when the slot is on the
disk but some of its pages are not. Then the checksum of the listed pages does not match, and
the other slot is used. So a small commit waits for the disk only once.

A larger commit lists no pages. It waits for its pages first, and then for the slot.

A commit that fails with an I/O error is not visible. But it may still turn up if the store
is closed or crashes before the next change, as the slot may have reached the disk after all.
Its page IDs stay reserved until then. The next change builds on the last good state and
writes the same slot again, so it needs nothing that may be missing.

Creating and deleting a branch only write a slot, with no pages.

## Opening

1. A file of at most two pages, which holds nothing but parts of a new store's slots or
   zeros, is a store whose creation was interrupted. It is created again: both slots get an
   empty state with the branch `main`.
2. Otherwise, try the slots from the newest. A slot counts if its checksum matches, and its
   listed pages are there with the right checksum.
3. Write the pages and the slot that count again, and wait for the disk. The process may have
   been killed during that commit, and the slot may not be on the disk yet. After a failed
   sync, the system may have forgotten that it still has to write them.
4. Overwrite with zeros a slot that does not count. If it stayed, a later commit could write
   just what it is missing and then fail, and the old commit would come back.

If no slot counts, the store cannot be opened.

A new file's name is in its directory, so the directory is synced too before the first change.

## Free pages

Which pages are free is only in memory (`Space`), not in the file. After the store is opened,
no page counts as free until GC has run again, and it finds the same free pages.

- A transaction asks for page IDs as runs of consecutive IDs: one for each node, and one run
  for each large value (see the overflow pages in [01](01-pages-and-rows.md)). Each run is
  the first free run that is long enough, or new IDs at the end of the file.
- A commit may only write the IDs that were handed out for it.
- IDs that no commit used, after a conflict or an error, are free again.

## GC

GC frees the pages that no branch and no open snapshot can reach.

1. Take the root of every branch, and of every snapshot and transaction that is open. Those
   are pinned: GC never frees what is under them.
2. Go through the trees from there, and mark each page that is reached, with the overflow
   pages of every value. A leaf whose parent says that it has no overflow pages is not read.
3. Free every page that is not marked, except those that commits wrote while GC ran.

A file never has the history of a branch: going back in time needs a database in S3.
