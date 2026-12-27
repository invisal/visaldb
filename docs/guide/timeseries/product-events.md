# Product events

An app sends an event for what a user does: signed up, opened a page, bought something. The
questions are: how many of each, how many users were active, and how many of those who signed
up also bought.

## The table

```sql
CREATE TIMESERIES TABLE events (
  name      TEXT,
  time      TIMESTAMPTZ,
  user_id   BIGINT,
  session   UUID,
  platform  TEXT,
  cents     BIGINT,
  SERIES (name, time)
) KEEP 13 MONTHS;
```

| Choice | Why |
|---|---|
| `SERIES (name, time)` | Questions are about one kind of event: all signups, all purchases. There are a few dozen names |
| `cents BIGINT` | Money as a whole number is exact, and is summed fast. `NULL` for events without money |
| `platform TEXT` | A few different values, `ios`, `android`, `web`, take almost no space |
| `KEEP 13 MONTHS` | To compare a month with the same one of the year before |

Not `SERIES (user_id, time)`: with a million users, each has a few rows, and "all signups of a
day" would look at all of them.

## Adding rows

```sql
INSERT INTO events (name, time, user_id, platform, cents) VALUES
  ('signup',   now() - interval '3 days',  1, 'web',     NULL),
  ('signup',   now() - interval '3 days',  2, 'ios',     NULL),
  ('page',     now() - interval '3 days',  1, 'web',     NULL),
  ('purchase', now() - interval '2 days',  1, 'web',     1900),
  ('signup',   now() - interval '1 days',  3, 'android', NULL),
  ('page',     now() - interval '1 days',  2, 'ios',     NULL),
  ('purchase', now() - interval '5 hours', 2, 'ios',     4900),
  ('page',     now() - interval '1 hours', 3, 'android', NULL);
```

## The questions

### Signups of each day

```sql
SELECT date_trunc('day', time) AS day, count(*)
FROM events
WHERE name = 'signup' AND time > now() - interval '30 days'
GROUP BY day
ORDER BY day;
```

### All events of each day, by name

```sql
SELECT date_trunc('day', time) AS day, name, count(*)
FROM events
WHERE time > now() - interval '7 days'
GROUP BY day, name
ORDER BY day, name;
```

### Revenue of each day

```sql
SELECT date_trunc('day', time) AS day, count(*) AS purchases, sum(cents) AS cents
FROM events
WHERE name = 'purchase' AND time > now() - interval '30 days'
GROUP BY day
ORDER BY day;
```

### Large purchases

```sql
SELECT count(*), sum(cents)
FROM events
WHERE name = 'purchase' AND time > now() - interval '30 days' AND cents >= 2000;
```

### Active users of each day

`count(DISTINCT ...)` has to look at each row, so it is slower than a count. For a month of
events that is fine.

```sql
SELECT date_trunc('day', time) AS day, count(DISTINCT user_id) AS users
FROM events
WHERE time > now() - interval '30 days'
GROUP BY day
ORDER BY day;
```

### By platform

```sql
SELECT platform, count(*) AS purchases, sum(cents) AS cents
FROM events
WHERE name = 'purchase' AND time > now() - interval '30 days'
GROUP BY platform;
```

### Of those who signed up this week, how many bought?

```sql
SELECT count(DISTINCT s.user_id) AS signed_up, count(DISTINCT p.user_id) AS bought
FROM events s
LEFT JOIN events p
  ON p.user_id = s.user_id AND p.name = 'purchase' AND p.time >= s.time
WHERE s.name = 'signup' AND s.time > now() - interval '7 days';
```

### When was each kind of event seen last?

Good to notice that an app has stopped sending one of them.

```sql
SELECT DISTINCT ON (name) name, time, platform
FROM events
ORDER BY name, time DESC;
```

## Things to know

- **An event cannot be changed.** A purchase that was refunded is a new event, `refund`, with
  the cents, and the revenue is the sum of one less the sum of the other.
- **An app that sends an event twice** adds it twice. Give each event an id from the app, as a
  `UUID` column, and count with `count(DISTINCT id)` where it matters.
- **Properties that differ from event to event** have no place: there is no `JSON`. Give the
  ones that are asked for a column each. A new one is `ALTER TABLE events ADD COLUMN`.
- **What is known about a user**, such as the plan, is in a normal table `users`, and is joined.
