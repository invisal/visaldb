# Internals

How visaldb works inside. Read them in order: each one builds on those before it.

| | |
|---|---|
| [01 Copy-on-write B-tree](01-copy-on-write-btree.md) | Why I store everything in a copy-on-write B-tree, and what that costs |
| [02 Pages and rows](02-pages-and-rows.md) | What is in a page, and how tables, rows and keys become bytes. The same in every store |
| [03 Segments](03-segments.md) | How pages get to S3 or a directory: segments, checkpoints, the local log, compaction, history and restore |
| [04 The catalog](04-catalog.md) | How definitions are stored, what older and newer versions do with them, and how to add triggers, materialized views and the like |
| [05 Time series tables](05-timeseries.md) | A table for rows that only arrive: its syntax, how recent rows become blocks of columns, what makes reading fast, and what is not done |
| [06 Full-text search](06-full-text-search.md) | Finding rows by their words: how a text becomes terms, what the index stores and why, how a query uses it, what was measured, and what is not done and worth a look later |
| [07 Queue tables](07-queue.md) | A table for messages that workers take: its syntax, why two workers do not conflict, what is stored, what was measured against a normal table and PostgreSQL, and what is not done |

For traps that I fell into, see [lessons](../lessons/README.md).
For what made it faster, and what is still slow, see [optimizations](../optimizations/README.md).
To test all of this with random workloads, see [the guide to the simulation](../guide/simulation.md).
