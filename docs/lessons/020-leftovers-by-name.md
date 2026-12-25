# Leftovers known by their name

Found in December 2026 in a review of how the server creates databases in S3, before it caused
harm.

## What went wrong

`CREATE DATABASE` first deleted everything under `<name>/`, as what a failed drop of an older
database with that name may have left. Then it created the marker, and took an existing one
for its own from an earlier try. A server that did not know the database, because another
server created it after it started, deleted the live database and made a new one. Two servers
that started on an empty bucket at the same time could do the same to `postgres`.

## Why

Whether an object is left over was decided by its name, and the name says nothing about
whether a database is still using it. Nothing told the deleting server that someone else's
database was there: the marker check came after the delete, and its answer was ignored.

## The rule

**Delete only what you can prove is not in use, and the proof must come first.** Each
database now has a folder with a random ID from its marker. Only the server whose
`If-None-Match` created the marker deletes, and only outside its own folder, where nobody
writes any more. A drop deletes only its own folder.

## Guarded by

`a_database_that_another_server_created_is_never_deleted`, which runs only with a bucket. It
fails when `CREATE DATABASE` ignores an existing marker and deletes everything under the name.
