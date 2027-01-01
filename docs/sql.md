# SQL

visaldb reads the SQL of PostgreSQL. It does not know every part of it. A statement with a
part that it does not know is an error that starts with `not supported:`, and never runs
without that part. The parser (`src/sql/parse.rs`) takes out each part that it knows, and
refuses the statement if anything is left.

This page lists what works. When a result differs from PostgreSQL, that is a bug, unless
this page says otherwise.

## Functions

### Aggregates

| Function | Notes |
|---|---|
| `count(*)`, `count(x)` | `count(DISTINCT x)` too |
| `sum(x)` | |
| `avg(x)` | |
| `min(x)`, `max(x)` | |
| `string_agg(x, ', ')` | The separator must be a text in quotes |
| `array_agg(x)` | An array as a text, such as `{1,NULL,3}` |

Each takes one argument, and `DISTINCT` works with all of them. `ORDER BY` inside the
parentheses, as in `string_agg(name, ', ' ORDER BY name DESC)`, sorts what the aggregate
gets. `FILTER` and `WITHIN GROUP` are not supported.

`row_number() OVER ([PARTITION BY a, ...] [ORDER BY b, ...])` is the only window function. It
must be a whole column of `SELECT`, not a part of a calculation, and there can be no `DISTINCT`
next to it. To use the number in a condition, put the query in FROM:
`SELECT * FROM (SELECT ..., row_number() OVER (...) AS n FROM t) AS t WHERE n = 1`.

A query with `GROUP BY` can use any column of a table whose whole primary key is in
`GROUP BY`, as in PostgreSQL.

### Text

Positions and lengths count characters, not bytes.

| Function | Notes |
|---|---|
| `a \|\| b` | Also joins blobs. NULL if one is NULL. As in PostgreSQL, after `+` and `*` but before `=`: `'ab' = 'a' \|\| 'b'` is true |
| `concat(a, b, ...)` | Leaves out those that are NULL |
| `concat_ws(separator, a, b, ...)` | |
| `lower(t)`, `upper(t)` | |
| `length(t)`, `char_length(t)`, `character_length(t)` | Also for blobs, in bytes |
| `octet_length(t)` | Bytes |
| `substr(t, start [, count])`, `substring(t, start [, count])` | Also `substring(t FROM start FOR count)` |
| `btrim(t [, characters])`, `ltrim`, `rtrim` | Also `trim([LEADING \| TRAILING \| BOTH] [characters] FROM t)` |
| `replace(t, from, to)` | |
| `left(t, n)`, `right(t, n)` | |
| `strpos(t, wanted)` | Also `position(wanted IN t)`. 0 if it is not there |
| `starts_with(t, start)` | |
| `split_part(t, separator, n)` | The part with the number `n`, from 1. A negative `n` counts from the end. Empty if there is no such part |
| `lpad(t, n [, fill])`, `rpad(t, n [, fill])` | The text with `n` characters, filled with spaces or with `fill`. A longer text loses its end |
| `repeat(t, n)` | |
| `reverse(t)` | |
| `initcap(t)` | Each word with a capital first, and small letters after it |
| `md5(t)` | 32 hexadecimal digits |

A text that a function makes can have at most 256 MB.

### Numbers

| Function | Notes |
|---|---|
| `+`, `-`, `*`, `/`, `%` | Integers divide as integers. Too large a result is an error, and so is dividing by 0 |
| `abs(x)` | |
| `mod(a, b)` | The same as `a % b` |
| `round(x)`, `trunc(x)`, `floor(x)`, `ceil(x)`, `ceiling(x)` | Of a decimal, a decimal. Of a real or an integer, a real. `round` takes a half away from zero for a decimal, and to the even number for a real, as PostgreSQL does. A number in the statement, such as `2.5`, is a decimal |
| `round(x, n)`, `trunc(x, n)` | With `n` digits after the point, as a decimal. A negative `n` rounds to tens, hundreds and so on |
| `power(a, b)`, `pow(a, b)`, `sqrt(x)` | Always a real |
| `greatest(a, b, ...)`, `least(a, b, ...)` | Of any type that can be compared. Those that are NULL are left out |
| `random()` | A real from 0 up to 1. Not in an index |

### Conditions and NULL

| Function | Notes |
|---|---|
| `coalesce(a, b, ...)` | |
| `nullif(a, b)` | |
| `CASE WHEN ... THEN ... ELSE ... END` | Also `CASE x WHEN ...` |

### Time

| Function | Notes |
|---|---|
| `now()`, `current_timestamp` | `TIMESTAMPTZ` |
| `localtimestamp` | `TIMESTAMP`. The local time is UTC |
| `current_date` | `DATE` |

They cannot have an argument, such as `current_timestamp(3)`.

| | Notes |
|---|---|
| `time + interval '1 day'`, `time - interval '90 minutes'` | Months are added first, then days, then the rest. A day that the new month does not have becomes its last day |
| `date_trunc('hour', time)` | The start of the unit: `microseconds`, `milliseconds`, `second`, `minute`, `hour`, `day`, `week`, `month`, `quarter` or `year`. Weeks begin on Monday |
| `time_bucket('15 minutes', time)` | The start of the bucket, as in TimescaleDB. Buckets of days and less are counted from Monday 2000-01-03, so those of a week begin on Monday. Those of months are counted from January 2000 |

| | Notes |
|---|---|
| `extract(part FROM time)` | A decimal. The parts: `year`, `quarter`, `month`, `week`, `isoyear`, `day`, `doy`, `dow` (0 is Sunday), `isodow` (7 is Sunday), `hour`, `minute`, `second`, `milliseconds`, `microseconds` and `epoch`. Weeks are those of ISO 8601 |
| `date_part('part', time)` | The same as a real. The part must be written in the statement |
| `to_char(time, pattern)` | The time as a text, with the patterns of PostgreSQL: the year (`YYYY`, `YYY`, `YY`, `Y`, `Y,YYY`, `CC`), that of ISO weeks (`IYYY`, `IYY`, `IY`, `I`, `IW`), `Q`, the month (`MM`, `Month`, `Mon`, `RM`), the week (`WW`, `W`), the day (`DD`, `DDD`, `D`, `Day`, `Dy`, `J`), the hour (`HH24`, `HH12`, `HH`, `AM`, `PM`, `A.M.`, `P.M.`), `MI`, the second (`SS`, `SSSS`, `MS`, `US`, `FF1` to `FF6`) and the zone, which is always UTC (`TZ`, `OF`, `TZH`, `TZM`). A pattern is in capitals or in small letters. A name is written as its pattern is: `MONTH`, `Month` or `month`. `FM` before a pattern leaves out zeros and spaces, `th` after a number adds `st`, `nd`, `rd` or `th`, and a text in double quotes stays as it is |
| `to_timestamp(seconds)` | The `TIMESTAMPTZ` that is so many seconds after the start of 1970 |

- The time is a `TIMESTAMP`, a `TIMESTAMPTZ` or a `DATE`. The result of a `DATE` is a
  `TIMESTAMP`, and the others keep their type. All times are UTC, so a day has 24 hours.
- An interval is written as `interval '1 day'`, `interval '1' day` or `'1 day'::interval`, with
  texts such as `1 hour 30 minutes`, `1.5 hours`, `-1 week`, `3 months`, `01:30:00` or
  `1 day ago`. Only whole months and years.
- **There is no type for an interval.** It must be written in the statement, and only where it is
  added to a time, taken from one, or the width of `time_bucket`. So not: a column, a parameter,
  `time - time`, `interval * 2`, or an interval as a result.
- The width of `time_bucket` is more than nothing, and either months or days and less.
- A time with an interval is known before a row is read, so
  `WHERE time > now() - interval '1 day'` reads only the keys from there on.
- A result that is not in the years 1 to 9999 is an error.

### UUID

| Function | Notes |
|---|---|
| `gen_random_uuid()` | Version 4 |
| `uuid_generate_v4()` | The same. It is from the extension uuid-ossp, which does not have to be created |

### JSON

| Operator | Notes |
|---|---|
| `j -> 'name'`, `j -> 0` | A member of an object, or an element of an array, as JSON |
| `j ->> 'name'`, `j ->> 0` | The same as a text. JSON `null` becomes NULL |

### Arrays

Arrays are only for the catalog, and for lists of values. A column cannot be an array. An
array is a text, as PostgreSQL writes it: `{1,2}`.

| Function | Notes |
|---|---|
| `x = ANY (ARRAY[1, 2])`, `x <> ALL (ARRAY[...])` | The same as `IN` and `NOT IN` |
| `t LIKE ANY (ARRAY[...])`, `LIKE ALL`, `ILIKE ANY`, `ILIKE ALL` | |
| `x = ANY (column)`, `x = ANY ($1)`, `x = ANY ($1::bigint[])` | For an array in a table of the catalog, or a parameter with an array, such as `{a,b}` or an array that a client sends. An array in a parameter is looked up like a list of `IN`, so with an index if there is one |
| `array_to_string(a, separator)`, `array_length(a, 1)`, `array_lower(a, 1)`, `array_upper(a, 1)` | |
| `a[i]`, `t.a[i]`, `(expression)[i]` | |
| `array(SELECT ...)` | |
| `information_schema._pg_expandarray(a)` | Only for arrays of numbers in the select list, and with `(...).x` and `(...).n`. JDBC reads indexes with it |
| `unnest(a)`, `generate_subscripts(a, 1)` | In FROM, or in the select list |

The server reads an array parameter, such as one that Django or Prisma sends, as that text.
`$1::integer[]` is then an array of numbers: `unnest($1::integer[])` gives integers.

### Full-text search

As in PostgreSQL, for words. See [how it works, and what is different](internals/06-full-text-search.md).

| Function | Notes |
|---|---|
| `to_tsvector([config,] text)` | The terms of a text with their positions: `'cat':3 'fat':2` |
| `to_tsquery([config,] text)` | A query with `&`, `\|`, `!`, `<->`, `<N>`, `:*` and parentheses |
| `plainto_tsquery([config,] text)` | All words of the text |
| `phraseto_tsquery([config,] text)` | The words of the text, one after the other |
| `websearch_to_tsquery([config,] text)` | As search engines read it: `"a phrase"`, `or`, `-word`. Never an error |
| `document @@ query` | Whether the document matches. The document is `to_tsvector(...)` |
| `ts_rank(document, query [, normalization])` | How well it matches |
| `ts_headline([config,] text, query [, options])` | A part of the text with the words of the query marked. Options: `StartSel`, `StopSel`, `MaxWords`, `MinWords`, `ShortWord`, `HighlightAll` |
| `x::tsvector`, `x::tsquery` | A text that is written as PostgreSQL shows these |

The configuration is `'simple'` or `'english'`, written as a text, and `english` without one.
`english` drops words such as `the`, and finds `cats` with `cat`. Both values are texts here, so
a column cannot be a `tsvector`, and weights are not supported.

### Rows from a function

These can be in FROM, also `WITH ORDINALITY`:

| Function | Notes |
|---|---|
| `generate_series(first, last [, step])` | With numbers in the statement, up to a million of them. With a column as a bound, only from 0 to 1600 |
| `unnest(array [, array ...])` | With several arrays, one column for each, and NULL where an array is shorter |
| `pg_partition_ancestors(oid)` | Only the table itself, as no table has partitions |

A function in FROM can use the columns of the tables before it, as `LATERAL` would allow:
`FROM pg_index i, unnest(i.indkey) AS k(column)`.

`unnest(a)` and `generate_subscripts(a, 1)` in the select list give a row for each element,
next to each other: `SELECT unnest(a), unnest(b)` has as many rows as the longest array. They
can be in a calculation, such as `generate_subscripts(a, 1) + 1`.

### Sizes

`pg_database_size`, `pg_table_size`, `pg_indexes_size`, `pg_relation_size`,
`pg_total_relation_size`. The argument must be a name, such as `'users'::regclass`, that is
known before the statement runs. Otherwise they are NULL.

### PostgreSQL catalog

Tools such as psql and DBeaver call these. [clients.md](clients.md) says more about them.

| Function | What it returns |
|---|---|
| `format_type(type, modifier)` | The name of the type, such as `character varying(20)` |
| `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_viewdef` | The definition as SQL |
| `pg_get_expr(text, ...)` | Its first argument |
| `quote_ident(name)` | |
| `pg_size_pretty(bytes)` | Such as `16 kB` |
| `current_database()` | The name that the client connected with |
| `current_user`, `session_user`, `current_role`, `user`, `pg_get_userbyid(oid)` | The user who connected |
| `current_schema()` | `public` |
| `current_schemas(...)` | `{pg_catalog,public}` |
| `version()` | `PostgreSQL 17.6 (visaldb <version>)` |
| `pg_encoding_to_char(...)` | `UTF8` |
| `pg_backend_pid()` | The number of the connection, as in `pg_stat_activity`. Each has a new one. 1 in the admin pages |
| `pg_cancel_backend(pid)` | Stops the statement that a connection runs, as `Ctrl-C` in `psql` does. False if there is no such connection |
| `pg_terminate_backend(pid)` | Also ends the connection, which rolls back its open transaction. Only an admin can end or cancel those of other users |
| `has_*_privilege` | Whether the level of the user allows it. NULL when asked about another user |
| `pg_has_role`, `*_is_visible` | Always true |
| `pg_is_in_recovery()`, `pg_relation_is_publishable(...)` | False |
| `pg_stat_get_numscans(...)` | 0 |
| `pg_tablespace_location(...)` | An empty text |
| `pg_get_serial_sequence(table, column)` | The sequence of a column that gets numbers, such as `public.users_id_seq`, or NULL |
| `pg_get_triggerdef(oid [, pretty])`, `pg_get_functiondef(oid)` | The statement that creates a trigger or a function |
| `pg_get_function_result(oid)`, `pg_get_function_arguments(oid)` | `trigger`, and an empty text |
| `obj_description`, `col_description`, `shobj_description`, `pg_get_partkeydef`, `pg_get_statisticsobjdef_columns`, `pg_get_ruledef` | NULL, or the same as for nothing |
| `nextval`, `setval` | Only in the forms that `pg_dump` writes. See [Sequences](#sequences) |

Casts to `regclass`, `regtype`, `regnamespace`, `regproc`, `oid`, `name`, `int2vector` and
`oidvector` work as in PostgreSQL. The tables of `pg_catalog` are those of PostgreSQL 17,
with the same columns. `pg_stat_activity` has who is connected to the server, to any of its
databases, but not the requests of the admin pages. Each column of an index has the default operator class of its type in
`pg_opclass`. The index that visaldb makes for a foreign key is not in the catalog, as
PostgreSQL has none. Of `information_schema`, there are `columns`, `sequences`, `triggers`,
`table_constraints`, `constraint_column_usage` and `key_column_usage`, which Prisma and Drizzle
read; they have no rows for `NOT NULL`, and a check uses no columns there.

`'int'::regtype` is the OID of a type, and `'{int,int8}'::regtype[]` those of several. A
column that gets numbers has a sequence in `pg_sequences` and for `regclass`, named as
PostgreSQL would name it, such as `users_id_seq`, but not in `pg_class`.

### Server settings

`current_setting(name [, missing_ok])` returns what `pg_settings` shows.

`set_config(name, value, is_local)` and `SET`, `SHOW`, `DEALLOCATE` are answered by the
server (`cli/src/serve/settings.rs`), not by the database. It knows the settings that clients
change when they connect, such as `client_encoding`, `datestyle`, `search_path`,
`timezone` and `extra_float_digits`. A value that would ask for something we do not do, such
as `lock_timeout` other than 0, is an error.

`statement_timeout` is how long a statement may take, such as `1500` (in milliseconds), `'5s'`
or `'2min'`. After that it fails with `57014`. 0, which is the default, means no limit. A client
can also send it when it connects. The time of a `COPY` counts from when all of its data is
here.

A statement that was stopped, by this or by someone, has changed nothing. If it is in a
transaction, that has failed, as after any other error. A `COMMIT` that has begun to save is not
stopped, so what a client is told about it is true.

The server also has the advisory locks of a session, which Prisma takes during migrations:
`pg_advisory_lock(key)`, `pg_try_advisory_lock(key)`, `pg_advisory_unlock(key)` and
`pg_advisory_unlock_all()`, each alone in `SELECT`, with a number as the key. Each database
has its own, and they go when the session ends.

## Data types

| Type | Also called | Values |
|---|---|---|
| `BOOLEAN` | `BOOL` | true, false. As a text: `t`, `true`, `on`, `yes`, `y`, `1` and the opposites |
| `SMALLINT` | `INT2`, `SMALLSERIAL` | 16 bits |
| `INTEGER` | `INT`, `INT4`, `SERIAL` | 32 bits |
| `BIGINT` | `INT8`, `BIGSERIAL` | 64 bits. What integers are calculated with |
| `REAL` | `DOUBLE PRECISION`, `FLOAT`, `FLOAT4`, `FLOAT8` | Always 64 bits, also `REAL` and `FLOAT4` |
| `DECIMAL(p, s)` | `NUMERIC`, `DEC` | Exact. At most 36 digits, before and after the point together. Without `(p, s)`, each number keeps its own digits after the point, as in PostgreSQL |
| `TEXT` | `VARCHAR`, `CHARACTER VARYING` | UTF-8. `VARCHAR(n)` has at most n characters, n up to 10,485,760 |
| `CHAR(n)` | `CHARACTER(n)`, `bpchar` | Spaces at the end are removed. `CHAR` alone is `CHAR(1)` |
| `BYTEA` | `BLOB` | Bytes. Written as `X'00ff'` |
| `UUID` | | 16 bytes |
| `JSON` | | The text as it was written, if it is valid JSON |
| `JSONB` | | The same form as PostgreSQL gives it, so both return the same text |
| `TIMESTAMP` | `TIMESTAMP WITHOUT TIME ZONE` | Microseconds. Years 1 to 9999 |
| `TIMESTAMPTZ` | `TIMESTAMP WITH TIME ZONE` | The same, in UTC. The zone of the text only finds the time in UTC, and is then forgotten, as in PostgreSQL |
| `DATE` | | Years 1 to 9999 |

`TIMESTAMP(p)` and `TIMESTAMPTZ(p)` keep `p` digits after the second, 0 to 6, and round
the rest as PostgreSQL does. There is no `TIME`, array or user-defined type. `INTERVAL` is no type
either, but it can be [written in a statement](#time).

`SERIAL`, `BIGSERIAL`, `SMALLSERIAL`, `GENERATED BY DEFAULT AS IDENTITY` and
`AUTOINCREMENT` give a column the numbers 1, 2, 3 and so on, when a row has none.
`GENERATED ALWAYS AS IDENTITY` does that for every row. Only the first column of the primary
key can get numbers. As in PostgreSQL, the catalog shows a `SERIAL` column with the default
`nextval('t_c_seq'::regclass)`, and the others as identity columns.

`AS IDENTITY (...)` in `CREATE TABLE` takes only what PostgreSQL would choose anyway:
`SEQUENCE NAME t_c_seq`, `START WITH 1`, `INCREMENT BY 1`, `MINVALUE 1`, `MAXVALUE` of the
largest value of the type, `CACHE` and `NO CYCLE`.

A number with a point in the statement, such as `1.5`, is a `DECIMAL` unless it is used with
a `REAL`. Values of different number types can be compared and calculated with each other.
A `DATE` is compared with a time as the time at which the day starts.

## Statements

### Tables

```sql
CREATE TABLE [IF NOT EXISTS] t (
  id BIGSERIAL PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  parent BIGINT REFERENCES t (id) ON DELETE CASCADE,
  price DECIMAL(10, 2) DEFAULT 0 CHECK (price >= 0),
  created TIMESTAMPTZ DEFAULT now(),
  CONSTRAINT one UNIQUE (name, parent)
);
ALTER TABLE t ADD [COLUMN] [IF NOT EXISTS] c INT DEFAULT 1;
ALTER TABLE t ADD CONSTRAINT ... ;           -- PRIMARY KEY, UNIQUE, FOREIGN KEY or CHECK
ALTER TABLE t DROP [COLUMN] [IF EXISTS] c [CASCADE];
ALTER TABLE t RENAME [COLUMN] c TO d;
ALTER TABLE t RENAME TO u;
ALTER TABLE t ALTER [COLUMN] c [SET DATA] TYPE BIGINT [USING c::bigint];
ALTER TABLE t ALTER [COLUMN] c SET NOT NULL;  -- or DROP NOT NULL
ALTER TABLE t ALTER [COLUMN] c SET DEFAULT 0; -- or DROP DEFAULT
ALTER TABLE t DROP CONSTRAINT [IF EXISTS] name;
ALTER TABLE t RENAME CONSTRAINT name TO other;
ALTER TABLE t OWNER TO someone;              -- does nothing, as tables have no owner
DROP TABLE [IF EXISTS] t [, u] [CASCADE];
```

- Constraints: `PRIMARY KEY`, `UNIQUE`, `NOT NULL`, `CHECK`, `REFERENCES` / `FOREIGN KEY`.
- `ON DELETE` and `ON UPDATE` of a foreign key: `NO ACTION`, `RESTRICT`, `CASCADE`,
  `SET NULL`. Not `SET DEFAULT`.
- `DEFAULT` is a constant, `now()`, `current_date`, `localtimestamp` or `gen_random_uuid()`.
- A table without a primary key gets a hidden one.
- A foreign key can be `DEFERRABLE INITIALLY DEFERRED`, as Django makes them. It is still
  checked at the end of each statement, which is stricter than PostgreSQL, which waits until
  `COMMIT`. So a transaction must add a row before the rows that need it.

Changes of a table (`src/relational/alter.rs`):

- `DROP COLUMN` also drops the indexes, checks and foreign keys that use the column. If a
  foreign key of another table needs it, that is an error, or with `CASCADE` that foreign key
  is dropped too. A column of the primary key cannot be dropped. Each row is written again.
- `RENAME COLUMN` also renames the column in checks, and in the expressions and conditions of
  indexes.
- `TYPE` writes the whole table again. Each row gets the old value as the new type, or what
  `USING` calculates from the old row. A text that is too long for the new type is an error,
  and is not cut off. A column in a foreign key can only change from one kind of integer to
  another.
- `SET NOT NULL` fails if a row has NULL in the column. `DROP DEFAULT` of a `SERIAL` column
  stops its numbers, as in PostgreSQL.
- `DROP CONSTRAINT` drops a check, a foreign key or a unique constraint, but not a primary key.
- A `UNIQUE` constraint is a unique index, but the catalog shows it as a constraint, unlike
  `CREATE UNIQUE INDEX`, as in PostgreSQL.
- Views are only texts, so a change that would make one fail is an error. Drop the view first,
  and create it again after the change.

Not supported: `CREATE TABLE ... AS`, temporary tables, generated columns
(`GENERATED ALWAYS AS (...) STORED`), `MATCH FULL`, `ON DELETE SET DEFAULT`, `NOT VALID`,
`COLLATE`, dropping a primary key, and the other forms of `ALTER TABLE`. `ADD COLUMN` cannot
add a key, a foreign key or a column with numbers.

`ADD COLUMN` does not write the rows again. The rows that are there get the default as it is
at that moment, also `now()`, which is the time of the statement for all of them. Another
default later is only for new rows. Only `DEFAULT gen_random_uuid()` writes every row again,
as each gets its own, so it takes longer for a large table, and a time series with rows
cannot get such a column.

### Time series

A table for rows that only arrive, such as readings and events. New rows are stored as in a
table without a primary key. When there are 128,000 of them, they are sorted by series and time
and stored as columns, which is about 30 times smaller. A query cannot tell where a row is. See
[how it works, and what was measured](internals/05-timeseries.md), and
[the guide, with examples for real cases](guide/timeseries/README.md).

```sql
CREATE TIMESERIES TABLE readings (
  device_id BIGINT, time TIMESTAMPTZ, temp REAL,
  SERIES (device_id, time)
);
```

- `SERIES` stands where `PRIMARY KEY` would. Its last column is the time, a `TIMESTAMPTZ`. Before
  it can be one column that says what a row belongs to: an integer, a `TEXT` or a `UUID`.
  `SERIES (time)` alone is one series.
- The columns of `SERIES` are `NOT NULL`. The time is the current one if a row has none.
- Up to 16 columns, of the types `SMALLINT`, `INTEGER`, `BIGINT`, `REAL`, `BOOLEAN`,
  `TIMESTAMPTZ`, `DATE`, `UUID`, `TEXT`, `VARCHAR(n)` and `DECIMAL(p, s)` with up to 18 digits.
  A text has 255 characters at most.
- `INSERT`, `COPY` and all of `SELECT` work, also `JOIN` with other tables, and views.
- The same row can be added twice. There is no primary key, nothing unique, and no
  `ON CONFLICT`.
- `UPDATE` and `DELETE` are refused.
- No indexes, foreign keys, triggers or columns with numbers.
- `ALTER TABLE` can add a column, rename, set a default and drop a check. `CHECK` and `NOT NULL`
  are written in `CREATE`.
- A condition on the series column or the time is fast: blocks of other devices and other times
  are not read. A condition on another column reads everything.
- `count(*)`, `min(time)` and `max(time)` are answered without reading rows, if the condition is
  only about the time and the series column. Also in groups of `time_bucket` or `date_trunc`.
- `count`, `sum`, `avg`, `min` and `max` of a column of numbers are fast with such a condition,
  also in groups of the series column, `time_bucket` or `date_trunc`. Of an expression, as
  `sum(temp * 2)`, or with a condition on another column, they are several times slower.
- Rows come in no order. `ORDER BY time` sorts them.
- A table with fewer than 128,000 rows gains nothing from being a time series.
- `KEEP 30 DAYS` after the columns says how long rows are kept: a whole number of `HOURS`, `DAYS`,
  `WEEKS`, `MONTHS` or `YEARS`. Without it, forever. A row whose time is older is gone for every
  query at once, and its space is given back later. A new row that is too old already is
  refused.
- `ALTER TABLE readings KEEP 90 DAYS` and `KEEP FOREVER` change it. Rows that were too old do
  not come back when rows are kept for longer.

### Queues

A queue is a table for messages that workers take, one after the other: jobs to run, emails to
send. Every two workers get different messages, and a message whose worker has crashed comes
back by itself. See [how it works, and what was measured](internals/07-queue.md).

```sql
CREATE QUEUE TABLE jobs (kind TEXT, body TEXT) [LEASE 30 SECONDS] [RETRY 5];

INSERT INTO jobs (kind, body) VALUES ('email', '...');
INSERT INTO jobs (kind, body, visible_at) VALUES ('email', '...', now() + interval '1 hour');

TAKE [10] FROM jobs [FOR 5 MINUTES] [WAIT 20 SECONDS];

DELETE FROM jobs WHERE receipt = $1;
UPDATE jobs SET visible_at = now() + interval '5 minutes' WHERE receipt = $1 RETURNING receipt;

ALTER TABLE jobs LEASE 2 MINUTES;
ALTER TABLE jobs RETRY 10;  -- or RETRY FOREVER
```

- **`TAKE`** returns up to so many messages that can be taken now, the one that waits longest
  first, and hides them from every other `TAKE` for the time of the lease. Without a number it
  is one. It returns all columns and `receipt`.
- **`WAIT`** is for a queue that is empty: instead of no rows at once, the answer comes when
  a message is there, or with no rows when the time is over. A whole number of `SECONDS`,
  `MINUTES` or `HOURS`, from 1 second to 1 hour. So a worker needs no sleep between two `TAKE`.
  - It returns with the first messages that it gets, also if they are fewer than asked for.
  - Not in a transaction or a function: they see the queue as it was when they began. It is
    refused there.
  - A `statement_timeout` that is shorter ends it with an error. Set the wait below the time
    limits of the client and of what is between it and the server.
  - If the client closes the connection while it waits, nothing is taken.
- **A message that was taken and not deleted comes back** when its lease is over. So a worker
  deletes a message when it is done with it, and does nothing if it fails.
- **In a transaction**, the messages that it took are held until it ends, also if the lease is
  shorter. `TAKE`, the work and `DELETE` commit together, or none of them.
- **`LEASE`** is how long a message is held: a whole number of `SECONDS`, `MINUTES`, `HOURS` or
  `DAYS`, from 1 second to 30 days. Without it, 30 seconds. `FOR` says it for one `TAKE`.
- **`RETRY 5`** is how many times a message can be taken. One that was taken 5 times and is
  still there is dead: the next `TAKE` that finds it moves its `visible_at` to the end of the
  year 9999 and does not return it. Without `RETRY`, or with `FOREVER`, none dies.

A queue has three columns of its own before yours, and one that is not stored:

| Column | Type | What it is | Who sets it |
|---|---|---|---|
| `id` | `BIGINT` | A number that no other message of the queue ever had | The queue |
| `visible_at` | `TIMESTAMPTZ` | From when the message can be taken. The current time for a new one, and the end of the lease for one that is held | The queue, `INSERT` and `UPDATE` |
| `attempts` | `INTEGER` | How many times it was taken | The queue and `UPDATE` |
| `receipt` | `TEXT` | `id` and `visible_at` as one text, which finds the message without reading others. Not in `*` | Nobody |

- The receipt changes whenever `visible_at` does. So a worker that is too late, whose message
  someone else took meanwhile, deletes nothing with its old receipt, and sees that from the
  count of 0.
- `receipt = $1`, `receipt IN (...)` and `receipt = ANY($1)` find messages directly. `id = $1`
  reads the whole queue, as it is sorted by the time.
- `SELECT` reads all messages, also those that are held, and takes nothing. `DELETE` with any
  condition works, such as for the dead ones: `DELETE FROM jobs WHERE attempts >= 5`.
- `UPDATE` can set `visible_at` and `attempts`, and nothing else. To try dead messages again:
  `UPDATE jobs SET attempts = 0, visible_at = now() WHERE attempts >= 5`.
- `INSERT` without names of columns fills yours: `INSERT INTO jobs VALUES ('email', '...')`.
  `COPY` too.
- A trigger of another table can add messages. Then a change and its message are in one commit.
- Messages are taken in the order of `visible_at`, and then of `id`. With several workers that
  is not the order in which they are done.
- `TAKE` does not conflict with another `TAKE` or with a new message. A `SELECT` of a queue
  in a transaction that writes is a read like any other, see [Transactions](#transactions).
- No indexes, primary key, unique constraints, foreign keys, triggers or `ON CONFLICT`.
- `ALTER TABLE` can add a column, rename one of yours, set its default, and add or drop a
  check. It cannot drop a column, or change a type or `NOT NULL`. The three columns of the
  queue stay as they are, and none of yours can have one of the four names.
- The count after `TAKE` is a number, not a parameter. So are the times after `FOR` and `WAIT`.
- A branch has its own copy of the queue. Workers on two branches take the same messages.

### Indexes

```sql
CREATE [UNIQUE] INDEX [IF NOT EXISTS] [name] ON t [USING btree] (a, b DESC, (lower(c)))
  [WHERE condition];
DROP INDEX [IF EXISTS] name;
```

`text_pattern_ops`, `varchar_pattern_ops` and `bpchar_pattern_ops` after a column are
accepted and change nothing, as every index sorts texts byte by byte anyway.

An index can have expressions, in their own parentheses as in PostgreSQL, and a condition
(a partial index). Neither can use the time, a random value, a parameter or a query. NULL is
always the smallest value, so `NULLS LAST` on an ascending column is not supported.

```sql
CREATE INDEX [IF NOT EXISTS] [name] ON t USING gin (to_tsvector('english', body));
```

A [full-text index](internals/06-full-text-search.md). It finds the rows for
`to_tsvector('english', body) @@ query`, where the left side is written as in the index. The text
can be any expression of the row, such as `title || ' ' || coalesce(body, '')`. Rows that are
added with the same words do not conflict with each other.

### Views

```sql
CREATE [OR REPLACE] VIEW [IF NOT EXISTS] v [(a, b)] AS SELECT ...;
DROP VIEW [IF EXISTS] v;
```

No parameters, materialized views or temporary views.

### Triggers

A trigger runs a function when rows of a table change, as in PostgreSQL.

```sql
CREATE [OR REPLACE] FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ ... $$;
DROP FUNCTION [IF EXISTS] f[()] [, ...] [CASCADE];
CREATE [OR REPLACE] TRIGGER name {BEFORE | AFTER} {INSERT | UPDATE [OF a, b] | DELETE} [OR ...]
  ON t [FOR [EACH] {ROW | STATEMENT}] [WHEN (condition)] EXECUTE FUNCTION f(['text', ...]);
ALTER TRIGGER name ON t RENAME TO other;
ALTER TABLE t {ENABLE | DISABLE} TRIGGER {name | USER};
DROP TRIGGER [IF EXISTS] name ON t;
```

- A function has no arguments, returns `trigger` and is written in PL/pgSQL.
- `WHEN` can use the columns of `NEW` and `OLD`, but no query.
- The order is that of PostgreSQL: `BEFORE STATEMENT`, then `BEFORE ROW` and the change of each
  row, then the changes that foreign keys make, `AFTER ROW` for all rows, and `AFTER STATEMENT`.
  Triggers for the same moment run by name.
- `COPY` runs the triggers of `INSERT`. `INSERT ... ON CONFLICT DO UPDATE` runs those of `INSERT`,
  and those of `UPDATE` for a row that it updates. `ON DELETE` and `ON UPDATE` of a foreign key
  run those of the other table.
- `UPDATE OF a` is about the columns that the statement sets, even if their values stay the same.
- A function `BEFORE ROW` can change `NEW`, and with `RETURN NULL` leaves the row as it is. Checks,
  foreign keys and `RETURNING` use the row that it returned. What the other functions return does
  not matter.
- If a trigger `BEFORE` changes a row that its statement is still going to change, the statement
  fails. Use `AFTER` for this.
- An error in a function undoes the whole statement. Up to 32 triggers can run inside of each
  other.
- A client gets what `RAISE` says, as far as `client_min_messages` allows. The program with a
  database file prints it.
- `pg_trigger`, `pg_proc` and `information_schema.triggers` show what there is. In the program,
  `.schema` prints the statements.
- `DROP FUNCTION` fails if a trigger runs the function, and with `CASCADE` drops the trigger too.
  So does dropping a column that a trigger names in `UPDATE OF` or `WHEN`. The type of such a
  column cannot change.
- `ENABLE` and `DISABLE TRIGGER ALL` are not supported, as they would also be about the checks of
  foreign keys in PostgreSQL. `USER` means all triggers.
- `ALTER FUNCTION ... OWNER TO` and `SECURITY DEFINER` change nothing, as nothing belongs to a role.

Different from PostgreSQL: a trigger cannot break a foreign key. If one stops the change that
`ON DELETE CASCADE` wants to make, the statement fails. The
`FOR EACH STATEMENT` triggers of the other table only run if rows of it change, once for all.

Not supported: `INSTEAD OF`, `TRUNCATE`, `REFERENCING`, `CREATE CONSTRAINT TRIGGER`, triggers of
views, and options of functions such as `STRICT`, `IMMUTABLE` and `SET`.

#### Functions

A function is written in PL/pgSQL:

```sql
[DECLARE a [CONSTANT] type [NOT NULL] [{:= | DEFAULT} value]; ...]
BEGIN
  a := value;  NEW.b := value;
  IF condition THEN ... [ELSIF condition THEN ...] [ELSE ...] END IF;
  INSERT ...;  UPDATE ...;  DELETE ...;  PERFORM ...;
  SELECT ... INTO [STRICT] a, b FROM ...;  UPDATE ... RETURNING a INTO a;
  RAISE [EXCEPTION | WARNING | NOTICE | INFO | LOG | DEBUG] 'text %', value
    [USING ERRCODE = 'check_violation', DETAIL = ..., HINT = ..., MESSAGE = ...];
  RETURN {NEW | OLD | NULL};
END
```

- The type of a variable can also be `t.a%TYPE`, `t%ROWTYPE` or `RECORD`.
- All expressions and statements can use the variables, `NEW`, `OLD`, `FOUND`, `TG_OP`, `TG_NAME`,
  `TG_WHEN`, `TG_LEVEL`, `TG_TABLE_NAME`, `TG_TABLE_SCHEMA`, `TG_RELID`, `TG_NARGS` and
  `TG_ARGV[0]`. A row that is not there, such as `OLD` of an `INSERT`, has only NULL.
- A name that can be a variable or a column is an error, as in PostgreSQL. Write `t.a` for the
  column.
- Rows can be compared with `NEW IS DISTINCT FROM OLD`, inserted with `SELECT NEW.*`, and made
  JSON with `to_jsonb(NEW)`, `to_json(NEW)` and `row_to_json(NEW)`, which return NULL for a row
  that is not there. Other uses of a whole row are not supported, and neither are these three
  functions for anything else than a row, or in `WHEN`.
- What is not supported, and mistakes in the text, are an error of `CREATE FUNCTION`. A table or a
  column that is not there is an error when the function runs, as in PostgreSQL.

Not supported in functions: loops, `CASE` as a statement, `EXCEPTION`, blocks inside of blocks,
`EXECUTE`, `GET DIAGNOSTICS`, cursors, arrays, statements that change tables, and `RETURN` of
another row.

### Sequences

A sequence is only a name for the numbers that a column gets. It always counts by one, and
cannot be used for anything else. These are the forms that `pg_dump` writes:

```sql
CREATE SEQUENCE [IF NOT EXISTS] users_id_seq START WITH 1 INCREMENT BY 1 ...;
ALTER SEQUENCE users_id_seq OWNED BY users.id;
ALTER TABLE users ALTER COLUMN id SET DEFAULT nextval('users_id_seq'::regclass);
ALTER TABLE posts ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (...);
SELECT setval('users_id_seq', 41, true);
DROP SEQUENCE [IF EXISTS] s [, ...];
```

### Changing rows

```sql
INSERT INTO t [(a, b)] VALUES (1, DEFAULT), (2, 'x')
  [ON CONFLICT [(a) [WHERE ...] | ON CONSTRAINT name] DO NOTHING | DO UPDATE SET b = excluded.b [WHERE ...]]
  [RETURNING ...];
INSERT INTO t SELECT ...;
UPDATE t SET a = 1, b = b + 1 [WHERE ...] [RETURNING ...];
DELETE FROM t [WHERE ...] [RETURNING ...];
COPY t [(a, b)] FROM STDIN [WITH (FORMAT csv, HEADER, DELIMITER ',', NULL '', QUOTE '"', ESCAPE '"')];
```

Not supported: `UPDATE ... FROM`, `DELETE ... USING`,
`SET (a, b) = (...)`, and `COPY` with anything else than `FROM STDIN`.

### Queries

```sql
[WITH name [(c1, c2)] AS (SELECT ...) [, ...]]
SELECT [DISTINCT | DISTINCT ON (a, ...)] *, t.*, a AS x, (SELECT ...) AS y
FROM t [AS x]
  [[INNER | CROSS] JOIN u ON ... | LEFT [OUTER] JOIN u ON ...]
  [[LEFT] JOIN u USING (a, b)]
  [CROSS JOIN LATERAL (SELECT unnest(t.a) ...) AS k (c1)]
  , (SELECT ...) AS sub (c1, c2)
WHERE ...
GROUP BY ... HAVING ...
ORDER BY a DESC NULLS LAST, 2
LIMIT n OFFSET m;

SELECT ... UNION [ALL] SELECT ...;           -- also EXCEPT and INTERSECT
```

Conditions: `=`, `<>`, `!=`, `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`, `IS [NOT] NULL`,
`IS [NOT] DISTINCT FROM`, `[NOT] BETWEEN`, `[NOT] IN (list)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`,
`[NOT] LIKE`, `[NOT] ILIKE`, `LIKE ... ESCAPE`, and the regular expressions `~`, `~*`, `!~`,
`!~*`.

A query in an expression can use the columns of the query around it.

`DISTINCT ON (a, ...)` keeps the first row of each value of the keys, in the order of
`ORDER BY`, which must start with the keys, as in PostgreSQL. Without `ORDER BY`, the rows are
sorted by the keys, and which row of a key comes first is not certain.

`JOIN u USING (a, b)` is `ON t.a = u.a AND t.b = u.b`, where `a` without its table is the
column of the tables before. `SELECT *` with `USING` is not supported, as PostgreSQL has its
columns first, once.

A `LATERAL` query in FROM can use the tables before it, if it reads a table or a function of
its own, such as `unnest(t.a)` in its select list. One that would have to run for each row,
such as `LATERAL (SELECT t.a + 1)` or one with an aggregate, is not supported.

A query of `WITH` is the same as writing it where its name is used. `WITH RECURSIVE`,
`MATERIALIZED` and `WITH` before `INSERT`, `UPDATE` or `DELETE` are not supported.

`&` and `|` are the bitwise operators of integers.

`SELECT ... FOR UPDATE` works, as every transaction is serializable anyway.

Not supported: `RIGHT JOIN`, `FULL JOIN`, `NATURAL JOIN`, `USING (...) AS`, `GROUPING SETS`,
`ROLLUP`, `CUBE`, window functions other than `row_number()`, and `COLLATE`.

### Transactions

```sql
BEGIN;  -- or START TRANSACTION
SAVEPOINT name;
ROLLBACK TO [SAVEPOINT] name;
RELEASE [SAVEPOINT] name;
COMMIT;
ROLLBACK;
```

Every transaction is serializable. `COMMIT` fails if another transaction has changed what
this one read, and a statement outside a transaction is then tried again on its own.

After an error, `ROLLBACK TO` a savepoint undoes what came after it, and the transaction goes
on, as Django does for `transaction.atomic()`. What the transaction read after the savepoint
still counts for conflicts. Each savepoint keeps a copy of the changes so far, so it costs as
much memory as they take. Not supported: `READ ONLY` and `COMMIT AND CHAIN`.

### Branches

These are our own, not PostgreSQL's (`src/sql/branch.rs`). They cannot be in a transaction.

```sql
SHOW BRANCHES;
USE BRANCH fix;
CREATE BRANCH fix [FROM main] [AT '2026-12-20 14:03'];
RESTORE main TO '2026-12-20 14:03' [KEEPING main_before];
DROP BRANCH fix;
```

### Databases

`CREATE DATABASE name` and `DROP DATABASE [IF EXISTS] name` are answered by the server
(`cli/src/serve/admin.rs`), and take no options, but `WITH (FORCE)` after DROP. It is the same,
as it cannot end the sessions of others: a database that someone uses cannot be dropped.

### Others

- `EXPLAIN` of `SELECT`, `UPDATE` and `DELETE`. Not `EXPLAIN ANALYZE`.
- `COMMENT ON ... IS ...` is accepted and changes nothing.
- `CREATE SCHEMA IF NOT EXISTS public` changes nothing, as everything is in that schema. Other
  schemas are not supported.
- `SET CONSTRAINTS ... IMMEDIATE` or `DEFERRED` changes nothing, as every constraint is checked
  at the end of each statement.

## Users

Without users, everyone who can connect may do everything. From the first one on, which has to be
an admin, everyone has to log in.

```sql
CREATE ROLE root LOGIN SUPERUSER PASSWORD '...';   -- an admin
CREATE ROLE ana LOGIN PASSWORD '...';              -- can use no database yet
GRANT reader ON DATABASE shop, blog TO ana;
GRANT editor ON ALL DATABASES TO ana;              -- also those created later
GRANT admin TO ana;                                -- the same as ALTER ROLE ana SUPERUSER
REVOKE reader ON DATABASE shop FROM ana;
ALTER ROLE ana PASSWORD '...';                     -- also by ana
DROP ROLE ana;
```

| Level    | May                                                                    |
| -------- | ---------------------------------------------------------------------- |
| `reader` | Read, and use other branches                                           |
| `editor` | Also change data and tables, and create and drop branches              |
| `admin`  | Everything on the server, such as users, databases and `RESTORE`       |

- If a role has a level for all databases and another for one, the higher counts.
- A change counts at once: it ends the open connections whose level is another now.
- The levels are not in PostgreSQL. Its privileges of tables and columns, groups and row-level
  security are errors here, also in `GRANT` and `REVOKE`.
- These statements cannot be in a transaction. Several in one query run one after another.
- Users are beside the databases and not in one, so `RESTORE` never changes them. A new database
  with the name of a dropped one has none of its grants.
- Users in the config are admins, and only the config can change them.

## Compatibility with PostgreSQL

The server speaks the protocol of PostgreSQL 3.0, and says that it is PostgreSQL 17.6. Where
visaldb knows a statement, it should return what PostgreSQL 17 returns: the same values, the
same types, the same text for each value, and an error where PostgreSQL has one.

How we check that:

- `slt/` runs the sqllogictest suite of SQLite. Where PostgreSQL returns something else
  than SQLite, we return what PostgreSQL does. `slt/like-postgres.txt` lists those queries,
  each compared with PostgreSQL 17.
- `cli/tests/clients.rs` sends the queries that DBeaver and psql sent to a real PostgreSQL,
  and fails for any that visaldb refuses.
- `pg_dump` output loads: `CREATE SEQUENCE`, `ALTER TABLE ... OWNER TO`, `COPY ... FROM
  STDIN`, `SET` of its settings, `COMMENT ON`, `USING btree` and `bpchar` are there for that.

Where we are different on purpose:

| | PostgreSQL | visaldb |
|---|---|---|
| `REAL`, `FLOAT4` | 32 bits | 64 bits |
| `DECIMAL` | Up to 131,072 digits before the point | Up to 36 digits in all |
| Time | Up to microseconds | The same. Years 1 to 9999 |
| Time zone | The setting `timezone` | Always UTC |
| Isolation | `READ COMMITTED` unless asked | Always `SERIALIZABLE`, whatever is asked |
| Schemas | Any | Only `public`, and `pg_catalog` for reading |
| Roles and privileges | Any | Three levels for each database, see [Users](#users) |
| Sequences | Objects of their own | Only the numbers of one column, counting by one |
| Arrays | A type of column | Only texts such as `{1,2}`, for the catalog and for `ANY` |
| Collations | Many | Texts are compared by their bytes |
| `power` and `sqrt` of a `DECIMAL` | A `DECIMAL` | A `REAL` |
| `round(x, n)` of a `REAL` | An error | Works, and gives a `DECIMAL` |
| `to_char` | Also for numbers, and with `BC`, `AD`, `SP`, `TM` and the names of time zones | Only for times, and without those patterns |
| Capitals in names | `Users` without quotes is `users`, and `"Users"` is another name | The same without quotes: `Users` is stored and sent as `users`. A name in quotes keeps its capitals, but it is no other name: `users`, `Users` and `"USERS"` are one table, and `"createdAt"` is also found as `createdat`. Only for the letters A to Z: `é` and `É` are two names |
| `NULL` in an index | Can be the largest value | Always the smallest |
| Parameters | `$1` | `$1`, `?1` or `?`, but not mixed in one statement |
