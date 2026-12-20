# Knowing our own segment by its bytes

Found in December 2026 by the simulation in `src/store/s3/sim.rs`, after 8,750 runs.

## What went wrong

A server that another server had taken over went on committing. Two servers wrote the same
database.

## Why

When the answer to a PUT is lost, `S3Store` does not know whether its segment arrived. So the
next change sends the same bytes to the same key again. If a segment is there with the same
bytes, it must be ours; if with other bytes, someone else took over.

But two writers can make the same bytes:

1. The old server sends a segment that changes nothing (compaction that found nothing left to
   move), and its answer is lost before it arrives.
2. The new server opens, and claims the database with a segment that changes nothing either,
   at the same sequence, in the same millisecond, with the same branches.
3. The old server sends its bytes again, finds the same bytes there, and believes the segment is
   its own. Its next commit goes to the next sequence, which is free.

The same could happen to two servers that open a database at once: both would believe they have it.

## The rule

**What tells that something is ours must be something only we could write.** Equal content is not
the same writer. Every segment has `writer`, a random ID made each time the database is opened.

## Guarded by

`the_segment_of_another_writer_is_never_taken_for_ours`, which fails without `writer`, and
`simulate_s3_for_long`.
