# A sync that also saves the size

Found in December 2026, when the store of one file was replaced by segments in a directory.

## What went wrong

A commit to a database in a directory was half as fast as before: 1,900 commits a second instead
of 4,000. Each commit is one record in the local log and one `fdatasync`, as before.

## Why

Each record made the log file longer. `fdatasync` must then also save the new size of the file, and
on ext4 that is a write to the journal, which waits for the disk a second time. The store of one
file mostly overwrote pages that the file had already, so its sync saved only data.

`fallocate` does not help: the space it reserves is marked as unwritten, and writing to it changes
that mark, which is metadata again.

## The rule

**A file that is synced on every write should not grow on every write.** The log writes zeros
ahead of its records and syncs them once, and records overwrite them: 64 KB in a new file, then
twice as much each time, up to 4 MB. Not 4 MB at once: every flush begins a new file, so a database
that changes once every few seconds would write 4 MB of zeros each time, and a server with many of
them tens of MB a second. A record has at least
one byte, so a length of zero is where the records end. That the CRC of nothing is zero too must
not make the zeros a record.

Filling with zeros looks like wasted writes. It must not be removed: commits get twice as slow, and
no test fails.

## Guarded by

`bench`, which shows the commits per second (about 4,300 on NVMe), and
`a_record_that_a_crash_cut_off_is_dropped`, which reads a log with zeros after its records.
