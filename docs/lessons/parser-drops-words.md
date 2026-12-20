# The parser can drop words without an error

Found in December 2026 while adding `ALTER TABLE ... ADD COLUMN`.

## What went wrong

`ALTER TABLE t ADD IF NOT EXISTS c INT` added the column as if `IF NOT EXISTS` were not there.
If `c` existed, it failed, although it was asked not to. `ADD COLUMN IF NOT EXISTS` was refused
as a syntax error.

## Why

sqlparser reads `IF NOT EXISTS` after `ADD`, for partitions. If it is not a partition, it keeps
the words only in dialects that support them for columns, and SQLite's does not. So they are
read and then thrown away, and the syntax tree shows no sign of them.

## The rule

Don't trust that the syntax tree holds everything that was written. For a new statement, try
each optional part in our dialect, and check that it either works or is refused. Never let it be
quietly ignored.

## Guarded by

`take_if_not_exists` in `src/sql/parse.rs` removes the words before parsing and remembers them for
each `ADD`. `columns_can_be_added` in `src/sql/tests.rs` uses both forms, and a column called
`"if"`.
