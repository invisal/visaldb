# Pages and rows

A database is one big sorted list of keys and values, cut into pages. This page shows what is in
those pages, byte by byte, from the outside in:

1. A **store** keeps the pages, and the root page of each branch: in
   [segments](03-segments.md), or in memory. This page is the same for both.
2. The pages of a branch form one [copy-on-write B-tree](01-copy-on-write-btree.md) of keys and
   values. The tree sees only bytes.
3. **Tables, rows and indexes** are keys and values in that tree.

All integers are little-endian, unless this page says big-endian.

## Pages

`src/btree/node.rs`. Everything is stored in pages of 4096 bytes. The first byte of a page says
which kind it is:

| Level | Kind | Has |
|---|---|---|
| 0 | [Leaf](#leaf-records) | Keys and their values |
| 1 to 254 | [Internal node](#internal-records) | Keys and the pages below them. The level is the height above the leaves |
| 255 | [Overflow page](#overflow-pages) | A piece of a value that is too large for a leaf |

### Page header

Every page starts with the same header of 12 bytes.

| Offset | Size | Field | Description |
|---|---|---|---|
| 0 | 1 | Level | The kind of page, as above |
| 1 | 1 | Format version | Always 2 |
| 2 | 2 | Record count | How many records the page has. 0 in an overflow page |
| 4 | 2 | Records start | Where the lowest record begins. 4096 if there are none |
| 6 | 2 | Prefix length | How many bytes all keys of the node start with, see [below](#the-prefix-of-a-node). 0 in an overflow page |
| 8 | 4 | Checksum | CRC-32 of the page's own ID (8 bytes), then of the page without the checksum |

The checksum has the page ID in it, so an intact page that was read from the wrong place is
found too.

### Tree nodes

Leaves and internal nodes are laid out the same way. Only their records are different.

| Part | Size | Description |
|---|---|---|
| Header | 12 | As above |
| Prefix | prefix length | What all keys of the node start with |
| Offsets | 2 for each record | The position of each record in the page, sorted by key |
| Free space | the rest | Gets smaller from both sides |
| Records | varies | New records go right below the lowest one, in any key order |

Removed records leave unused bytes behind.

### The prefix of a node

The keys of a page are neighbors, so they mostly start with the same bytes: the ID of the
table or index, then the first columns. In a full-text index, a page mostly has the rows of one
term. The node stores that start once, and each record has only the rest of its key. The key
length of a record is the length of that rest.

- **The prefix is what the smallest and the greatest key share.** All keys between them start
  with it too.
- **A node gets its prefix when it runs out of space, and not before.** A page that never fills
  up has a prefix of 0 bytes, and a reader gets its keys without copying. When a record does
  not fit, the node is written again with the longest prefix its keys have, and the record is
  tried once more. Only if that fails is the node split.
- **Only if the prefix frees an eighth of the page**, 510 bytes. Reading a key of a node with a
  prefix copies it, which made reading many rows about a tenth slower. The rows of a table are
  large next to what their keys share: 35 rows of 100 bytes with keys that count up free 245
  bytes. Such a page stays without a prefix. A page of an index frees a third or more.
- **Each node decides for itself**, so one table or index has nodes with a prefix next to nodes
  without. A reader needs only the prefix length in the header of the node it reads.
- **A key that does not start with the prefix makes it shorter.** The node is written again,
  and every record gets the bytes that the prefix lost.
- **Searching compares the prefix once.** Then only the rests are compared.
- **The first key of an internal node has no part in it.** That key is empty whatever its
  record holds.
- **How much a node takes depends on its neighbors in it.** So a split builds both halves to
  see that they fit, and a merge builds the node to see that it fits. Adding up the sizes of
  the records is wrong, see [lesson 045](../lessons/045-a-record-has-no-size-of-its-own.md).

A server from before prefixes refuses a page that has one, with "prefix compression is not
supported". Pages from such a server have a prefix of 0 and are read as they are.

### Leaf records

| Offset | Size | Field | Description |
|---|---|---|---|
| 0 | 1 | Flags | Bit 0 (`OVERFLOW`): the value is in overflow pages. The other bits are 0 |
| 1 | 2 | Key length | Of the key without the prefix. The whole key is at most 1008 |
| 3 | 2 | Value length | 16 if the value is in overflow pages |
| 5 | key length | Key | Without the prefix |
| 5 + key length | value length | Value | The value, or a pointer to its overflow pages |

### Internal records

| Offset | Size | Field | Description |
|---|---|---|---|
| 0 | 8 | Child page ID | The page below |
| 8 | 12 | Summary | What is under the child, see below |
| 20 | 2 | Key length | Of the key without the prefix |
| 22 | key length | Key | The lowest key that can be under the child, without the prefix |

The first record has an empty key, which sorts before every other one.

The summary is an integer of 8 bytes, then one of 4 bytes:

| Integer | Bits | Field | Description |
|---|---|---|---|
| first | 0 | `NO_OVERFLOW` | No leaf under the child points to overflow pages. GC uses it to skip the leaves. When unsure, it is 0 |
| first | 1 to 3 | Other flags | Always 0 |
| first | 4 to 54 | Record count | The leaf records under the child |
| first | 55 to 63 | Page count, high 9 bits | The nodes and overflow pages under the child |
| second | 0 to 31 | Page count, low 32 bits | |

Counting the keys of a range, and skipping keys, add up the record counts instead of reading the
leaves.

### Overflow pages

A record whose key and value together have more than 1024 bytes keeps only its key in the leaf.
The value goes into overflow pages, and the leaf has a pointer of 16 bytes instead:

| Offset | Size | Field | Description |
|---|---|---|---|
| 0 | 8 | First page ID | The other pages have the IDs right after it |
| 8 | 8 | Length | Of the whole value, in bytes |

The value is cut into pieces of 4084 bytes, one for each page:

| Offset | Size | Field | Description |
|---|---|---|---|
| 0 | 12 | Header | Level 255, no records |
| 12 | 4084 | Data | A piece of the value. After its end, the last page is filled with zeros |

- The pages have **consecutive IDs**, so the pointer needs no list of pages. The last one is
  `first + ceil(length / 4084) - 1`.
- The limit of 1024 bytes means that a leaf always fits at least three records, which a split
  needs. A key can have at most 1008 bytes, so that the pointer fits next to it. A value has no
  limit of its own.
- Only the length in the pointer says where the value ends.
- The checksum covers the page ID as in every other page. So a page of one value that is read in
  place of the page of another fails.
- Level 255 keeps nodes and overflow pages apart: opening an overflow page as a node is an error,
  and so is the other way round.

**Writing.** Until a commit, a large value stays in memory, and the leaf points to it with a
temporary ID. The commit asks the store for a run of consecutive IDs for each new value
(`PageStore::allocate`), and writes the overflow pages together with the leaf. Changing a
value always writes new pages. Pages never change, so the old ones stay for the versions and
branches that still point to them.

**Sharing.** A leaf that is copied for another change keeps the same pointer, if its value
did not change. So a large value is stored once for every version and branch that has it.

**Reading.** A cursor reads only the leaf. The overflow pages are read when the value is
asked for, 256 pages at a time (about 1 MB).

**Counting.** The page count in the summary of an internal record (above) includes the
overflow pages under it. The `NO_OVERFLOW` flag says that no leaf under it has a pointer.

**GC.** A page is live if a root reaches it. For a leaf, that is also every page of each of
its values: from the first ID, as many pages as the length needs. GC does not read a leaf
whose parent says `NO_OVERFLOW`, as the leaf can point to nothing.

## Keys and values of a database

`src/relational/catalog.rs` and `src/relational/rows.rs`. Every key starts with an ID of 4 bytes,
big-endian, that says what it belongs to. IDs below 100 are for the database itself. Each table
and each index gets its own, from 100 up.

| ID | Rest of the key | Value |
|---|---|---|
| 0 | Table name, in lower case | Table definition |
| 1 | `"next_id"` | ID for the next table or index |
| 2 | Table ID | Highest row number used, if no row has it |
| 3 | View name, in lower case | Name, query and columns of the view |
| 4 | Sequence name, in lower case | Name, table, column and first number of the sequence |
| 5 to 99 | | Free |
| of a table | Primary key values | The other columns, as a [row](#row-encoding) |
| of an index | Indexed values, then primary key values | Empty |
| of a [full-text index](06-full-text-search.md) | A term, then primary key values | How often the row has the term |
| of a full-text index | NULL, then primary key values | How many words the row has |
| of the blocks of a time series | 0, seal number | Of each block of the seal: rows, least and greatest time, first and last series |
| of the blocks of a time series | 1, seal number, block, column | The values of that column in the block, [encoded](05-timeseries.md) |

The names and values in a key are written with the [key encoding](#key-encoding).

- A table without a primary key has a hidden last column, a `BIGINT` that gets the numbers
  1, 2, 3 and so on. That column is its primary key.
- An index key ends with the primary key, so that rows with the same indexed values have
  different keys. A row that does not meet the condition of a partial index is not in it.
- The value of a row has the columns that are not in its primary key, in table order. A
  large row goes into overflow pages like any other large value, as one piece. The table
  doesn't know about it.
- A key larger than 1008 bytes, such as a long text in a primary key or an index, is an
  error.

Definitions are stored as rows too, with a number in front of each value. [The
catalog](04-catalog.md#definitions) has every field of them.

## Row encoding

`src/relational/row.rs`. The value of a row has three parts:

| Part | Size | Description |
|---|---|---|
| Column count | varint | How many columns the row has |
| Tags | one varint for each column | The type and the length of the data |
| Data | as the tags say | The data of each column, in the same order |

- A **varint** has 7 bits in each byte, the lowest first. The high bit says that another byte
  follows. Up to 127 it takes one byte.
- All tags come before all data, so a column can be found without reading the data before it.
- A row can have fewer columns than its table, if it was written before a column was added. Those
  that are missing have their default.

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
| header of a tree node | 2. A node with a [prefix](#the-prefix-of-a-node) has the same number, and a program from before prefixes refuses it by its prefix length |
| segment, see [03](03-segments.md) | 2 |
| checkpoint and local log, each its own | 3 each |

The first release has these numbers. The lower ones were only ever written before it, and are
refused like a number that is not known.

A branch has a number for its definitions too, see [the catalog](04-catalog.md#versions).
