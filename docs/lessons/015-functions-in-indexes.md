# A function in an index can never change

## What went wrong

Nothing yet. We noticed it when indexes got expressions such as `lower(name)`.

## Why

The result of the expression is in the key of the entry. When a row changes or goes away, we
calculate it again to find the old entry. If the function now returns something else for the
same row, we look in the wrong place: the old entry stays, and a search finds a row that is not
there, or misses one that is.

This can happen without a change of ours. `lower` and `upper` use the tables of the Rust standard
library, and a new version of Rust can know more letters. The same is true for how a number or a
time becomes a text.

## The rule

- Do not change what a function returns for a value that it already accepted, also not to fix a
  small difference to PostgreSQL. If it has to change, indexes with it must be built again.
- After an update of Rust, look at whether its Unicode version changed.
- `visaldb check` finds such entries. Dropping and creating the index repairs it.

## Guarded by

`check_integrity` calculates each entry again. No test can know a future version of Rust.
