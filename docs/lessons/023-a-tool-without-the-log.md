# A tool that opened the database without its log

Found in December 2026 by `tests/crash.rs`, the first time it ran on a directory of segments.

## What went wrong

After the server was killed, `visaldb check` looked at the database, and the server started
again. Transfers that clients had been told were saved were gone.

## Why

The server keeps a commit in its local log first, and writes the log into a segment every few
seconds. `check` opened the folder without the log. Opening writes a segment that changes
nothing, so that an older writer can no longer write, and to the store that segment is another
writer. When the server started again, it found a segment after the last one of its log, so it
had to assume that someone else had changed the database. It set the log aside as `.lost`, with
the commits that were only there.

The rule that a log is set aside when someone else wrote is right: for S3, the other writer is
another machine. The mistake was that one machine had two ways in.

## The rule

**Every program that opens a database must use the same log.** So the log is in the folder of its
database, `<name>/<id>/.log/`, and `visaldb query` and `check` open it from there. Whoever opens
the folder uploads what the log has, and the server finds that in segments.

## Guarded by

`killed_server_loses_nothing_confirmed` in `tests/crash.rs`, which runs `check` after every kill.
