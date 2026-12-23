# The catalog

The catalog is what a database knows about itself: its tables, indexes, views and sequences.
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
| `[5]` to `[99]` | free | |

Names in keys are in lower case (ASCII only). The value has the name as it was written.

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

A definition is a row, in the [row encoding](02-pages-and-rows.md#row-encoding). A list is a
blob that is a row itself. Fields marked "newer" can be missing in older definitions, or if they
are not used.

**Table**

| Field | Content | |
|---|---|---|
| 0 | ID | |
| 1 | Name | |
| 2 | List of columns | |
| 3 | Primary key: positions of its columns | |
| 4 | List of indexes | |
| 5 | List of foreign keys | newer |
| 6 | Names of the tables with a foreign key to this one | newer |
| 7 | Checks: name, condition, name, condition ... | newer |

**Column**

| Field | Content | |
|---|---|---|
| 0 | Name | |
| 1 | Type code | |
| 2 | Not null | |
| 3 | Default | |
| 4 | Size: most characters, or precision × 256 + scale, or digits of a second | newer |
| 5 | Numbering: 0 none, 1 if missing, 2 always, 3 serial | newer |
| 6 | Kind of default: false constant, true now, 1 random UUID | newer |

Type codes: 1 `BOOLEAN`, 2 `BIGINT`, 3 `REAL`, 4 `TEXT`, 5 `BYTEA`, 6 `DECIMAL`, 7 `CHAR`,
8 `TIMESTAMP`, 9 `DATE`, 10 `TIMESTAMPTZ`, 11 `INTEGER`, 12 `SMALLINT`, 13 `UUID`, 14 `JSON`,
15 `JSONB`.

**Index**

| Field | Content | |
|---|---|---|
| 0 | ID | |
| 1 | Name | |
| 2 | Positions of columns | |
| 3 | Unique | |
| 4 | Automatic (a boolean), or the condition of a partial index (a text) | newer |
| 5 | Which of the positions in field 2 are descending | newer |
| 6 | Texts of expressions, or NULL | newer |
| 7 | Is a `UNIQUE` constraint | newer |

**Foreign key**

| Field | Content | |
|---|---|---|
| 0 | Name | |
| 1 | Positions of columns | |
| 2 | Name of the parent | |
| 3 | Positions of columns in the parent | |
| 4 | On delete: 0 no action, 1 cascade, 2 set null | |
| 5 | On update, with the same codes | newer |

**View**

| Field | Content |
|---|---|
| 0 | Name |
| 1 | Query |
| 2 and up | Names of its columns, one field for each |

**Sequence**

| Field | Content |
|---|---|
| 0 | Name |
| 1 | Table, or NULL |
| 2 | Column, or NULL |
| 3 | First number |

In an index, a position from the number of columns on means an expression in field 6.

How the parts refer to each other decides what a change has to update:

| Reference | By | So |
|---|---|---|
| Rows and index entries to their table | ID | Renaming a table does not touch its rows |
| Keys, indexes and foreign keys to columns | position | Dropping a column shifts all positions after it, also in other tables |
| Foreign keys to the parent, and back | name | Renaming a table writes its parents and children too |
| Sequence to its column | name | `rename_owner` must run |
| Checks, index expressions and conditions | SQL text | Renaming changes the text, word by word (`src/sql/rename.rs`) |
| Views to their tables | SQL text | Nothing updates it, see below |

**An ID belongs to the stored rows, not to the table.** `rebuild` gives a table and its indexes
new IDs, for example for another column type. So do not use the ID to refer to a table from
another definition. As the OID in `pg_catalog` comes from the ID, it changes then too, unlike
in PostgreSQL.

### SQL text in definitions

Checks, index expressions, index conditions and views are stored as SQL, and parsed when they
are used. This makes **the parser and the functions a part of the format**: what one version
accepts in a definition, all later ones must accept, with the same meaning.

- An index expression or an index condition that does not parse any more makes the whole table
  unreadable, as `Table::decode` binds both. Even `DROP INDEX` and `DROP TABLE` fail. `CREATE
  INDEX` on every other table and all of `pg_catalog` fail too, as they read all definitions.
- One that parses but gives another result is worse: the index silently has the wrong keys. See
  [A function in an index can never change](../lessons/functions-in-indexes.md).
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
| Tree node | Refused: `unknown format version` |
| Branch with a higher number in `[1]["format"]` | Refused: `changed by a newer version of visaldb`, or only read |
| Definition with a type, code or kind of value that is not known | Refused: `damaged table definition` |
| **Definition with more fields than are known** | **Accepted. The fields are ignored** |
| **A key space that is not known**, such as `[5]` | **Accepted, unless `[1]["format"]` is raised with it** |

An older program can meet a newer catalog after a downgrade, or when two servers with
different versions use the same bucket one after the other.

The other direction works by missing fields. A decoder knows what a missing field means, so
definitions of older versions can be read. This is how checks, `ON UPDATE` and `UNIQUE`
constraints were added.

The two accepted cases lose data without an error:

- An older version reads a definition with an unknown field, and ignores it. The next
  `ALTER TABLE` writes the definition again **without the field, so it is gone**, also for the
  newer version. If the field was a trigger or a rule for the rows, they were not followed
  either.
- If a new key space comes without a higher format version, `DROP TABLE` in an older version leaves what is in an unknown space behind. A new table with
  the same name would then get the trigger of the old one. `visaldb check` does not report it.

`[1]["format"]` is a row of two numbers: the oldest format version that a program must know to
**read** the branch, and the oldest to **write** it. If it is missing, both are 1. The program
knows the versions up to `FORMAT` in `catalog.rs`, and `Database` checks them each time it
starts to read or write a branch, which costs about 0.15 µs.

- It is for what a definition cannot say itself: new key spaces, and new rules for old data.
- There are two numbers, as some features are harmless to a reader.
- It is in the tree, and not in the segment, so that a branch or an earlier time always comes
  with the version that fits it.
- Nothing raises it yet. The first feature that needs it adds 1 to `FORMAT`, and stores the
  numbers in the transaction that first uses the feature.

Partial indexes avoided the first case on purpose. Their condition is in field 4, where older
versions expect a boolean, so they refuse the table. That trick works only where a field can
have another kind of value.

## Before launch

Each of these is a small change now. After launch, versions that are in use already behave the
old way, and databases can have what is no longer wanted.

1. **Refuse fields that are not known** (proposed). `Table`, `Column`, `Index`, `ForeignKey` and
   `Sequence` each fail if the row has more fields than they read, with an error that says
   that a newer version made it. A new field is written only if it is used, as checks do
   already. Then an older version refuses exactly the tables that use the new feature, and
   works with all others.

2. **Give the catalog a version** (done). `[1]["format"]`, see [Versions](#versions).

3. **Make room in views** (proposed). The names of the columns are the last fields, one each, so
   nothing can come after them: one more text would be read as the name of a column, and
   anything else is `damaged view`. Put them into one list, `name | query | columns`, like all
   other lists.

4. **One name for one relation** (proposed). In PostgreSQL, tables, views, indexes and sequences
   share their names. Here only tables and views do. These all work today, and `pg_class`
   then has the same name twice:

   ```sql
   CREATE SEQUENCE s;  CREATE TABLE s (a INT);
   CREATE INDEX i ON s (a);  CREATE TABLE i (a INT);
   ```

   `create_sequence` looks for a table and a view, but `create_table`, `create_view`,
   `rename_table` and `new_index` do not look for a sequence, and nothing compares the names of
   indexes with the others. One function should check a new name for all of them. Later, it
   would refuse what users have already.

5. **Keep definitions of each release as test data** (proposed). Today one test reads one old
   column. Save the encoded bytes of a table with every feature, a view and a sequence, and
   test that they decode to the same thing in every later version. The same for the SQL texts:
   a list of index expressions and checks that must always parse, with their results.

6. **Let a broken index be dropped** (proposed). If its expression or condition cannot be bound, the
   table should still open, with that index marked as broken: not used, writes refused, and
   `DROP INDEX` and `DROP TABLE` work. This can also come later, but it is the way out if point
   5 misses something.

## Changing the format

Choose the first one that is enough:

| Change | How | Older versions |
|---|---|---|
| Only what tools see | Change `pg_catalog`. Nothing is stored | Not affected |
| A new property of a table, column, index or key | A new field at the end, written only if used. Missing means the old behaviour | Refuse that table (with point 1) |
| A new kind of thing | A new key space, and a higher format version | Refuse the branch (with point 2) |
| Another meaning or encoding of something that exists | Read both, write the new one, and a higher format version | Refuse the branch (with point 2) |
| Another encoding of keys or rows | `rebuild` the table, with a field that says which encoding it has | Refuse that table (with point 1) |

Rules for all of them:

- **Never change or reuse a number**: type codes, the codes of numbering and actions, key
  spaces, and field positions. A field that is not needed any more stays, as NULL.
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
| Trigger | Field of the table |
| Function, for triggers or calls | New space, by name |
| Materialized view | A table, with a field for its query |
| Generated column | Field of the column: text of the expression |
| Any expression as a default | Another kind of default in field 6 of the column |
| Row-level security policy | Field of the table |
| Enum or domain type | New space, and a type code that says "look up this name" in a column |
| Other kinds of indexes | Field of the index |
| Comment | Field of what it belongs to |
| Schema | See [below](#schemas) |

### Example: triggers

A new field 8 of the table: a list with one row for each trigger.

```text
name | when: before, after | events: insert, update, delete | for each row or statement
     | positions of the columns of UPDATE OF | WHEN condition | name of the function | enabled
```

- PostgreSQL has trigger names for each table, so no other place needs them.
- Fields end in order: a table with triggers and no checks writes field 7 as an empty list.
- It **must** be refused by older versions, as they would write rows without running it. Point 1
  does that.
- The hard part is not the catalog. The body needs a language, which is the function in its own
  space. It can also use other tables, so `rename.rs`, which believes that every name is a column
  of one table, is not enough for it.
- In the code, triggers run in the SQL layer, next to the checks and the actions of foreign
  keys: `src/sql/check.rs` and `src/sql/execute/foreign.rs`. `rows.rs` does not know them.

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

1. **Encode and decode**: a new field or space, written only if used, and refused by older
   versions. Test that a definition from before it can still be read.
2. **Names**: is the name free? In which namespace, compared with PostgreSQL?
3. **Every change of a table** in `alter.rs` and `catalog.rs`: what happens to it on drop and
   rename of the table, on drop, rename and another type of a column, and in `rebuild`, which
   changes the ID? Positions of columns must shift in `add_column` too, as a hidden key moves,
   and in `add_primary_key`, where it goes away.
4. **Conflicts**: does each statement that depends on it read its key?
5. **`check_integrity`** in `check.rs`: does it fit the rest? Are there leftovers in its space?
6. **`pg_catalog`**: its rows in `src/sql/pg/catalog.rs`, its OID, and its `pg_get_...def`.
7. **Clients**: the tag in `Prepared::command`, and the lists of `Connection`.
8. **Simulation**: `src/sql/sim.rs` should create, use and drop it.
9. **Docs**: [sql.md](../sql.md), the layout on this page and in the comments of the code.

Branches, going back in time, rollback and GC need nothing, if it is in the tree.
