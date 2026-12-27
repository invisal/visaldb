# Time series tables

A kind of table for rows that only arrive: readings of devices, usage, events. It is far smaller
than a normal table, takes rows much faster than one with a key, and answers the questions of a
dashboard quickly. It gives up `UPDATE`, `DELETE`, keys and indexes for that.

This page says what the syntax is, how the rows are stored, what makes reading fast, what is not
done, and what is kept free for later.

## In short

| | Normal table, key (device, time) | Time series |
|---|---|---|
| Rows added in a second | 61,000 | 460,000 |
| Size in segments, for each row | 30 bytes | **under 1 byte** |
| One device, one day | 1.2 ms | 3.8 ms |
| All devices, one hour, average for each | 1,400 ms | **10 ms** |
| All devices, a day by hour | 2,120 ms | **155 ms** |
| Rows of a day, counted | | 3 ms |

10 million rows of 1,000 devices, one row from each every 10 seconds, second run of each query.
See [the measurement](#measured).

- **Recent rows are rows, older rows are columns.** New rows go into the tree as any row. When
  there are 128,000 of them, one commit sorts them and stores each column on its own.
- **Blocks are values in the same tree.** So branches, restore to any commit, the log and
  garbage collection needed no change.
- **Nobody can see where a row is.** No result, error or rule depends on whether a row is sealed.

## Syntax

```sql
CREATE TIMESERIES TABLE readings (
  device_id  BIGINT,
  time       TIMESTAMPTZ,
  temp       REAL,
  humidity   REAL,
  is_open    BOOLEAN,
  SERIES (device_id, time)
) KEEP 30 DAYS;

INSERT INTO readings (device_id, temp, humidity, is_open) VALUES (7, 21.5, 40, false);

SELECT d.room, time_bucket('1 hour', r.time) AS hour, avg(r.temp)
FROM readings r JOIN devices d ON d.id = r.device_id
WHERE r.time > now() - interval '1 day'
GROUP BY d.room, hour;

ALTER TABLE readings KEEP 90 DAYS;
ALTER TABLE readings KEEP FOREVER;
```

There are three things to decide, and nothing to tune:

| | What | Rules |
|---|---|---|
| **Columns** | Up to 16 | Whole numbers, `REAL`, `BOOLEAN`, `TIMESTAMPTZ`, `DATE`, `UUID`, `TEXT` of up to 255 characters, `DECIMAL` of up to 18 digits with a scale. All can be `NULL` |
| **`SERIES (a, time)`** | What a row belongs to, and its time. It stands where `PRIMARY KEY` would | The first is a whole number, `TEXT` or `UUID`, and never `NULL`. `SERIES (time)` alone makes the table one series. The time is `TIMESTAMPTZ`, and is `NOT NULL DEFAULT now()` without saying so |
| **`KEEP`** | How long rows are kept | A whole number of `HOURS`, `DAYS`, `WEEKS`, `MONTHS` or `YEARS`, from 1 hour to 1000 years. Without it, or with `FOREVER`, forever |

For time, these work on every table: `INTERVAL '1 day'` added to a time or taken from one,
`date_trunc('hour', time)` and `time_bucket('15 minutes', time)`. An interval is no type of a
column. It is a part of the function.

### What is refused

Each error says what to do instead.

| Statement | Why |
|---|---|
| `UPDATE`, `DELETE`, `ON CONFLICT` | A seal never has to compare a row with another one. A wrong value is fixed with a new row, or left out by a query |
| `PRIMARY KEY`, `UNIQUE`, indexes, foreign keys, triggers | No check for duplicates. A batch that is sent twice is stored twice |
| `JSON`, `BLOB`, long texts, `SERIAL`, generated columns | Each type needs an encoding of its own. A type that is allowed can never be taken away |
| A row older than `KEEP` | It would be gone at once |
| `DROP COLUMN`, `SET DATA TYPE`, `SET NOT NULL`, `ADD CHECK` after the table has rows | Old blocks cannot be checked or changed. `SET NOT NULL` and `ADD CHECK` could be allowed, and are not yet |

Allowed after `CREATE`: `ADD COLUMN` without a check, `RENAME`, `SET DEFAULT`, `KEEP`,
`DROP CONSTRAINT`, `DROP TABLE`.

`pg_catalog` shows a time series as a normal table without a primary key, so tools list it.

### How it is parsed

sqlparser cannot return a statement of our own. So `TIMESERIES`, `SERIES (...)` and `KEEP ...`
are taken out of the tokens first, and the rest is parsed as `CREATE TABLE`.
`ALTER TABLE ... KEEP` is read by us alone. See `take_series` and `keep_statement` in
`src/sql/parse.rs`.

## The layout

```text
INSERT
  |
  v
recent rows   one key for each row, in the order of arrival     up to 128,000
  |
  | seal      one commit: sort by series and time, cut, encode, write, check, delete
  v
blocks        2,000 rows each, one value for each column         all older rows
  |
  | KEEP      whole seals whose rows are all too old
  v
deleted
```

### What is in the tree

A time series has two IDs: the one of the table, and a **blocks ID**, which is given out as the
ID of an index is.

| Key | Value | Size |
|---|---|---|
| `[table ID][row number]` | One recent row, as in any table without a primary key | Small |
| `[blocks ID][0][seal]` | The seal: a format number, how many columns it has, and for each block: rows, least and greatest time, first and last series | About 4 KB for 64 blocks |
| `[blocks ID][1][seal][block][column]` | The values of one column of one block, encoded | Large, in [overflow pages](02-pages-and-rows.md#overflow-pages) |

Recent rows have no key of (series, time), though that would make them fast to find. Measured:
under that key, a row costs 500 bytes of log, and 23 in the order of arrival. That, and not the
tree, is what makes adding rows to a keyed table slow.

### The encoding of a column

`src/series`. The encoder tries each way for a column and keeps the smallest. A byte says which
one it is, and a checksum is at the end.

| Values | Encoding |
|---|---|
| Whole numbers, times, dates, `DECIMAL` | Differences to the value before, in frames of 128 with as many bits as the largest needs. They begin again at each new series |
| `REAL` | As a decimal number if it is one: 21.5 is 215. Else XOR with the value before |
| `TEXT`, `UUID` | A dictionary for the block, and the numbers of its entries |
| `BOOLEAN`, and which rows are `NULL` | A bit each |
| Any | "All the same", and "as it is" when nothing helps |

Every value comes back with the same bits, also `-0` and `NaN`.

### The catalog

A time series is a table with **one more field in its definition**, field 9
([the catalog](04-catalog.md#changing-the-format)). It is below 1000, so a version that does not
know it refuses that table, and nothing else.

| Part | What |
|---|---|
| Blocks ID | Where the seals and blocks are |
| Time | Which column |
| Series | A list of columns, with none or one |
| Keep | A number and a unit, if rows are not kept forever |
| Floor | A time before which the table has no rows any more, see [`KEEP`](#keep) |

The primary key of the definition is the hidden row number, as for every table without one. So
recent rows are stored, numbered and scanned by the code of normal tables.

## A seal

`blocks::seal` in `src/relational/blocks.rs`, started from `src/sql/seal.rs`. It is one
transaction, so there is no state in between, also after a crash.

1. **Read** the oldest 128,000 recent rows.
2. **Sort** them by series, time, and the order of arrival.
3. **Cut** every 2,000 rows, and encode each column of each piece.
4. **Write** the columns and the entry of the seal, under the next seal number.
5. **Read it back** with the code that queries use, and compare with the rows. A difference is
   an error, and nothing is saved.
6. **Delete** exactly the keys that were read.
7. **Commit.**

| Rule | Why |
|---|---|
| It runs after a commit of SQL that added rows, when the table has 128,000 or more | No timer, and a table without new rows needs none |
| One seal at a time for a table | Two would read the same rows, and one would be thrown away |
| It deletes the keys that it read, not a range | A row can get its number early and arrive late. A range would delete a row that was never read |
| It does not scan to the end of the table | Else every row that is added would be a conflict |
| Its deletes do not count as reads | Each delete was remembered as a read, and after 10,000 the whole table counts as read. No seal of a busy table would have been saved. [Lesson 040](../lessons/040-a-delete-is-a-read.md) |
| 128,000 rows, not more | A transaction that wrote more than 4 MB of keys gives every open one a conflict |

A late row is only a row. It is sealed into a newer block, whose times then overlap with older
ones. Nothing is wrong, as no row is in two blocks. More blocks are read.

`check_integrity` checks every seal: the entry against its columns, and each column against its
type.

## Reading

All reading of a table goes through `read_source` in `src/sql/execute.rs`. It reads the recent
rows, then the blocks. Five things make it fast, each built on the one before.

| | What | When | Where |
|---|---|---|---|
| 1 | **A block is not read** if no row of it can match | A condition on the time or the series | `BlockLimits::can_have` in `src/sql/plan.rs` |
| 2 | **Only the columns that are asked for** are read | Always | `blocks::read_block` |
| 3 | **Rows of other series are passed over** before a row is built | A condition on the series | `BlockRows::peek` and `skip` |
| 4 | **A block is answered from its seal**, and not read | Every row of it matches, and only `count(*)`, `count(time)`, `min(time)`, `max(time)` or `OFFSET` is asked | `BlockLimits::has_all`, `Groups::add_range` |
| 5 | **Aggregates on the columns**, with no row built | See below | `src/sql/execute/columns.rs`, `Groups::add_arrays` |

### Aggregates on columns

Before this, nine parts of ten of a query over many rows were building rows and giving them to
the executor one at a time, and one part was reading the blocks. For one shape of query, no row
is built:

| | Must be | Else rows are read |
|---|---|---|
| Table | One time series | A join |
| Condition | Only the time and the series column, with values written in the statement | `WHERE temp > 20` |
| `GROUP BY` | Nothing, the series column, `time_bucket` or `date_trunc` of the time, or both | `GROUP BY is_open` |
| Aggregates | `count`, `sum`, `avg`, `min`, `max` of a column of whole numbers or `REAL`. `count`, `min`, `max` also of a time or date | `sum(temp * 2)`, `DISTINCT`, `DECIMAL` |

It is decided for each block. Recent rows, and a block with very many groups, are read as rows.

- **The result is the same to the last bit.** A sum of `REAL` depends on the order of its
  values. So values are added in the order of the rows, to the sum that the group has so far.
  A query gives the same before and after its rows are sealed.
- **The group of a row is not calculated for each row.** `time_bucket` never gets less when the
  time gets greater. So the times of a block are cut into parts with one group each, by asking
  for the group of a few times. If that takes too many cuts, the block is read as rows, and
  that is decided before anything is read. [Lesson 042](../lessons/042-decide-before-the-work.md).

### Joins

A time series can be on either side of any join. It has no index, so it is read once, with a
hash join. A join does not skip blocks by the values of the other table, and does not use
aggregates on columns.

## `KEEP`

Two parts that do not depend on each other:

| | What | When |
|---|---|---|
| **Leaving out** | A row with a time before the limit is not returned, wherever it is stored | Every read |
| **Deleting** | A seal of which every row is too old is removed, 32 seals in a transaction | After a seal of the table |

- **Too old is a time, not a job.** The limit is "now less 30 days", where now is when the
  transaction began. Deleting can be late, or never happen, and no result changes.
- **Rows never come back.** When `KEEP` changes, the limit of that moment is stored as the
  floor. So `KEEP 90 DAYS` after `KEEP 30 DAYS` does not bring back the rows that happen to be
  not deleted yet.
- **Space comes back later**: when the seal is deleted, and the history for restores is over.

## Branches and restore

Nothing is special. A block is pages, a seal and a delete by age are commits. A branch copies
nothing, a restore brings back rows and blocks of the same moment, and an old branch keeps old
blocks alive as it does with any page. A seal runs on the branch whose commit started it.

## The numbers that are fixed

| | Value | Where | Why |
|---|---|---|---|
| Rows in a seal | 128,000 | `SEAL_ROWS` | Under the 4 MB of keys of a transaction. Not measured with other values |
| Rows in a block | 2,000 | `BLOCK_ROWS` | Measured from 500 to 16,000. One device is fastest here, and reading everything is 3 to 7 of 100 slower than with 8,000 |
| Seals deleted in a transaction | 32 | `MAX_SEALS_DELETED` | |
| Columns | 16 | `MAX_COLUMNS` | Can go up |
| Characters of a `TEXT` | 255 | `MAX_TEXT` | Can go up, and never down |

`Database::with_seal_size` changes the first two, for tests and measurements.

## Where the code is

| Where | What |
|---|---|
| `src/series` | The encoder, without any table |
| `src/relational/series.rs` | The rules of the table: types, `KEEP`, what a row may be |
| `src/relational/blocks.rs` | What is in the tree, a seal, reading a block, deleting old seals, the check |
| `src/sql/seal.rs` | When a seal runs |
| `src/sql/execute.rs`, `read_source` | Reading recent rows and blocks |
| `src/sql/execute/columns.rs` | Aggregates on columns |
| `src/sql/time.rs` | Intervals, `date_trunc`, `time_bucket` |
| `bench/src/bin/series.rs` | The measurement. `SEAL_ROWS` and `BLOCK_ROWS` in the environment change the sizes |
| `bench/timeseries.py` | The same rows and queries on our server and on TimescaleDB, see [against TimescaleDB](#against-timescaledb) |

## Tests

| Test | What it proves |
|---|---|
| `src/sql/tests/blocks.rs`, random | The same rows in a time series and a normal table give the same for random queries, with seals of 1 to 300 rows. And each aggregate gives the same bits on columns as on rows: `sum(r)` against `sum(r * 1)`, which cannot use columns |
| `src/sql/tests/keep.rs`, random | A time series with `KEEP` against a normal table that deletes the same rows |
| `src/sql/tests/blocks.rs`, directed | How many rows and blocks a query may read. Comparing results cannot show that nothing is skipped |
| `src/sql/tests/series.rs` | Every rule of the table, without a seal |
| `src/series/tests.rs` | Any column comes back with the same bits, damage is found, and readings stay below a size |
| `simulate_meter` in `src/sql/sim` | Crashes, branches and restores with small seals: no reading is lost or there twice |

Mistakes were put in on purpose after each part, more than 60 in all. The ones that no test found
were fixed with a new test, or were guards that the planner already makes sure of.

## Measured

`bench/src/bin/series.rs`, 10 million rows of 1,000 devices, 1,000 rows in a commit, on local
disk. Times of the second run. The normal tables were measured once, before blocks were built.

```sh
cd bench
cargo run --release --bin series -j2 -- 10000000 "time series"
```

| | Key (device, time) | No key | Time series |
|---|---|---|---|
| Rows added in a second | 61,000 | 576,000 | 460,000 |
| Segments, for each row | 30 bytes | 22 bytes | 0.7 to 1.1 bytes |
| Log, for each row | 500 bytes | 23 bytes | 24 bytes |
| One device, one day: `count`, `avg` | 1.2 ms | 1,220 ms | 3.8 ms |
| All devices, one hour: `avg` for each | 1,400 ms | 1,250 ms | 10 ms |
| All devices, a day by hour: `avg` | 2,120 ms | 1,990 ms | 155 ms |
| The last row of each device | 3,700 ms | 7,700 ms | 3,500 ms |
| All rows: `count`, `avg`, `max` | | 1,400 ms | 166 ms |
| A day: `count(*)` | | | 3 ms |
| A day: `count(*)` for each hour | | | 36 ms |
| `min(time), max(time), count(*)` | | | 2 ms |

How the reading got there, for a day of all devices by hour: 1,100 ms with blocks read as rows,
142 ms with aggregates on columns and blocks of 8,000, 155 ms with blocks of 2,000. For one
device and a day: 17 ms, then 10, then 3.8.

## Against TimescaleDB

`bench/timeseries.py` gives the same rows to our server and to TimescaleDB 2.32 in Docker, with
the same statements through psql, and runs the same queries on both. TimescaleDB is measured
with its rows as they arrive, and again after `compress_chunk` by device and time, which is the
state to compare with. The job `timescaledb` of the workflow Benchmark runs it.

```sh
python3 bench/timeseries.py --rows 5000000 --runs 5
```

5 million rows on the computer of the measurements above. Times in ms, the median of 5 runs.

| | visaldb | TimescaleDB | TimescaleDB, compressed |
|---|--:|--:|--:|
| Rows added in a second | 175,000 | 189,000 | |
| Seconds to compress | | | 2.2 |
| Bytes for each row, without the log | 1.04 | 68.5 | 1.03 |
| Bytes of log written for each row | 24 | 152 | 153 |
| One device, one day: `count`, `avg` | 2.5 | 66 | **0.4** |
| One device, a day by hour: `avg` | 2.7 | 66 | **0.7** |
| One device: its last time | 1.7 | 0.5 | **0.5** |
| All devices, one hour: `avg` for each | **10.5** | 19 | 30 |
| All devices, a day by hour: `avg` | **89** | 188 | 153 |
| All devices, a day by hour: `count(*)` | **18** | 168 | 134 |
| A day: `count(*)` | **1.0** | 89 | 49 |
| All rows: `count`, `avg`, `max` | 86 | 98 | **66** |
| All rows: first and last time | **1.1** | 83 | 52 |
| A day, a condition on a value: `count` | 366 | 81 | **30** |
| The last row of each device | 1,698 | 1,489 | **108** |

What it says:

- **The size is the same**, 1 byte for each row, and we need no step to get there.
- **We are faster where a seal or the columns answer**: counts, first and last time, and
  averages over many devices, by 2 to 50 times.
- **TimescaleDB is 4 to 6 times faster for one device.** Its compressed rows are stored by
  device, and found by an index. We read the recent rows as rows, and a block of each seal.
- **A condition on a value, and the last row of each device, are 12 and 16 times slower.**
  Both read rows here. Both are in [not done](#not-done).
- **Adding rows is as fast**, through SQL as text. The 460,000 above are without SQL.

It is one run on one computer, with rows that are made up. PostgreSQL can use several CPUs for a
query, and we use one. We keep the log to restore to any commit, and PostgreSQL keeps its own
until the next checkpoint.

## Not done

**Slow**

| What | Today | What it needs |
|---|---|---|
| A condition on another column | Rows are read, several times slower | The condition on the column |
| Recent rows | Up to 128,000 go through the executor as rows, for every query | The same loops on rows that are not sealed |
| The last row of each device | 3,500 ms: reads and sorts everything | Blocks in the order of time, from the end |
| One device over months | 3 times slower than with a key for a day, and more seals for each day | Merging seals |
| Very many devices | With 100,000, a device has one row in a seal | Merging seals |
| `DECIMAL`, and `sum` of an expression | Rows are read | |
| A join | Reads all blocks, unless the query has a condition on the series or time | Skipping blocks by the values of the other table |

**Missing**

- Nothing shows the `KEEP` of a table: no `SHOW`, and not in `pg_catalog`.
- `EXPLAIN` does not say how many blocks were read, skipped or answered from the seal, nor
  which way aggregates were calculated.
- A table that gets no more rows keeps its old blocks on disk. They are left out of every
  result. Nothing deletes by age without a seal.
- Recent rows that are too old are not deleted until they are sealed.
- `SET NOT NULL` and `ADD CHECK` on a table with rows.
- A seal runs before the answer of its commit is sent, so one commit in many is slower.

**Not known**

- **The size on disk differs between runs** of the same rows: 6.5 to 11 MB of segments for 10
  million rows. The reason is not found.
- **Real data.** All measurements are of generated readings, which compress too well.
- 100 million rows, 100,000 devices, and whether 128,000 rows are the right size of a seal.
- How long one seal takes. Over a run, seals cost about a fifth of the speed of adding rows.
- `COPY FROM` into a time series is not tested.
- The simulation has no `KEEP`, and no queries that use the seal or the columns.

## Kept free for later

These are in the format or the catalog now, so that the next step needs no new format.

| What is there | What it is for |
|---|---|
| **A list of series columns** in the catalog, with none or one today | Several series columns, as `SERIES (customer, device, time)` |
| **A format number in each seal** | Another layout of a seal, next to the old ones. For example the least and greatest value of other columns, to skip blocks by them |
| **A byte for the encoding** at the start of each column | New encodings, such as runs of the same value. Old blocks stay readable |
| **The rows of each block in its seal** | Blocks of any size in one table. The size changed from 8,000 to 2,000 without rewriting. Merged seals can be larger |
| **A seal number in every key** | Merging: seals are replaced by a new one in one commit |
| **Blocks know nothing of where they are** | Blocks as objects of their own in S3, for hundreds of GB. Their bytes would be the same. Today the page map has an entry for each 4 KB, which is fine for tens of GB |
| **The floor** in the catalog | Any way of deleting old rows can use it, not only `KEEP` |
| **Field numbers below 1000** | An older version refuses a table that it cannot read, and reads the others |

Not planned, and a decision each time:

| | Why not |
|---|---|
| `UPDATE` and `DELETE` of rows | A seal would have to find and rewrite rows. Deleting one series in a time range is the first thing to add, if wrong data must go |
| A check for duplicates | It needs a key, which costs 20 times the log. A batch ID that the client sends is the first thing to add |
| Indexes on other columns | A condition on another column reads everything in the time range. Use a normal table for what is looked up |
| Rollups that are kept up to date | A cron job with `INSERT ... SELECT` into a normal table does it, and is exact for late rows |
| Settings for chunk sizes, orders and compression | Three decisions, and nothing to tune |
