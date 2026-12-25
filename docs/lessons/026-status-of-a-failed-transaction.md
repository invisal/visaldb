# The status of a failed transaction

Found in December 2026, while adding `SAVEPOINT` for Django.

## What went wrong

After an error in a transaction, `ROLLBACK TO` a savepoint undid it, and the next statements
worked. But the server still told the client, in each `ReadyForQuery`, that the transaction had
failed. A client that believes this, such as psycopg, can refuse to go on, or roll back what it
should commit.

## Why

pgwire keeps the status of the transaction itself. An error sets it to "failed", and it reads the
status before it calls our handler. A response can only move it on: `TransactionStart` does not
change "failed", and `TransactionEnd` makes it "idle", which is just as wrong. So nothing that a
handler returns can say "open again".

A second trap was the command tag. PostgreSQL's tag for `ROLLBACK TO` is `ROLLBACK`, and the
server ended the transaction for every `ROLLBACK`.

## The rule

**Know who keeps a state, and change it before they read it.** `Session::may_go_back` in
`cli/src/serve.rs` runs before pgwire's `_on_query` and `_on_execute`. If the transaction has
failed but a savepoint can still undo the error, it sets the status to "open". Any statement but
`ROLLBACK` or `ROLLBACK TO` then fails again, and pgwire marks it as failed once more.

Inside the server, `ROLLBACK TO` is the command `ROLLBACK TO`, and only its tag is `ROLLBACK`.

## Tests

`a_savepoint_undoes_a_mistake_and_the_transaction_goes_on` in `cli/tests/serve.rs` uses the
nested transactions of the `postgres` crate, which are savepoints, through both protocols.
