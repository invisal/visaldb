# A row by its key

2026-12-28

## The problem

`SELECT ... WHERE id = $1` took 32 µs with the server, and 22 µs in PostgreSQL. It is the
statement that an app runs most.

## Why

Samples of the stacks of the server, with one client that only reads rows by key:

| Part | Share |
|---|--:|
| Sending the answer (`sendto`) | 33% |
| Planning the statement again | 27% |
| Reading the row | 11% |
| The rest: reading the request, the protocol, the transaction | 29% |

The engine alone needs 4 µs for the statement. A prepared statement is planned each time it runs,
with the values in the place of the parameters. For a row by its key the plan is always the same,
but the planner first made every way to read the table: each index with its ranges and its
estimate. Then it saw that one of them finds at most one row, and took it.

## What I did

**The planner looks for a way that finds one row before it makes the others** (`point_way` in
`src/sql/plan.rs`). If every column of the primary key, or of a unique index, has one known value,
only that way is made. It is checked like before: one range, and unique.

**The benchmarks build what we distribute.** `bench/*.py` used `cargo build --release`. The
binaries that we distribute use the profile `dist`, with link-time optimization. They are 10 to
15% faster for small statements, so the reports showed a gap that no user has. This is
[lesson 033](../lessons/033-the-binary-nobody-measured.md) once more.

## The numbers

In the engine, without the server:

| | Before | After |
|---|--:|--:|
| A row by key | 4.78 µs | 3.96 µs |
| A row by a unique index | 5.6 µs | 4.7 µs |

With the server it is 1 to 3%: the statement is a small part of the 30 µs.

## What is left

A third is the `sendto` for each answer, which PostgreSQL also has. The planning could go away
with plans that are kept for a prepared statement. A plan depends on the values today (which
ranges, which index is cheapest), so that needs plans with parameters in them, and a rule for
when a plan is too old. That is a large change, and not done.
