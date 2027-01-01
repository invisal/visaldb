# A wait for someone who left

Found in January 2027 by the first test of `TAKE ... WAIT` with a client that closes its
connection while it waits.

## What went wrong

A client sent `TAKE 1 FROM jobs WAIT 60 SECONDS` and closed its connection. The server went on
waiting. When another client added a message, the statement of the one that was gone took it.
The answer went nowhere, and the message was hidden for its lease, with one attempt used.

## Impact

**Moderate, and nobody had it.** Found before `WAIT` was in any commit.

- **Who:** every queue whose workers wait and sometimes crash or are restarted, so every one.
- **What:** each worker that left takes one message, which is late by the lease: 30 seconds
  if nothing else is said, up to 30 days. With `RETRY`, it is one attempt closer to dead.
- **Repair:** none needed. No message is lost.

## Why

While a statement runs, the server does not read the connection, so it does not see that it was
closed. That was true before, and harmless: a statement ended in milliseconds, or did work that
someone had asked for. A statement that waits for up to an hour and then changes something is
new, and the old habit did not fit it.

The unit tests could not find it: they run the statement in the library, where there is no
connection to close.

## The rule

**A statement that waits must know when nobody waits for it anymore.** The server looks at the
connection while a `TAKE ... WAIT` runs, and stops the statement when it is closed
(`run_while_connected` in `cli/src/serve/clients.rs`). It asks the statement to stop and does
not drop it, as a commit that has begun must end.

**Test what is new with the client that behaves worst**: one that leaves in the middle. The
test is `a_client_that_stops_waiting_takes_nothing` in `cli/tests/serve.rs`.
