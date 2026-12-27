# Usage for billing

A service counts what each customer uses: requests, tokens, bytes stored. At the end of the
month, an invoice says how much it was. Here a row that is counted twice is money, so this
example also shows how to be exact.

## The tables

```sql
CREATE TABLE customers (
  id    BIGINT PRIMARY KEY,
  name  TEXT NOT NULL,
  cents_per_thousand BIGINT NOT NULL
);

CREATE TIMESERIES TABLE usage (
  customer_id  BIGINT,
  time         TIMESTAMPTZ,
  meter        TEXT,
  units        BIGINT,
  request_id   UUID,
  SERIES (customer_id, time)
) KEEP 2 YEARS;

CREATE TABLE invoices (
  customer_id  BIGINT NOT NULL,
  month        TIMESTAMPTZ NOT NULL,
  units        BIGINT NOT NULL,
  cents        BIGINT NOT NULL,
  PRIMARY KEY (customer_id, month)
);
```

| Choice | Why |
|---|---|
| `SERIES (customer_id, time)` | An invoice and a usage page are about one customer |
| `units BIGINT` | A whole number is exact, and is summed fast. Not a `REAL`, which rounds |
| `request_id UUID` | The id that the client made for the request. With it, a row that came twice is found |
| `invoices` is a normal table | An invoice is made once, has a key, and is paid or not |
| `KEEP 2 YEARS` | As long as someone may ask about an invoice |

## Adding rows

```sql
INSERT INTO customers VALUES (42, 'Acme', 150), (43, 'Globex', 120);

INSERT INTO usage VALUES
  (42, now() - interval '40 days', 'tokens', 120000, '11111111-1111-1111-1111-111111111101'),
  (42, now() - interval '20 days', 'tokens', 300000, '11111111-1111-1111-1111-111111111102'),
  (42, now() - interval '3 days',  'tokens', 250000, '11111111-1111-1111-1111-111111111103'),
  (42, now() - interval '3 days',  'tokens', 250000, '11111111-1111-1111-1111-111111111103'),
  (42, now() - interval '2 days',  'images', 12,     '11111111-1111-1111-1111-111111111104'),
  (43, now() - interval '2 days',  'tokens', 90000,  '11111111-1111-1111-1111-111111111105'),
  (42, now() - interval '1 hours', 'tokens', 80000,  '11111111-1111-1111-1111-111111111106');
```

The fourth row is the third one again: a client did not get the answer, and sent it once more.

## The questions

### What did one customer use this month?

```sql
SELECT meter, sum(units)
FROM usage
WHERE customer_id = 42 AND time >= date_trunc('month', now())
GROUP BY meter;
```

Only the rows of this customer and this month are read, which is quick. It is right if no row
came twice. For a usage page that is shown often, this is the one.

### One meter for each day, for a chart

```sql
SELECT date_trunc('day', time) AS day, sum(units)
FROM usage
WHERE customer_id = 42 AND meter = 'tokens' AND time > now() - interval '30 days'
GROUP BY day
ORDER BY day;
```

`meter` is not in `SERIES`, so the rows of the customer are read one by one. For one customer
that is few. With one meter only, leave the column out, and the sum is made on the column.

### Who used the most?

```sql
SELECT customer_id, sum(units) AS units
FROM usage
WHERE meter = 'tokens' AND time > now() - interval '30 days'
GROUP BY customer_id
ORDER BY units DESC
LIMIT 10;
```

### Did any row come twice?

```sql
SELECT customer_id, count(*) - count(DISTINCT request_id) AS twice
FROM usage
WHERE time > now() - interval '30 days'
GROUP BY customer_id
HAVING count(*) > count(DISTINCT request_id);
```

### The exact amount, with each request counted once

`DISTINCT ON (request_id)` keeps one row of each request. This reads the rows of the range, so
it is for the invoice, once a month, and not for a page.

```sql
SELECT customer_id, sum(units) AS units
FROM (
  SELECT DISTINCT ON (request_id) customer_id, units
  FROM usage
  WHERE meter = 'tokens' AND time > now() - interval '30 days'
  ORDER BY request_id
) once
GROUP BY customer_id;
```

### Make the invoices

One statement, in one commit. The key of `invoices` makes sure that a month is not billed
twice: running it again fails, and changes nothing.

```sql
INSERT INTO invoices
SELECT once.customer_id, date_trunc('month', now()), sum(once.units),
       sum(once.units) * c.cents_per_thousand / 1000
FROM (
  SELECT DISTINCT ON (request_id) customer_id, units
  FROM usage
  WHERE meter = 'tokens' AND time > now() - interval '30 days'
  ORDER BY request_id
) once
JOIN customers c ON c.id = once.customer_id
GROUP BY once.customer_id, c.cents_per_thousand;
```

```sql
SELECT customer_id, units, cents FROM invoices ORDER BY customer_id;
```

## Things to know

- **Usage that was counted wrongly is corrected with a new row**, with units below zero, and a
  meter or a note that says why. The sum is right then, and what happened can still be seen.
- **Do not make the invoice from a `REAL`.** Sums of `REAL` are not exact. Count in the
  smallest unit, as a whole number.
- **A branch is good for a trial run.** Make a branch, make the invoices there, look at them,
  and delete the branch.
- **Restore keeps what `KEEP` removed.** If someone asks about usage from three years ago, a
  restore to a commit of that time still has the rows.
