# Vehicles

Each vehicle of a fleet sends where it is, every few seconds while it drives. A map shows where
each one is now. Later, someone asks where a vehicle was on a day, and who drove too fast.

## The tables

```sql
CREATE TABLE vehicles (
  id     BIGINT PRIMARY KEY,
  plate  TEXT NOT NULL,
  depot  TEXT NOT NULL
);

CREATE TIMESERIES TABLE positions (
  vehicle_id  BIGINT,
  time        TIMESTAMPTZ,
  lat         DOUBLE PRECISION,
  lon         DOUBLE PRECISION,
  speed       REAL,
  heading     SMALLINT,
  meters      INTEGER,
  SERIES (vehicle_id, time)
) KEEP 6 MONTHS;
```

| Choice | Why |
|---|---|
| `SERIES (vehicle_id, time)` | The path of one vehicle, and the last place of each |
| `meters INTEGER` | What it drove since the row before, as the vehicle counts it. Then the distance of a day is a `sum` |
| `heading SMALLINT` | Degrees from 0 to 359 |
| `KEEP 6 MONTHS` | As long as a customer can ask about a delivery |

## Adding rows

```sql
INSERT INTO vehicles VALUES (1, 'B-AB 123', 'north'), (2, 'B-CD 456', 'south');

INSERT INTO positions VALUES
  (1, now() - interval '50 minutes', 52.5200, 13.4050, 0,   0,   0),
  (1, now() - interval '40 minutes', 52.5310, 13.3900, 48,  315, 1600),
  (1, now() - interval '30 minutes', 52.5480, 13.3650, 96,  310, 2500),
  (1, now() - interval '20 minutes', 52.5600, 13.3400, 52,  300, 2100),
  (2, now() - interval '20 minutes', 52.4800, 13.4300, 30,  180, 0),
  (2, now() - interval '10 minutes', 52.4700, 13.4310, 35,  178, 1100),
  (1, now() - interval '30 seconds', 52.5610, 13.3390, 0,   300, 150);
```

## The questions

### Where is each vehicle now?

```sql
SELECT DISTINCT ON (vehicle_id) vehicle_id, time, lat, lon, speed
FROM positions
ORDER BY vehicle_id, time DESC;
```

This is what the map asks every few seconds. It stays fast as the table grows.

### With the plate, and only those of one depot

```sql
SELECT v.plate, last.time, last.lat, last.lon
FROM vehicles v
JOIN (
  SELECT DISTINCT ON (vehicle_id) vehicle_id, time, lat, lon
  FROM positions
  ORDER BY vehicle_id, time DESC
) last ON last.vehicle_id = v.id
WHERE v.depot = 'north';
```

### The path of one vehicle

```sql
SELECT time, lat, lon, speed
FROM positions
WHERE vehicle_id = 1 AND time > now() - interval '1 day'
ORDER BY time;
```

### The path with fewer points, for a long time

One point for each five minutes is enough to draw a week.

```sql
SELECT time_bucket('5 minutes', time) AS at, avg(lat) AS lat, avg(lon) AS lon, max(speed)
FROM positions
WHERE vehicle_id = 1 AND time > now() - interval '7 days'
GROUP BY at
ORDER BY at;
```

### How far did each vehicle drive today?

```sql
SELECT vehicle_id, sum(meters) / 1000.0 AS km
FROM positions
WHERE time > now() - interval '1 day'
GROUP BY vehicle_id;
```

### Who drove too fast?

```sql
SELECT vehicle_id, count(*) AS readings, max(speed)
FROM positions
WHERE time > now() - interval '7 days' AND speed > 90
GROUP BY vehicle_id;
```

### Which vehicles are inside an area?

A box, with the last place of each.

```sql
SELECT vehicle_id, lat, lon
FROM (
  SELECT DISTINCT ON (vehicle_id) vehicle_id, lat, lon
  FROM positions
  ORDER BY vehicle_id, time DESC
) last
WHERE lat BETWEEN 52.55 AND 52.57 AND lon BETWEEN 13.33 AND 13.35;
```

### Which vehicles have not sent anything for an hour?

```sql
SELECT vehicle_id, max(time) AS last_seen
FROM positions
GROUP BY vehicle_id
HAVING max(time) < now() - interval '1 hour';
```

## Things to know

- **There are no functions for distances or shapes.** A box is two `BETWEEN`. Let the vehicle
  count its meters, or calculate a distance in the app.
- **Who was in an area during some time** looks at every row of that time. Keep the time
  short, or keep the cell of a grid as a column and ask for that.
- **A vehicle that stands still** can send less often. Rows can come in any rhythm.
