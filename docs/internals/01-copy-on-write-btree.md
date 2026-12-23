# Copy-on-write B-tree

Building a database is all about choosing trade-offs, and one of the first is how to arrange the
data in storage. I tried several data structures, and a copy-on-write B-tree struck the right
balance for my needs.

![A commit that changes row 35 writes a new leaf, a new parent and a new root. They point to the old pages for everything else.](images/cow-btree.svg)

Instead of changing a page in place, a copy-on-write B-tree makes a new copy of the leaf and of
the whole path up to the root. Everything else is shared with the old tree, which stays intact.
This has some interesting properties that visaldb builds on:

- **Branching**: a new branch is another name for an existing root. No page is copied, and the
  two branches share pages until one of them changes.
- **Point-in-time recovery**: an old root is an old version of the database. Going back in time
  means using that root again, as long as its pages are kept.
- **Sync to object storage**: S3 has no way to change part of an object, and visaldb never needs
  to. A commit only adds pages, and a page that was uploaded never changes.
- **Crash safety**: if visaldb crashes in the middle of a commit, the old root and all its pages
  are still there.
- **Reads that don't wait for writes**: a reader keeps the root that it started with, so a writer
  cannot change a page under it.

It is also simple to reason about, with fewer edge cases. For a database, that is a big plus:
simple means fewer mistakes, and the data can be someone's whole business.

## Trade-offs

None of this is free. Never changing a page means writing more, and cleaning up afterwards. These
are the main problems, and what visaldb does about them:

### Small changes write a lot

Changing one row, however small, writes every page from the leaf to the root.

**Mitigation:** commits at the same time are saved together, and uploaded in batches. A small
commit on its own still writes the whole path.

### Old pages take up space

Every commit creates several new pages and leaves the old ones behind. This is not entirely
unique to visaldb, but copying whole pages makes the price heavier, in both storage and
maintenance. For example:

- PostgreSQL keeps old versions of rows, not of whole pages, until `VACUUM` removes them.
- SQLite changes pages in place and uses free space again, but by default its file does not
  shrink until you run `VACUUM`.
- LSM trees, such as RocksDB, keep several versions of a key until compaction merges them, which
  writes the same data again.

**Mitigation:** garbage collection and compaction clean up the unused pages, and keep only what a
branch, a reader or the history still needs.

### One commit at a time

Every commit changes the root of its branch, so commits to a branch have to take turns.

**Mitigation:** most transactions run side by side, and only wait for each other to commit.

### Full scans are slower

Many B-trees link each leaf to its neighbor, so a scan can go through the whole table without
going back to the parents. Here, a new copy of one leaf would need a new copy of the leaf that
links to it, and so on through the whole tree. Changed pages also go to a new place, so
neighboring leaves end up far apart in storage.

**Mitigation:** only caches for now.

## Next

[Pages and rows](02-pages-and-rows.md) shows what is inside these pages, and
[Segments](03-segments.md) how they get to object storage.
