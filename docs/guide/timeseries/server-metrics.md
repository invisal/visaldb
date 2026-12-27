# Server metrics

An agent on each host sends its CPU, memory and disk every 15 seconds. The questions are: how
is each host now, how was it over the last day, and which host has stopped.

## The tables

```sql
CREATE TABLE hosts (
  name   TEXT PRIMARY KEY,
  region TEXT NOT NULL,
  role   TEXT NOT NULL
);

CREATE TIMESERIES TABLE metrics (
  host        TEXT,
  time        TIMESTAMPTZ,
  cpu         REAL,
  memory      REAL,
  disk_used   BIGINT,
  disk_total  BIGINT,
  load        REAL,
  SERIES (host, time)
) KEEP 30 DAYS;
```

| Choice | Why |
|---|---|
| `SERIES (host, time)` | A name is fine as the first column. It is stored once for many rows |
| One row with all values | Not one row for each value. A question about CPU reads only that column |
| `cpu` and `memory` from 0 to 100 | A percentage is easy to compare with a limit |
| `KEEP 30 DAYS` | Rows of 15 seconds are for looking closely. For a year, keep an hourly table, see below |

## Adding rows

```sql
INSERT INTO hosts VALUES
  ('web-1', 'eu', 'web'), ('web-2', 'eu', 'web'), ('db-1', 'us', 'database');

INSERT INTO metrics VALUES
  ('web-1', now() - interval '30 minutes', 35.0, 60.5, 40000000000, 100000000000, 0.8),
  ('web-2', now() - interval '30 minutes', 30.0, 58.0, 41000000000, 100000000000, 0.7),
  ('db-1',  now() - interval '30 minutes', 55.0, 81.0, 720000000000, 800000000000, 2.1),
  ('web-1', now() - interval '15 seconds', 92.5, 61.0, 40000000000, 100000000000, 3.9),
  ('db-1',  now() - interval '15 seconds', 57.0, 82.5, 721000000000, 800000000000, 2.2);
```

## The questions

### How is each host now?

```sql
SELECT DISTINCT ON (host) host, time, cpu, memory, load
FROM metrics
ORDER BY host, time DESC;
```

### Which host is silent?

A host that crashed sends nothing, so nothing says that it is down. Its last row is old.

```sql
SELECT host, max(time) AS last_seen
FROM metrics
GROUP BY host
HAVING max(time) < now() - interval '1 minute';
```

### One host over a day, for a chart

```sql
SELECT time_bucket('5 minutes', time) AS at, avg(cpu), max(cpu), avg(memory)
FROM metrics
WHERE host = 'web-1' AND time > now() - interval '1 day'
GROUP BY at
ORDER BY at;
```

### The busiest hosts of the last hour

```sql
SELECT host, avg(cpu) AS cpu, max(load) AS load
FROM metrics
WHERE time > now() - interval '1 hour'
GROUP BY host
ORDER BY cpu DESC
LIMIT 10;
```

### How long was each host over 90 percent?

One row stands for 15 seconds.

```sql
SELECT host, count(*) * 15 AS seconds
FROM metrics
WHERE time > now() - interval '1 day' AND cpu > 90
GROUP BY host;
```

### Which disks are nearly full?

The last row of each host, and then a calculation on a handful of rows.

```sql
SELECT host, disk_used * 100 / disk_total AS percent
FROM (
  SELECT DISTINCT ON (host) host, disk_used, disk_total
  FROM metrics
  ORDER BY host, time DESC
) last
WHERE disk_used * 100 / disk_total > 85;
```

### By region

```sql
SELECT h.region, time_bucket('1 hour', m.time) AS hour, avg(m.cpu)
FROM metrics m JOIN hosts h ON h.name = m.host
WHERE m.time > now() - interval '1 day'
GROUP BY h.region, hour
ORDER BY h.region, hour;
```

## Keep a year, by the hour

Rows of 15 seconds are too many for a year, and nobody looks at one of them after a month. A
normal table keeps one row for each host and hour. A job fills it once an hour.

```sql
CREATE TABLE metrics_hourly (
  host    TEXT NOT NULL,
  hour    TIMESTAMPTZ NOT NULL,
  cpu_avg REAL,
  cpu_max REAL,
  PRIMARY KEY (host, hour)
);

INSERT INTO metrics_hourly
SELECT host, time_bucket('1 hour', time) AS hour, avg(cpu), max(cpu)
FROM metrics
WHERE time >= date_trunc('hour', now()) - interval '1 hour'
  AND time < date_trunc('hour', now())
GROUP BY host, hour
ON CONFLICT (host, hour) DO UPDATE SET cpu_avg = excluded.cpu_avg, cpu_max = excluded.cpu_max;
```

`ON CONFLICT` makes it safe to run the job twice for the same hour.

## Things to know

- **There is no percentile.** For "how bad was it", use `max`, or count the rows over a limit.
- **A value that only grows**, such as bytes sent since the start, is best stored as what was
  added since the row before. Then `sum` is the answer, and a restart of the host changes
  nothing.
- **Labels that differ in every row** do not belong here. A column for the region is fine. A
  column with a request id is an [event](api-requests.md).
