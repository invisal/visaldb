# Time series tables

A time series table is for rows that only arrive: readings of devices, requests, events, usage.
You add rows and ask questions. You never change a row.

This page says how to use one. For how it works inside, see
[the internals](../../internals/05-timeseries.md).

Examples for real cases:

| Example | The case |
|---|---|
| [Sensors](sensors.md) | Devices send a temperature every few seconds, and a dashboard shows them |
| [Server metrics](server-metrics.md) | CPU, memory and disk of each host, and which host is silent |
| [API requests](api-requests.md) | One row for each request: how many, how slow, how many errors |
| [Product events](product-events.md) | What users do in an app: signups, purchases, active users |
| [Usage for billing](usage-billing.md) | What each customer used, summed up for an invoice |
| [Vehicles](vehicles.md) | Where each vehicle is now, and where it was |

## When to use one

| Use a time series table | Use a normal table |
|---|---|
| Rows are added and never changed | Rows are updated or deleted one by one |
| Each row has a time | A row is looked up by an id |
| Most questions are about a range of time | The same row must never be there twice |
| There are very many rows | There are few rows |

A time series table takes rows about as fast as a table without a key, is 2 to 30 times
smaller, and answers the questions of a dashboard in milliseconds. It gives up `UPDATE`,
`DELETE`, keys and indexes for that.

## Create one

```sql
CREATE TIMESERIES TABLE readings (
  device_id  BIGINT,
  time       TIMESTAMPTZ,
  temp       REAL,
  humidity   REAL,
  is_open    BOOLEAN,
  SERIES (device_id, time)
) KEEP 30 DAYS;
```

There are three things to decide.

| | What it is | How to choose |
|---|---|---|
| **`SERIES (a, time)`** | What a row belongs to, and its time | The first column is what most questions have in `WHERE` or `GROUP BY`: the device, the host, the customer. It is a whole number, `TEXT` or `UUID`. `SERIES (time)` alone is right when all rows are one stream |
| **The columns** | Up to 16 | Whole numbers, `REAL`, `BOOLEAN`, `TIMESTAMPTZ`, `DATE`, `UUID`, `TEXT` of up to 255 characters, `DECIMAL`. No `JSON` |
| **`KEEP`** | How long rows are kept | `KEEP 30 DAYS`, `KEEP 6 MONTHS`, `KEEP 2 YEARS`. Without it, forever |

There is nothing else to set: no partitions, no compression, no indexes.

## Add rows

```sql
INSERT INTO readings (device_id, temp, humidity, is_open) VALUES (7, 21.5, 40, false);

INSERT INTO readings VALUES
  (7, now() - interval '20 seconds', 21.5, 40, false),
  (8, now() - interval '20 seconds', 19.0, 55, true),
  (7, now() - interval '10 seconds', 21.6, 40, false);
```

- **Without a time, a row gets the current one.**
- **Send many rows in one statement.** A thousand rows in one `INSERT` are far faster than a
  thousand statements. `COPY readings FROM STDIN` works too, and is the fastest.
- **Rows can come late**, and in any order.
- **A row that is sent twice is stored twice.** Nothing checks for that. If a client may send a
  batch again, give each row an id and count with `count(DISTINCT id)`, see
  [usage for billing](usage-billing.md).
- **A row that is older than `KEEP` is refused.**

## Ask questions

All of `SELECT` works. These are the usual shapes.

One device over a range of time:

```sql
SELECT count(*), avg(temp), min(temp), max(temp)
FROM readings
WHERE device_id = 7 AND time > now() - interval '1 day';
```

The same for each hour, as a chart needs it:

```sql
SELECT time_bucket('1 hour', time) AS hour, avg(temp)
FROM readings
WHERE device_id = 7 AND time > now() - interval '1 day'
GROUP BY hour
ORDER BY hour;
```

All devices at once:

```sql
SELECT device_id, avg(temp), max(temp)
FROM readings
WHERE time > now() - interval '1 hour'
GROUP BY device_id;
```

What each device says now:

```sql
SELECT DISTINCT ON (device_id) device_id, time, temp
FROM readings
ORDER BY device_id, time DESC;
```

Only the rows with a value over a limit:

```sql
SELECT count(*)
FROM readings
WHERE time > now() - interval '1 day' AND temp > 25;
```

`time_bucket('15 minutes', time)` cuts time into pieces of any width. `date_trunc('day', time)`
cuts it to the hour, day, week, month or year.

## What makes a question fast

Every question gives the right answer. Some are answered from the columns without building a
row, and those are 10 to 100 times faster.

| Fast | Slower, and still right |
|---|---|
| `WHERE` on the time and on the first column of `SERIES` | No range of time: everything is read |
| More conditions on numbers, with `AND`: `temp > 25` | `OR`, or a calculation: `temp * 2 > 50` |
| `GROUP BY` the first column of `SERIES`, `time_bucket` or `date_trunc` | `GROUP BY` another column |
| `count`, `sum`, `avg`, `min`, `max` of a column of whole numbers or `REAL` | Of a calculation: `sum(price * amount)`. Of a `DECIMAL`. `count(DISTINCT x)` |
| `DISTINCT ON` the first column of `SERIES`, with `ORDER BY` it and `time DESC` | The first row of each, and not the last |
| One table | A join |

Three rules cover most of it:

1. **Always give a range of time.** Blocks outside of it are not read at all.
2. **Put what you filter by first in `SERIES`.**
3. **Store what you sum as a number of its own.** A column `total` is summed fast, and
   `price * amount` is not.

## Keep rows for a time

```sql
ALTER TABLE readings KEEP 90 DAYS;
```

```sql
ALTER TABLE readings KEEP FOREVER;
```

Rows that are too old are gone for every question from that moment on. Their space is freed
later, as new rows arrive.

## Change the table later

```sql
ALTER TABLE readings ADD COLUMN battery REAL;
```

```sql
ALTER TABLE readings RENAME COLUMN is_open TO door_open;
```

A new column is `NULL` in the rows from before, or has its default. A column cannot be dropped,
and its type cannot be changed, once the table has rows.

## What is refused

Each error says what to do instead.

```sql error
UPDATE readings SET temp = 20 WHERE device_id = 7;
```

```sql error
DELETE FROM readings WHERE device_id = 7;
```

```sql error
CREATE INDEX readings_temp ON readings (temp);
```

| Not there | Do this |
|---|---|
| `UPDATE` | Add a new row with the right value. Take the last row of each, or leave the wrong one out in the question |
| `DELETE` | `KEEP` removes old rows. `DROP TABLE` removes all |
| `PRIMARY KEY`, `UNIQUE` | Rows are not compared. Count with `count(DISTINCT id)` if rows can come twice |
| Indexes | The table is in the order of `SERIES`. For other lookups, use a normal table |
| Foreign keys, triggers | A join with a normal table works: `JOIN devices d ON d.id = r.device_id` |
| `JSON` | A column for each value that is asked for |

## With normal tables

A time series table can be joined with any table. What is known about a device is in a normal
table, and what it measured in the time series.

```sql
CREATE TABLE devices (id BIGINT PRIMARY KEY, room TEXT NOT NULL);

INSERT INTO devices VALUES (7, 'kitchen'), (8, 'cellar');

SELECT d.room, time_bucket('1 hour', r.time) AS hour, avg(r.temp)
FROM readings r JOIN devices d ON d.id = r.device_id
WHERE r.time > now() - interval '1 day'
GROUP BY d.room, hour;
```

## Branches and restore

They work as for every table. A branch has the readings of the moment it was made, and adding
rows to one does not change the other. A restore to a commit has the rows of that commit, also
those that `KEEP` removed since.

## What to expect

Measured with real data on one computer. See
[the numbers](../../internals/05-timeseries.md#against-timescaledb).

| | |
|---|---|
| Size of a row | 10 to 14 bytes for real readings with 5 to 8 values. A normal table takes 30 and more |
| Adding rows | Over 100,000 rows in a second, in statements of 1,000 rows |
| One device over a day | 2 to 9 ms |
| All devices over a week, by hour | 10 to 25 ms for 2 to 3 million rows |
| The last row of each device | 20 to 30 ms |
