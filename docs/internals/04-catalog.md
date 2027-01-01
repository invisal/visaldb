# The catalog

The catalog is what a database knows about itself: its tables, indexes, views, sequences and
functions.
This page says how it is stored, what happens when an older or newer version of visaldb reads
it, and how to add to it, with triggers and materialized views as examples.

The parts marked **proposed** are not in the code. The section [Before launch](#before-launch)
lists what should change while no database of a user exists.

## Where it is

The catalog has no file and no format of its own. Definitions are keys and values in the same
B-tree as the rows, under IDs below 100 (`src/relational/catalog.rs`):

| Key | Value | Code |
|---|---|---|
| `[0][table name]` | table definition | `Table::encode` in `table.rs` |
| `[1]["next_id"]` | the ID for the next table or index | `next_id` in `catalog.rs` |
| `[1]["format"]` | the format versions needed to read and to write, see [Versions](#versions). Nothing stores it yet | `check_format` in `catalog.rs` |
| `[2][table ID]` | highest row number used, 8 bytes, if no row has it | `numbers_key` in `catalog.rs` |
| `[3][view name]` | view | `View` in `catalog.rs` |
| `[4][sequence name]` | sequence | `Sequence` in `sequence.rs` |
| `[5][function name]` | function | `Function` in `trigger.rs` |
| `[6]` to `[99]` | free | |

Names in keys are in lower case (ASCII only). The value has the name as it is shown: in lower
case if it was written without quotes, and as it was written if in quotes. The parser does that
(`lower_case_names` in `src/sql/parse.rs`), so nothing in the format knows about it.

Tables, views, sequences and indexes share their names, as in PostgreSQL, though they are in
different places. `check_name_is_free` in `catalog.rs` looks in all of them, and whatever gives
one of them a name asks it first.

Being in the tree gives the catalog these for free, and anything new gets them too, as long as
it is stored in the tree:

- **DDL is transactional**, and can be rolled back.
- **Conflicts are found.** A transaction reads the definition of each table that it uses, so
  it fails to commit if someone changed that table meanwhile. This needs no other code.
- **Each branch has its own catalog**, also its own `next_id`. The same ID can be two different
  tables in two branches.
- **Going back in time brings back the catalog of that time**, in the format of that time. This
  matters for changes of the format, see [below](#changing-the-format).

`pg_catalog` is not stored. `src/sql/pg/catalog.rs` makes its rows from the definitions for
each statement that asks. So it can change in any version without touching a database.

## Definitions

A definition is a row, in the [row encoding](02-pages-and-rows.md#row-encoding), with a number in
front of each value (`src/relational/fields.rs`):

```text
number | value | number | value ...
```

The numbers go up, and say what a value is. A list is a blob that is a row itself, and a
definition in a list, such as a column, is a blob with numbered fields too.

- **A field with its default is left out.** The tables below say what a missing field means, or
  that it is always there.
- **A field that a version does not know is refused if its number is below 1000**, with
  `uses a feature of a newer version of visaldb`. An example is a generated column, where going
  on without them would damage something.
- **From 1000 on, it is ignored but kept** when the definition is stored again. This is for what
  does no harm, such as comments. It must also do no harm after the older version has changed
  the rest of the definition, for example the type of the column.

For example, `CREATE TABLE t (a TEXT)`, which has a hidden key, is:

```text
0: ID    1: "t"    2: [ {0: "a", 1: 4},  {0: "", 1: 2, 2: true, 5: 2} ]    3: [1]
```

**Table**

| Number | Content | If missing |
|---|---|---|
| 0 | ID | always there |
| 1 | Name | always there |
| 2 | List of columns | always there |
| 3 | Primary key: positions of its columns | always there |
| 4 | List of indexes | none |
| 5 | List of foreign keys | none |
| 6 | Names of the tables with a foreign key to this one | none |
| 7 | List of checks | none |
| 8 | List of triggers | none |
| 9 | Time series, see below | a normal table |
| 10 | List of full-text indexes, see below | none |
| 11 | Queue, see below | a normal table |

**Queue**, in a table. Its first columns are `id`, `visible_at` and `attempts`, its primary key
is `(visible_at, id)`, and it has no indexes, foreign keys or triggers. A definition that is
otherwise is refused as damaged. See [queue tables](07-queue.md).

| Number | Content | If missing |
|---|---|---|
| 0 | How long a message is held, in microseconds | always there |
| 1 | How many times a message can be taken | any number |

**Time series**, in a table. Its primary key is always the hidden key, and it has no indexes,
foreign keys or triggers. See [time series tables](05-timeseries.md).

| Number | Content | If missing |
|---|---|---|
| 0 | ID of its blocks, which is given out as that of an index is | always there |
| 1 | Position of the column with the time | always there |
| 2 | Positions of the columns that say which series a row belongs to | one series |
| 3 | How many units rows are kept | forever |
| 4 | The unit of that: 0 hours, 1 days, 2 weeks, 3 months, 4 years | forever |
| 5 | Rows from before this time are not there, in microseconds. Set when 3 and 4 change | no such time |

**Column**

| Number | Content | If missing |
|---|---|---|
| 0 | Name, empty for a hidden key | always there |
| 1 | Type code | always there |
| 2 | Not null | false |
| 3 | Default, if it is a constant | NULL |
| 4 | Size: most characters, or precision × 256 + scale, or digits of a second | no limit |
| 5 | Numbering: 1 if missing, 2 always, 3 serial | none |
| 6 | Default that is not a constant: 1 the time, 2 a random UUID | field 3 |
| 7 | What rows from before the column have for it. `ADD COLUMN` sets it from the default of that moment, and nothing changes it later | NULL |

Type codes: 1 `BOOLEAN`, 2 `BIGINT`, 3 `REAL`, 4 `TEXT`, 5 `BYTEA`, 6 `DECIMAL`, 7 `CHAR`,
8 `TIMESTAMP`, 9 `DATE`, 10 `TIMESTAMPTZ`, 11 `INTEGER`, 12 `SMALLINT`, 13 `UUID`, 14 `JSON`,
15 `JSONB`.

**Index**

| Number | Content | If missing |
|---|---|---|
| 0 | ID | always there |
| 1 | Name | always there |
| 2 | Positions of columns | always there |
| 3 | Unique | false |
| 4 | Automatic, for a foreign key | false |
| 5 | Which of the positions in field 2 are descending | none |
| 6 | Texts of expressions | none |
| 7 | Is a `UNIQUE` constraint | false |
| 8 | Condition of a partial index | all rows |

**Full-text index**. See [full-text search](06-full-text-search.md).

| Number | Content | If missing |
|---|---|---|
| 0 | An index, as above. Its only position is that of the expression `to_tsvector(...)` in field 6 | always there |
| 1 | Configuration: 1 `simple`, 2 `english` | always there |
| 2 | The version of the rules that made its terms | always there |

**Foreign key**

| Number | Content | If missing |
|---|---|---|
| 0 | Name | always there |
| 1 | Positions of columns | always there |
| 2 | Name of the parent | always there |
| 3 | Positions of columns in the parent | always there |
| 4 | On delete: 1 cascade, 2 set null | no action |
| 5 | On update, with the same codes | no action |

**Check**

| Number | Content | If missing |
|---|---|---|
| 0 | Name | always there |
| 1 | Condition | always there |

**Trigger**

| Number | Content | If missing |
|---|---|---|
| 0 | Name | always there |
| 1 | Name of the function | always there |
| 2 | Timing: 1 before | after |
| 3 | For each row | for each statement |
| 4 | Events, added up: 1 insert, 2 update, 4 delete | always there |
| 5 | `UPDATE OF`: positions of columns | any column |
| 6 | Condition, for the rows `old` and `new` | none |
| 7 | List of arguments, which are texts | none |
| 8 | Disabled | false |

**Function**

| Number | Content | If missing |
|---|---|---|
| 0 | Name | always there |
| 1 | Body, in PL/pgSQL | always there |

A function returns `trigger` and has no arguments. When there are others, a new field below 1000
says so.

**View**

| Number | Content | If missing |
|---|---|---|
| 0 | Name | always there |
| 1 | Query | always there |
| 2 | Names of its columns | those of the query |

**Sequence**

| Number | Content | If missing |
|---|---|---|
| 0 | Name | always there |
| 1 | Table | belongs to none |
| 2 | Column | belongs to none |
| 3 | First number | always there |

In an index, a position from the number of columns on means an expression in field 6.

How the parts refer to each other decides what a change has to update:

| Reference | By | So |
|---|---|---|
| Rows and index entries to their table | ID | Renaming a table does not touch its rows |
| Keys, indexes and foreign keys to columns | position | Dropping a column shifts all positions after it, also in other tables |
| Foreign keys to the parent, and back | name | Renaming a table writes its parents and children too |
| Sequence to its column | name | `rename_owner` must run |
| Checks, index expressions and conditions, conditions of triggers | SQL text | Renaming changes the text, word by word (`src/sql/rename.rs`) |
| Trigger to its function | name | `DROP FUNCTION` looks at the triggers of all tables |
| Functions to tables and columns | text | Nothing updates it, as in PostgreSQL |
| Views to their tables | SQL text | Nothing updates it, see below |

**An ID belongs to the stored rows, not to the table.** `rebuild` gives a table and its indexes
new IDs, for example for another column type. So do not use the ID to refer to a table from
another definition. As the OID in `pg_catalog` comes from the ID, it changes then too, unlike
in PostgreSQL.

### SQL text in definitions

Checks, index expressions, index conditions, triggers, functions and views are stored as SQL, and parsed when they
are used. This makes **the parser and the functions a part of the format**: what one version
accepts in a definition, all later ones must accept, with the same meaning.

- An index expression or an index condition that does not parse any more makes the whole table
  unreadable, as `Table::decode` binds both. Even `DROP INDEX` and `DROP TABLE` fail. `CREATE
  INDEX` on every other table and all of `pg_catalog` fail too, as they read all definitions.
- One that parses but gives another result is worse: the index silently has the wrong keys. See
  [A function in an index can never change](../lessons/015-functions-in-indexes.md).
- A check that does not parse any more only stops writes to its table, and can be dropped.
- A view that does not parse any more only stops statements that use it.

A view is not tied to its tables. `ALTER TABLE` looks for the name of the table in the texts of
all views, and refuses a change that would break one. `DROP TABLE` does not look, so the view
stays and fails. `SELECT *` is stored as `*`, so the view also gets columns that are added
later. PostgreSQL does neither.

## Versions

What protects a database from a version that does not know its format:

| Layer | If it is newer than the program |
|---|---|
| Segment, checkpoint | Refused: `made by a newer version of visaldb` |
| Tree node | Refused: `unknown format version`, or `prefix compression is not supported` for a node that stores the start of its keys once |
| Branch with a higher number in `[1]["format"]` | Refused: `changed by a newer version of visaldb`, or only read |
| Definition with an unknown field below 1000 | Refused: `uses a feature of a newer version of visaldb` |
| Definition with an unknown field from 1000 on | Accepted. The field is kept |
| Definition with a type, code or kind of value that is not known | Refused: `damaged definition` |
| **A key space that is not known**, such as `[6]` | **Accepted, unless `[1]["format"]` is raised with it** |

An older program can meet a newer catalog after a downgrade, or when two servers with
different versions use the same bucket one after the other.

The other direction works by missing fields: the tables above say what they mean, so definitions
of older versions can be read.

What refuses a definition refuses more than its own table. `CREATE INDEX`, `DROP INDEX` and
`pg_catalog` read the definitions of all tables, so they fail too, and the error names the table.

The accepted case of a new key space loses data without an error. If it comes without a higher
format version, `DROP TABLE` in an older version leaves what is in the unknown space behind. A
new table with the same name would then get the trigger of the old one. `visaldb check` does not
report it.

`[1]["format"]` is a row of two numbers: the oldest format version that a program must know to
**read** the branch, and the oldest to **write** it. If it is missing, both are 1. The program
knows the versions up to `FORMAT` in `catalog.rs`, and `Database` checks them each time it
starts to read or write a branch, which costs about 0.15 µs.

- It is for what a definition cannot say itself: new key spaces, and new rules for old data.
- There are two numbers, as some features are harmless to a reader.
- It is in the tree, and not in the segment, so that a branch or an earlier time always comes
  with the version that fits it.
- Nothing raises it yet. The first feature that needs it adds 1 to `FORMAT`, and stores the
  numbers in the transaction that first uses the feature. Functions came before the first
  release, so every version knows their space.

## Before launch

Each of these is a small change now. After launch, versions that are in use already behave the
old way, and databases can have what is no longer wanted.

1. **Refuse fields that are not known** (done). Fields have numbers, see
   [Definitions](#definitions). Why: [A new field at the end is not safe for older
   versions](../lessons/029-fields-at-the-end.md).

2. **Give the catalog a version** (done). `[1]["format"]`, see [Versions](#versions).

3. **Make room in views** (done). They have numbered fields too.

4. **One name for one relation** (done). In PostgreSQL, tables, views, indexes and sequences
   share their names, so here too: `check_name_is_free`. Later, it would have refused what
   users have already. Not covered: the names that are only shown and not stored, `t_pkey`
   and the `t_id_seq` of a serial column.

5. **Keep definitions of each release as test data** (done). `src/relational/table/tests.rs`
   has the bytes of a table with every feature, a view and a sequence. There is also a
   table with triggers, and a function. They must always be read
   as the same thing, so they never change, and a new feature adds another one.

   For the SQL texts, `cli/tests/release/<version>/data` is a whole database as that release
   wrote it, with checks, indexes on expressions and conditions, a view, a trigger with a
   condition, a sequence and a time series. `cli/tests/release.rs` opens a copy with every later
   version, runs `visaldb check`, which compares each index with its table, and asks the same
   queries for the same answers. It also guards the segments, the checkpoint and the local
   log. Each release adds its own database, and none is ever changed.

6. **Let a broken index be dropped** (proposed). If its expression or condition cannot be bound, the
   table should still open, with that index marked as broken: not used, writes refused, and
   `DROP INDEX` and `DROP TABLE` work. This can also come later, but it is the way out if point
   5 misses something.

## Changing the format

Choose the first one that is enough:

| Change | How | Older versions |
|---|---|---|
| Only what tools see | Change `pg_catalog`. Nothing is stored | Not affected |
| A new property that must be known | A field with the next number, written only if used. Missing means the old behaviour | Refuse that table |
| A new property that can be ignored | The same, with a number from 1000 on | Ignore and keep it |
| A new kind of thing | A new key space, and a higher format version | Refuse the branch |
| Another meaning or encoding of a field | A field with a new number. Read both, write the new one | Refuse that table |
| Another encoding of keys or rows | `rebuild` the table, with a field that says which encoding it has | Refuse that table |

Rules for all of them:

- **Never change or reuse a number**: type codes, the codes of numbering and actions, key
  spaces, and field numbers. The number of a field that is not needed any more stays unused.
- **Never drop the code that reads an old format** while a database can still have it. A
  migration that runs once when a database is opened is not enough: other branches have their
  own catalog, and `CREATE BRANCH ... AT` and `RESTORE` bring back an old one later. So
  reading must always work, and a migration only saves space or time.
- **Migrate when something is written anyway.** `store` writes the whole definition, so it is
  in the new format after the next `ALTER TABLE`. If a branch must be migrated completely, do
  it in one transaction, together with its new version. Definitions are small.
- **Raise the version in the transaction that first uses the feature**, not when the program is
  updated. Until then, going back to the older version stays possible.

There is room for new types: row tags 12 to 19, key bytes 11 to 31 (see
[pages and rows](02-pages-and-rows.md#row-encoding)), and any type code from 16.

## Adding a feature

### Which place

Put it **in the table definition** if it belongs to one table and matters when its rows are read
or written. Every statement reads that definition already. So the feature costs no other read,
a change of it is a conflict for open transactions, and `DROP TABLE` and `RENAME` take it
along.

Give it **its own key space** if it belongs to no table, or to many. Then every statement that
depends on it must read its key in its own transaction, also if it is cached, or changes
are not noticed. `Definition::changed` and `Expanded::is_valid` show how.

| Feature | Place |
|---|---|
| Trigger | Field of the table (done) |
| Function, for triggers or calls | Space `[5]`, by name (done for triggers) |
| Materialized view | A table, with a field for its query |
| Generated column | Field of the column: text of the expression |
| Any expression as a default | Field of the column: text of the expression |
| Row-level security policy | Field of the table |
| Enum or domain type | New space, and a type code that says "look up this name" in a column |
| Other kinds of indexes | Field of the index |
| Comment | Field of what it belongs to, from 1000 on |
| Schema | See [below](#schemas) |

### Example: triggers

A trigger is in the definition of its table, and its function has a space of its own
(`src/relational/trigger.rs`).

- PostgreSQL has trigger names for each table, so no other place needs them.
- Field 8 is below 1000, as older versions would write rows without running the trigger.
- A trigger reads the key of its function, so a change of the function is a conflict for
  transactions that run it.
- Its condition can only use `old` and `new`, so `rename.rs` can change it. A function can use any
  table, so a rename leaves it alone, and it fails when it runs next, as in PostgreSQL.
- A column that a trigger names cannot be dropped without `CASCADE`, or get another type.

### Example: materialized views

It has rows, indexes, sizes and an ID, so it is a table, with a new field 9: the query, and
whether it has been filled. All that works for tables works for it, also `check`.

- `INSERT`, `UPDATE`, `DELETE`, `ALTER TABLE` and foreign keys to it must be refused. Look for
  each place that calls `find_table` or `Known::table`.
- `REFRESH` writes the new rows under a new ID, stores the definition and deletes the old rows,
  as `rebuild` does. Readers keep the old rows until the commit. It is one large transaction,
  so it should use `write_exclusive`.
- Views can lose their tables without an error. That is not good enough here, so `DROP TABLE`
  has to look for queries that use the table, as `ALTER TABLE` does. Better for both: store the
  names of the relations that a query uses as a list next to its text, and compare names
  instead of searching the text.
- Do not store it in space `[3]` with a flag. Older versions would run it as a view.

### Schemas

There is only `public`, and keys have no place for a schema. They can still be added without
writing existing keys again: `public` keeps `[0][name]`, and other schemas get a space of their
own, `[n][schema][name]`. Every reference by name (parents, `referenced_by`, owners of sequences)
then needs a schema too, as a new field, where missing means `public`.

### Checklist

For a new kind of thing, or a new part of a table:

1. **Encode and decode**: a new field or space, written only if used. Must older versions refuse
   it? Add a saved definition that has it to `table/tests.rs`, and leave the old ones.
2. **Names**: is the name free? In which namespace, compared with PostgreSQL?
3. **Every change of a table** in `alter.rs` and `catalog.rs`: what happens to it on drop and
   rename of the table, on drop, rename and another type of a column, and in `rebuild`, which
   changes the ID? Positions of columns must shift in `add_column` too, as a hidden key moves,
   and in `add_primary_key`, where it goes away.
4. **Conflicts**: does each statement that depends on it read its key?
5. **`check_integrity`** in `check.rs`: does it fit the rest? Are there leftovers in its space?
6. **`pg_catalog`**: its rows in `src/sql/pg/catalog.rs`, its OID, and its `pg_get_...def`.
7. **Clients**: the tag in `Prepared::command`, and the lists of `Connection`.
8. **Simulation**: `OTHERS` in `src/sql/sim/bank.rs` should create, use and drop it.
9. **Docs**: [sql.md](../sql.md), the layout on this page and in the comments of the code.

Branches, going back in time, rollback and GC need nothing, if it is in the tree.
