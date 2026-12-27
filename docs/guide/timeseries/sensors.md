# Sensors

Devices in rooms send a temperature, a humidity and whether a door is open, every few seconds.
A dashboard shows each room, and someone wants to know when a room gets too warm.

## The tables

```sql
CREATE TABLE devices (
  id    BIGINT PRIMARY KEY,
  room  TEXT NOT NULL,
  floor INTEGER NOT NULL
);

CREATE TIMESERIES TABLE readings (
  device_id  BIGINT,
  time       TIMESTAMPTZ,
  temp       REAL,
  humidity   REAL,
  is_open    BOOLEAN,
  battery    SMALLINT,
  SERIES (device_id, time)
) KEEP 1 YEARS;
```

| Choice | Why |
|---|---|
| `SERIES (device_id, time)` | Almost every question is about one device, or about each device |
| `devices` is a normal table | A room changes, and a reading never does |
| `KEEP 1 YEARS` | To compare with the same month of the year before, and no longer |
| `battery SMALLINT` | A percentage. A whole number is smaller than a `REAL` |

## Adding rows

A gateway collects the readings and sends them together, every few seconds.

```sql
INSERT INTO devices VALUES (7, 'kitchen', 0), (8, 'cellar', -1), (9, 'office', 1);

INSERT INTO readings VALUES
  (7, now() - interval '3 hours', 21.0, 40, false, 90),
  (8, now() - interval '3 hours', 12.5, 70, false, 55),
  (9, now() - interval '3 hours', 22.5, 35, false, 78),
  (7, now() - interval '2 hours', 24.5, 41, true, 90),
  (8, now() - interval '2 hours', 12.5, 71, false, 55),
  (7, now() - interval '1 hours', 27.5, 43, true, 89),
  (8, now() - interval '1 hours', 12.0, 71, false, 54),
  (7, now() - interval '1 minutes', 26.0, 42, false, 89),
  (8, now() - interval '1 minutes', 12.0, 72, false, 54);
```

## The questions

### What does each device say now?

```sql
SELECT DISTINCT ON (device_id) device_id, time, temp, humidity, is_open
FROM readings
ORDER BY device_id, time DESC;
```

Fast, however many rows there are: older blocks are not read.

### The same, with the room

```sql
SELECT d.room, last.time, last.temp
FROM devices d
JOIN (
  SELECT DISTINCT ON (device_id) device_id, time, temp
  FROM readings
  ORDER BY device_id, time DESC
) last ON last.device_id = d.id
ORDER BY d.room;
```

The inner question finds the last rows, and the join adds the room to a handful of rows.

### One device over a day, for a chart

```sql
SELECT time_bucket('15 minutes', time) AS at, avg(temp), min(temp), max(temp)
FROM readings
WHERE device_id = 7 AND time > now() - interval '1 day'
GROUP BY at
ORDER BY at;
```

### Which devices have not sent anything for ten minutes?

```sql
SELECT device_id, max(time) AS last_seen
FROM readings
GROUP BY device_id
HAVING max(time) < now() - interval '10 minutes';
```

A device that has never sent anything is not found by this. For those, start from `devices`:

```sql
SELECT d.id, d.room
FROM devices d
WHERE NOT EXISTS (
  SELECT 1 FROM readings r
  WHERE r.device_id = d.id AND r.time > now() - interval '10 minutes'
);
```

### How often was it too warm today, for each device?

```sql
SELECT device_id, count(*) AS readings, max(temp)
FROM readings
WHERE time > now() - interval '1 day' AND temp > 25
GROUP BY device_id;
```

### How long was a door open?

A reading every 10 seconds that says "open" stands for 10 seconds. So count them.

```sql
SELECT device_id, count(*) * 10 AS seconds_open
FROM readings
WHERE time > now() - interval '1 day' AND is_open
GROUP BY device_id;
```

### The warmest and the coldest of each day

```sql
SELECT date_trunc('day', time) AS day, device_id, min(temp), max(temp)
FROM readings
WHERE time > now() - interval '30 days'
GROUP BY day, device_id
ORDER BY day, device_id;
```

## Things to know

- **A wrong reading stays.** A broken sensor that says 122 degrees cannot be deleted. Leave it
  out in the question: `AND temp BETWEEN -40 AND 60`.
- **A gateway that sends a batch twice adds it twice.** For averages that matters little. If it
  does matter, see [usage for billing](usage-billing.md).
- **Per room and not per device** is a join, and slower. For a dashboard of rooms that many
  people watch, put the room into the readings too, as a column.
