# Two looks at a moving end

Found in December 2026 while making opening faster, by reading the code.

## What went wrong

Opening a healthy database in S3 could fail with "a segment is missing, although later ones
exist". This needed another server that was still writing, as in a takeover.

## Why

Opening read segments until one did not exist, and then listed the segments after the last one
it had found. If there were any, it took the one that did not exist for a missing one.

1. The new server reads segment 41, which does not exist yet.
2. The old server commits segment 41.
3. The new server lists the segments after 40, and finds 41.

## The rule

**Two requests see two different times.** A difference between them is only an error if no
other writer can explain it. Ask in the order in which a change in between does no harm: now
opening lists first, where a gap is a real one because segments are created in order, and then
reads until the end.

## Guarded by

`a_segment_that_arrives_during_opening_is_read`, which fails with the old order, and
`a_missing_segment_is_noticed`.
