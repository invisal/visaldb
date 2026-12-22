# A tool that fails without a word

Found in December 2026, while testing Prisma migrations.

## What went wrong

`prisma migrate dev` printed its header and exited with 1, without an error. We first believed
it was its shadow database, as many of them were left over, and nearly changed `DROP DATABASE`.

## Why

Prisma's schema engine, written in Rust, panicked while it read the catalog: it called
`unwrap()` on the first index column it found, and expected that column to be number 0. Our
`generate_subscripts` of `indkey` counted from 1, so that row never came. The CLI only shows a
panic with `DEBUG="prisma:*"`. The leftover databases were a result of the panic, not its cause.

## The rule

**Get the tool's own error before you guess.** For Prisma, run with `DEBUG="prisma:*"`. A panic
names a file and a line: read the source of the engine at the version that the client uses
(`@prisma/engines-version` in `node_modules`). Then fix what we return, not what it does.

Arrays of the catalog such as `int2vector` count from 0, other arrays from 1. `array_lower`
says which.

## Tests

`the_catalog_has_what_prisma_reads` in `src/sql/tests/frameworks.rs`.
