# A default that old rows kept reading

Found in December 2026, when `ADD COLUMN ... DEFAULT now()` was to work for a table with rows.

## What went wrong

After `ALTER TABLE t ADD COLUMN b INT DEFAULT 5`, the rows that were there had 5. After
`ALTER TABLE t ALTER COLUMN b SET DEFAULT 7`, the same rows had 7, and after `DROP DEFAULT`
they had NULL. In PostgreSQL they keep 5.

## Impact

**Major, if it had been released.** It was found before the first release.

- **Who:** a table that got a column with a default while it had rows.
- **When:** the default of that column was changed or dropped later.
- **What happened:** rows that were never written again changed their value. An index on the
  column still had the old value, so a query got other rows with the index than without.
- **Repair:** none needed, no database of a user had it.
- **Since:** `ALTER COLUMN ... SET DEFAULT`.

## Why

`ADD COLUMN` does not write the rows again. A row from before the column is shorter, and what
it has for the column was read from the default of the column, at each read. So one field had
two meanings:

| Meaning | Changes with `SET DEFAULT` |
|---|---|
| What a new row gets | yes, that is what it is for |
| What a row from before the column has | never |

For the same reason `DEFAULT now()` could not be added to a table with rows: there was no
place for the time of the statement.

## What we did

A column has `missing`, field 7 of its definition: what rows from before the column have.
`ADD COLUMN` sets it once, to the default of that moment, and for `now()` to the time of the
statement. Nothing changes it later. A random UUID is another for each row, so all rows are
written again.

`a_new_default_does_not_change_the_rows_from_before_the_column` in `src/sql/tests/alter.rs`
tests it, also with an index.

## What to remember

- A value that is read from a definition, and not from the row, changes when the definition
  changes. Ask of each such field who else reads it.
- When something is refused because there is no place to store it, look at what is done
  instead in the cases that are allowed. Here the allowed case was wrong too.
