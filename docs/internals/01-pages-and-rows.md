# Pages and rows

How a database is laid out in bytes, from the outside in:

1. A **store** keeps pages of 4096 bytes and the root page of each branch: in
   [one file](02-file.md), in memory, or in [S3](03-s3.md). This page is the same for all.
2. The pages form one **B-tree** per branch, of keys and values that are bytes.
3. **Tables, rows and indexes** are keys and values in that tree.

All integers are little-endian, unless this page says big-endian. Pages never change once
they are written: a commit writes new pages, and a new root for its branch.

## Tree nodes

`src/btree/node.rs`. Every page of a tree starts with the same header of 12 bytes.

```text
| header | offsets, in key order -> |   free space   | <- records |

level(1) | format version(1) = 2 | record count(2) | records start(2) | prefix length(2) = 0 | checksum(4)
```

- **level** is 0 for a leaf, 255 for an overflow page (see [Overflow pages](#overflow-pages)),
  and otherwise the height above the leaves.
- **offsets** has 2 bytes for each record, the position of the record in the page, sorted by
  key.
- **records start** is where the lowest record begins. New records go right below it.
  Removed records leave unused bytes behind.
- **prefix length** is kept for prefix compression and is always 0 for now.
- **checksum** is CRC-32 of the page's own ID (8 bytes), then of the page without the
  checksum. So an intact page that was read from the wrong place is found too.

### Leaf records

```text
flags(1) | key length(2) | value length(2) | key | value
```

Flag bit 0 (`OVERFLOW`) says that the value is in overflow pages, below. The other bits are 0.

### Overflow pages

A record whose key and value together have more than 1024 bytes keeps only its key in the
leaf. The value goes into overflow pages, and the leaf has a pointer to them instead:

```text
leaf record:  flags(1) = 1 | key length(2) | value length(2) = 16 | key | first page ID(8) | length of the value(8)
```

The limit of 1024 bytes means that a leaf always fits at least three records, which a split
needs. A key can have at most 1008 bytes, so that the pointer of 16 bytes fits next to it. A
value has no limit of its own.

The value is cut into pieces of 4084 bytes, the page without its header. Each piece goes
into its own page, and the pages have **consecutive IDs**, starting at the first page ID. So
the pointer needs no list of pages:

```text
pages:  first, first + 1, ..., first + ceil(length / 4084) - 1

overflow page:  header | up to 4084 bytes of the value
header:         level(1) = 255 | format version(1) = 2 | record count(2) = 0
                | records start(2) = 4096 | prefix length(2) = 0 | checksum(4)
```

- Only the length in the pointer says where the value ends. The rest of the last page is
  zeros.
- The checksum covers the page ID as in every other page. So a page of one value that is
  read in place of the page of another fails.
- Level 255 keeps nodes and overflow pages apart: opening an overflow page as a node is an
  error, and so is the other way round.

**Writing.** Until a commit, a large value stays in memory, and the leaf points to it with a
temporary ID. The commit asks the store for a run of consecutive IDs for each new value
(`PageStore::allocate`), and writes the overflow pages together with the leaf. Changing a
value always writes new pages. Pages never change, so the old ones stay for the versions and
branches that still point to them.

**Sharing.** A leaf that is copied for another change keeps the same pointer, if its value
did not change. So a large value is stored once for every version and branch that has it.

**Reading.** A cursor reads only the leaf. The overflow pages are read when the value is
asked for, 256 pages at a time (about 1 MB).

**Counting.** The page count in the summary of an internal record (below) includes the
overflow pages under it. The `NO_OVERFLOW` flag says that no leaf under it has a pointer.

**GC.** A page is live if a root reaches it. For a leaf, that is also every page of each of
its values: from the first ID, as many pages as the length needs. GC does not read a leaf
whose parent says `NO_OVERFLOW`, as the leaf can point to nothing.

### Internal records

```text
child page ID(8) | summary(12) | key length(2) | key
```

The key is the lowest key that can be under the child. The first record has an empty key,
which sorts before every other one.

The summary says what is under the child:

```text
u64: flags(bits 0-3) | record count(bits 4-54) | page count, high 9 bits(bits 55-63)
u32: page count, low 32 bits
```

- **record count**: the leaf records under it. Counting the keys of a range, and skipping
  keys, add these up instead of reading the leaves.
- **page count**: the nodes and overflow pages under it.
- flag bit 0 (`NO_OVERFLOW`): no leaf under it points to overflow pages. GC uses it to skip
  the leaves. When unsure, it is 0. The other flag bits are 0.

## Keys and values of a database

`src/relational/catalog.rs` and `src/relational/rows.rs`. Each key starts with an ID of 4
bytes, big-endian. IDs below 100 are for the database itself. Each table and each index gets
its own from 100 up.

```text
[0][table name, lower case]                     -> table definition
[1]["next_id"]                                  -> ID for the next table or index
[2][table ID]                                   -> highest row number used, if no row has it
[3][view name, lower case]                      -> name, query and columns of a view
[4][sequence name, lower case]                  -> name, table, column and first number
[table ID][primary key values]                  -> the other columns, as a row
[index ID][indexed values][primary key values]  -> empty
```

- A table without a primary key has a hidden last column, a `BIGINT` that gets the numbers
  1, 2, 3 and so on. That column is its primary key.
- An index key ends with the primary key, so that rows with the same indexed values have
  different keys. A row that does not meet the condition of a partial index is not in it.
- The value of a row has the columns that are not in its primary key, in table order. A
  large row goes into overflow pages like any other large value, as one piece. The table
  doesn't know about it.
- A key larger than 1008 bytes, such as a long text in a primary key or an index, is an
  error.

Definitions are stored as rows too (below). A table definition is a row of: ID, name, the
columns, the positions of the primary key columns, the indexes, the foreign keys, the tables
whose foreign keys refer to it, and the checks if there are any. Each list is a blob that is
itself a row. Each column is a row of: name, type code, not null, default, size, numbering,
kind of default.

Type codes: 1 `BOOLEAN`, 2 `BIGINT`, 3 `REAL`, 4 `TEXT`, 5 `BYTEA`, 6 `DECIMAL`, 7 `CHAR`,
8 `TIMESTAMP`, 9 `DATE`, 10 `TIMESTAMPTZ`, 11 `INTEGER`, 12 `SMALLINT`, 13 `UUID`, 14
`JSON`, 15 `JSONB`.

## Row encoding

`src/relational/row.rs`. The value of a row:

```text
column count | one tag per column | data of each column
```

The count and the tags are variable-length integers: 7 bits in each byte, the lowest first,
and the high bit says that another byte follows. Up to 127 they take one byte. All tags come
before all data, so a column can be found without reading the data before it.

| Tag | Data |
|---|---|
| 0 | NULL, no data |
| 1, 2 | false and true, no data |
| 3 to 10 | an integer in 1 to 8 bytes, little-endian, with as few bytes as keep the sign |
| 11 | a real, 8 bytes |
| 12 to 19 | kept for new types |
| 20, 22, 24, ... | a blob of (tag - 20) / 2 bytes |
| 21, 23, 25, ... | a text of (tag - 21) / 2 bytes, UTF-8 |

The row does not say which SQL type a value has. The definition of the table does:

| Type | Stored as |
|---|---|
| `BOOLEAN` | tag 1 or 2 |
| `SMALLINT`, `INTEGER`, `BIGINT` | integer |
| `REAL` | real |
| `DECIMAL(p, s)` with p up to 18 | integer: the digits without the point. The scale is in the definition |
| `DECIMAL(p, s)` with p over 18, or `DECIMAL` | blob: scale(1), then the digits as an integer of up to 16 bytes, in as few bytes as keep the sign |
| `TIMESTAMP`, `TIMESTAMPTZ` | integer: microseconds since 1970-01-01, in UTC |
| `DATE` | integer: days since 1970-01-01 |
| `UUID` | blob of 16 bytes |
| `TEXT`, `CHAR`, `JSON`, `JSONB` | text |
| `BYTEA` | blob |

## Key encoding

`src/relational/key.rs`. In a key, comparing the bytes gives the same order as comparing the
values, so the tree can find a row and read a range without decoding. Each value has a type
byte, then its data:

| Type byte | Value | Data |
|---|---|---|
| 0 | NULL | none |
| 1 | boolean | 0 or 1 |
| 2 | integer | 8 bytes, big-endian, with the sign bit flipped |
| 3 | real | 8 bytes, big-endian. Positive numbers get the sign bit set, negative numbers have all bits flipped. -0 is 0, and every NaN is the same and sorts last |
| 4 | text | the bytes, with each 00 written as 00 FF, and 00 00 at the end |
| 5 | blob | like a text |
| 6 | `TIMESTAMP` | microseconds, like an integer |
| 7 | `DATE` | days, like an integer |
| 8 | `TIMESTAMPTZ` | microseconds, like an integer |
| 9 | `UUID` | 16 bytes |
| 10 | `DECIMAL` with more than 18 digits or none given | 16 bytes that sort like the numbers. 1.5 and 1.50 have the same bytes |
| 32 + scale | `DECIMAL(p, s)` with p up to 18 | the digits, like an integer |

- NULL sorts before everything, so it is the smallest value in every index.
- In a descending column of an index, every byte of the value is flipped, the type byte too.
  That reverses the order, and the key can still be read without knowing the index.
- No encoded value is the start of another one. So the keys that start with some values are
  exactly those whose first values are equal, and a range of keys is a prefix.
- The values of a `DECIMAL` column without a size are stored without zeros at the end when
  they are in the primary key, as the key does not keep them.
- `JSON` and `JSONB` are encoded as texts, but no key has them.

## Versions of the format

Each layer has its own number, and refuses a number it does not know:

| Where | Number now |
|---|---|
| header of a tree node | 2 |
| root slot of the file, see [02](02-file.md) | 1 |
| segment, checkpoint and local log in S3, see [03](03-s3.md) | 1 each |
