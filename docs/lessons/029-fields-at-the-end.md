# A new field at the end is not safe for older versions

Found in December 2026, before the first release, while writing down how the catalog is stored.

## What went wrong

A comment in `table.rs` said that more fields can be added at the end of a definition later. We
tried it: a table with one field more than the program knew worked without an error. `INSERT`
wrote rows as if the field were not there, and `ALTER TABLE ... ADD COLUMN` then stored the
definition without it. If the field had been a trigger, its rows would have been written without
it, and then the trigger itself would have been gone, also for the newer version.

## Why

A decoder that knows fields by their position asks for those it knows. A missing field was
thought about, as that is how a new version reads an old definition. The other direction was
not: nothing looked at how many fields there were. And changing a definition means decoding it
and encoding it again, so what the decoder does not see is lost.

## The rule

Reading an old format and being read by an old program are two questions. Ask both for every
change of what is stored. A program that finds something that it does not know must refuse it,
or keep it when it writes. It must be able to tell which one from the data alone, as it is too
old to know better.

So each field has a number now. One that is not known is refused below 1000, and kept from 1000
on. See [The catalog](../internals/04-catalog.md#definitions).

## Guarded by

`features_of_newer_versions_are_refused_or_kept` puts an unknown field into each kind of
definition, and `changes_of_a_table_keep_what_newer_versions_stored` runs the changes of
`ALTER TABLE` on a table that has some. Both are in `src/relational/table/tests.rs`.
