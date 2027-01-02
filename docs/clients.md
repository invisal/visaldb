# Tools for PostgreSQL

The server speaks the protocol of PostgreSQL, and says it is PostgreSQL 17.6. Tools such as
DBeaver and psql find out what is in a database by asking `pg_catalog`, the tables of
PostgreSQL about itself. visaldb answers those questions from its own definitions.

## What works

- DBeaver shows schemas, tables, views, sequences, columns, keys, foreign keys, indexes,
  checks and triggers.
- psql: `\d`, `\d+` of a table, a view, an index or a sequence, `\dt`, `\di`, `\dv`, `\ds`,
  `\dn`, `\du`, `\l`, `\df`, `\dp`, and the other lists, which are empty. `\d` shows the triggers
  of a table, and `\df` their functions.

- JDBC (pgjdbc 42.7), the driver of Java programs: schemas, tables, columns, primary keys,
  indexes and foreign keys, as `DatabaseMetaData` returns them.

- Drizzle (drizzle-orm 0.45, drizzle-kit 0.31), with `pg` and with `postgres`:
  `drizzle-kit push` applies a schema, and then finds no changes. `drizzle-kit generate` and
  `migrate()` work with `migrationsSchema: "public"`, as there are no other schemas. Queries,
  joins, `RETURNING`, `onConflictDoUpdate`, transactions with savepoints and prepared
  statements work, but not the relational queries of `db.query`, which need `json_agg` and a
  `LATERAL` query for each row.

`cli/tests/clients.rs` sends the queries that these tools sent to a real PostgreSQL, in
`cli/tests/clients/*.json`, and fails for any that visaldb refuses.

## How

- The tables of `pg_catalog` are those of PostgreSQL 17, with the same columns
  (`src/sql/pg/columns.txt`). A statement that reads one reads the definitions first, and the
  rows are made from them. Tables of things that visaldb does not have, such as policies
  and rules, have no rows.
- Tables and indexes have the OID 16384 plus their ID. Views, sequences, constraints,
  triggers and functions have an OID made from their name.
- The access method of a table (`relam`, with its name in `pg_am`) says what kind it is: `heap`
  for a normal table, `timeseries` or `queue`. `relkind` is `r` for all three.
- Arrays are texts, as PostgreSQL writes them: `{1,2}`, or `1 2` for vectors like `indkey`.
  `array_to_string`, `array_length`, `array_upper`, `= ANY (...)`, `indkey[0]`, `unnest` and
  `array(SELECT ...)` read and write them like that.
- Functions such as `format_type`, `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_triggerdef`,
  `pg_get_functiondef`, `pg_get_expr`,
  `quote_ident` and `pg_size_pretty` work. Those about privileges and visibility always say
  yes, or for `has_*_privilege`, what the level of the user allows.
- `current_database()` is the name that the client connected with, and `session_user` the
  user.

## Limits

- `pg_table_size(oid)` and `pg_database_size(column)` are NULL. Sizes are found before a
  statement runs, for names in it.
- `generate_series` with bounds that are only known while the query runs, such as a column,
  reads the numbers from 0 to 1600 and refuses others. With numbers in the statement, it can
  have up to a million.
- `WITH RECURSIVE` is not supported. DBeaver reads the size of a table with it, and goes on
  without the size.
- `SELECT *` from a table of `pg_catalog` also returns `tableoid`, which PostgreSQL hides.

## Making another tool work

1. Start PostgreSQL 17 with every statement in its log, and load the tables of
   `cli/tests/clients.rs` into a database:

   ```sh
   docker run -d --name pg-capture -e POSTGRES_PASSWORD=postgres -p 5434:5432 \
       postgres:17 -c log_statement=all
   ```

2. Use the tool against it: connect, open the tables, their columns, keys and indexes.
3. Turn the log into a fixture, with the OIDs of the tables named:

   ```sh
   docker logs pg-capture > pg.log 2>&1
   python3 cli/tests/clients/capture.py pg.log cli/tests/clients/tool.json \
       16546=orders 16562=order_details 16538=customers
   ```

   (`SELECT oid, relname FROM pg_class WHERE relnamespace = 'public'::regnamespace` lists
   them.) Queries with parameters are logged differently: those need their parameters in the
   fixture by hand.
4. Add a test for the file in `cli/tests/clients.rs`, and make it pass.
