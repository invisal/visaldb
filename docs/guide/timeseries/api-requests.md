# API requests

A server writes one row for each request that it answered: the route, the status, how long it
took. The questions are: how much traffic is there, how slow is it, and what fails.

## The table

```sql
CREATE TIMESERIES TABLE requests (
  route    TEXT,
  time     TIMESTAMPTZ,
  method   TEXT,
  status   SMALLINT,
  ms       INTEGER,
  bytes    BIGINT,
  user_id  BIGINT,
  SERIES (route, time)
) KEEP 14 DAYS;
```

| Choice | Why |
|---|---|
| `SERIES (route, time)` | Most questions are about one route, or compare routes. Use the pattern, `/users/:id`, and not the path with the id in it: a few hundred routes, not millions |
| `ms INTEGER` | Whole milliseconds are exact enough, and smaller than a `REAL` |
| `status SMALLINT` | So that `status >= 500` is a comparison of numbers |
| `KEEP 14 DAYS` | Requests are many. Two weeks are enough to compare with the week before |

## Adding rows

The server collects rows in memory and sends them once a second, in one statement. One
`INSERT` for each request would slow the requests down.

```sql
INSERT INTO requests VALUES
  ('/users/:id', now() - interval '50 minutes', 'GET',  200, 12,  840,  1),
  ('/users/:id', now() - interval '40 minutes', 'GET',  200, 15,  910,  2),
  ('/orders',    now() - interval '40 minutes', 'POST', 201, 85,  120,  1),
  ('/orders',    now() - interval '30 minutes', 'POST', 500, 2300, 60,  2),
  ('/orders',    now() - interval '20 minutes', 'POST', 201, 95,  120,  3),
  ('/search',    now() - interval '10 minutes', 'GET',  200, 640, 15200, 3),
  ('/users/:id', now() - interval '5 minutes',  'GET',  404, 4,   80,   4),
  ('/orders',    now() - interval '1 minutes',  'POST', 503, 30000, 0,  1);
```

## The questions

### Requests in each minute

```sql
SELECT time_bucket('1 minute', time) AS minute, count(*)
FROM requests
WHERE time > now() - interval '1 hour'
GROUP BY minute
ORDER BY minute;
```

### How slow is each route?

```sql
SELECT route, count(*), avg(ms), max(ms)
FROM requests
WHERE time > now() - interval '1 hour'
GROUP BY route
ORDER BY avg(ms) DESC;
```

### How many are slower than half a second?

There is no percentile. "How many requests were slower than a limit" says nearly the same,
and is fast.

```sql
SELECT route, count(*) AS slow
FROM requests
WHERE time > now() - interval '1 hour' AND ms > 500
GROUP BY route;
```

### Errors of each route

```sql
SELECT route, count(*) AS errors
FROM requests
WHERE time > now() - interval '1 hour' AND status >= 500
GROUP BY route
ORDER BY errors DESC;
```

### The share of errors

All in one question. It reads rows, so it is slower than the two above together, and fine for
an hour of requests.

```sql
SELECT route,
       count(*) AS requests,
       sum(CASE WHEN status >= 500 THEN 1 ELSE 0 END) AS errors
FROM requests
WHERE time > now() - interval '1 hour'
GROUP BY route;
```

### One route over a day

```sql
SELECT time_bucket('15 minutes', time) AS at, count(*), avg(ms), max(ms)
FROM requests
WHERE route = '/orders' AND time > now() - interval '1 day'
GROUP BY at
ORDER BY at;
```

### The last failures, to look at them

```sql
SELECT time, route, method, status, ms, user_id
FROM requests
WHERE time > now() - interval '1 hour' AND status >= 500
ORDER BY time DESC
LIMIT 20;
```

### What did one user do?

`user_id` is not the first column of `SERIES`, so every row of the range is looked at. Keep the
range short.

```sql
SELECT time, route, status, ms
FROM requests
WHERE user_id = 1 AND time > now() - interval '1 hour'
ORDER BY time;
```

## Things to know

- **Do not store the path with ids in it** as the route. Each different text is a series of
  its own, and millions of them with a few rows each are slow and large.
- **A long text does not fit.** A text has up to 255 characters. Keep the message of an error
  in a normal table or a log, and its code here.
- **If "what did one user do" is the main question**, make a second table with
  `SERIES (user_id, time)` and write each row to both. Both are small.
