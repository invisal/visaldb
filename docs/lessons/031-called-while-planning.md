# A function that was called while planning

Found in December 2026, when `pg_terminate_backend(pid)` was added.

## What went wrong

`EXPLAIN SELECT pg_terminate_backend(5)` ended connection 5. So did the same `SELECT` with
`WHERE 1 = 2`, which has no rows.

## Why

`Expression::fold` replaces an expression that only has constants with its value, while the
statement is planned. That is fine as long as a function only calculates something. This was the
first one that also does something.

## The rule

**A function that does something is not folded.** Add it to the list in `Expression::fold`. A
subquery that needs no row from outside still runs while planning, also in `EXPLAIN`.

## Guarded by

`functions_stop_and_end_others` in `cli/tests/serve.rs`.
