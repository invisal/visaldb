# Internals

How visaldb works inside. Read them in order: each one builds on those before it.

| | |
|---|---|
| [00 Copy-on-write B-tree](00-copy-on-write-btree.md) | Why I store everything in a copy-on-write B-tree |
| [01 Pages and rows](01-pages-and-rows.md) | Tree pages, overflow pages, and how tables, rows and keys are encoded. The same in every store |
| [02 Segments](02-segments.md) | A database in S3 or in a directory: segments, checkpoints, the local log, history and restore |

For traps that we fell into, see [lessons](../lessons/README.md).
