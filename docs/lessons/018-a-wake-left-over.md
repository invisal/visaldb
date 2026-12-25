# A wake that was left over

Found in December 2026, when the takeover test of the server failed in about four of ten runs
against a real S3, after the thread that looks after a database in S3 began to wait with
`thread::park_timeout`, so that DROP DATABASE could wake it.

## What went wrong

The thread is meant to wait a second between its rounds: upload the local log if it is due,
ask whether another server has the database, and from time to time delete old segments. It
often did not wait at all, and asked S3 again at once. Nothing failed by itself: S3 was only
asked far more often than needed, which costs money. The test noticed because the busy
threads changed the timing of the server.

## Why

`block_on` in the command line program also parks its thread, and its waker unparks it. A
wake that comes after the future has finished leaves a token behind, and the next
`park_timeout` returns at once instead of waiting. So any thread that runs `block_on` cannot
also use parking to wait for something else.

## The rule

**Parking is shared by everything on the thread.** Wait for something of your own with
something of your own: here a channel, whose sender DROP DATABASE drops. `recv_timeout`
returns early only for that.

## Guarded by

`a_server_whose_databases_were_taken_stops_serving_them`, which runs only with a bucket. It
failed in about four of ten runs with `park_timeout`, and in none of fifteen with the channel.
