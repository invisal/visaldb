# Internals

How visaldb works inside. Read them in order: each one builds on those before it.

| | |
|---|---|
| [01 Pages and rows](01-pages-and-rows.md) | Tree pages, overflow pages, and how tables, rows and keys are encoded. The same in every store |
| [02 File](02-file.md) | A database in one file: root slots, commits, opening after a crash, free pages, GC |
| [03 S3](03-s3.md) | A database in S3: segments, checkpoints, history and restore |

For traps that we fell into, see [lessons](../lessons/README.md).
