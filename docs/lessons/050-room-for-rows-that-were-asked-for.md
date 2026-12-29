# Room for as many rows as a client asks for

Found in December 2026 by `cli/tests/attacks.rs`, the first test that sends the server what no
honest client sends. It was found in its first long run, after about 300,000 clients.

## What went wrong

A client could make its thread in the server panic, with two messages. With another number, the
server asked the system for about 80 GB of memory.

## Impact

**Moderate.** No data was wrong or lost.

- **Who:** every server, from any client that has logged in. A server without users in its
  config lets everyone in who can reach its port.
- **When:** an Execute message that asks for at most `-1` rows, after one that left the portal
  with rows. Or one that asks for at most 2,147,483,647 rows.
- **What happened:** with `-1`, the thread of that client panicked, and only its connection
  ended. With the large number, the memory was only reserved and never used, so nothing happened
  on our machine. Where the system refuses such a request, the whole server ends.
- **Repair:** none needed.
- **Since:** the server has the extended protocol.

## Why

The Execute message says how many rows the client wants at most, as a number of 32 bits with a
sign. Zero is no limit. pgwire, the library that reads the protocol for us, makes room for that
many rows before it has any:

```rust
let mut rows = Vec::with_capacity(if max_rows == 0 { 256 } else { max_rows });
```

A negative number becomes a very large one without a sign, which is more than a list can have,
so Rust panics. PostgreSQL takes a negative number as no limit.

We had read our own code for such lengths, and not that of the library.

## The rule

**A number from a client is not a size until it has a limit**, also where a library reads it
for us. A library for a protocol is written for clients that follow it.

**Send what no client sends.** No reading of the code found this, and an honest client never
would.

## Guarded by

`a_client_cannot_ask_for_more_rows_than_there_is_memory`, and
`nothing_that_a_client_sends_harms_the_server`, which found it. The server now gives at most
100,000 rows for one Execute message. A client that asks for more is told that the portal has
more, and asks again.
