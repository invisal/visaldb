# GC for the copy that survives

Found in December 2026 while writing the local log of `S3Store`, before it was tested.

## What went wrong

Nothing yet, but it would have: with `"durability": "local"`, losing the disk would have left a
database in S3 with pages missing. Losing the disk is the one failure that `local` promises to
survive, with only `flush_interval` of changes lost.

## Why

GC keeps what the branches reach. With a local log there are two sets of branches: the newest,
in the log, and the older ones of the newest segment in S3. GC took only the newest.

1. A flush writes a tree to S3.
2. A change in the log replaces every page of that tree. Its new pages are only in the log.
3. GC forgets the old pages, as the newest branches no longer reach them.
4. A checkpoint leaves them out, and reclaim deletes their segment.
5. The disk is lost. The branches in S3 point to pages that are gone.

## The rule

**Keep what every copy that can come back needs, not only the newest.** Here: the roots of the
local log, of the newest segment, and of a flush that may have arrived. When a flush is in S3,
they are the same again.

## Guarded by

`gc_keeps_what_the_objects_need_if_the_disk_is_lost`, and `simulate_s3_with_random_faults`,
in which another machine takes over and reads every page. Both fail without the rule.
