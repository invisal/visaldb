# A request that is one bit from a drop

Found in December 2026 by the nightly run of `cli/tests/attacks.rs`, after about 7 minutes.

## What went wrong

The test failed with `database "postgres" does not exist`. The server was right: the test had
dropped the database that its own honest client uses.

## Impact

**Minor.** Only a test, and our time. The server did what it was asked.

- **Who:** the nightly job `attacks`. The short test with fixed seeds never met it.
- **When:** a request to the admin pages with the method `DELETE`, whose path was damaged.
- **What happened:** the next check of the honest client could not connect.
- **Repair:** none needed.
- **Since:** the test sends requests to the admin pages.

## Why

The test sends `/api/databases/postgres/query` with a random method, and damages some requests.
Two requests are close:

| Request | What it does |
|---|---|
| `DELETE /api/databases/postgres/query` | nothing: no such route |
| `DELETE /api/databases/postgres?query` | drops the database |

`/` is `0x2f` and `?` is `0x3f`: one bit. The server of the test has no users, so everyone is
an admin, and the pages may drop a database that no session uses.

The test knew that an attack can drop the table `t`, and kept `health` out of the words of the
SQL. Nobody had asked the same of the pages.

The seed was printed only at the end of the long test, so the failure could not be repeated.

## The rule

**A test that sends random requests keeps what it checks out of their reach.** List what a
client may do with full rights, through every door, and name none of it in what is sent.

**Print the seed before the work**, not after it.

## Guarded by

The requests to the pages name the database `pages`, which the test creates for them. The
honest client uses `postgres`, which no request names. The long test prints its first seed
when it starts.
