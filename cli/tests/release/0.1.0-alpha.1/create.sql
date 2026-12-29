CREATE TABLE people (
  id SERIAL PRIMARY KEY,
  name VARCHAR(40) NOT NULL,
  email TEXT UNIQUE,
  age SMALLINT CHECK (age >= 0 AND age < 150),
  balance DECIMAL(12, 2) DEFAULT 0,
  joined TIMESTAMPTZ DEFAULT '2026-01-01 00:00:00+00',
  born DATE,
  profile JSONB,
  code UUID,
  active BOOLEAN DEFAULT true,
  ratio DOUBLE PRECISION,
  picture BYTEA,
  CONSTRAINT name_is_trimmed CHECK (name = btrim(name) AND length(name) > 0),
  CONSTRAINT email_has_at CHECK (email IS NULL OR strpos(email, '@') > 1)
);
CREATE INDEX people_lower_name ON people ((lower(name)));
CREATE INDEX people_initial ON people ((upper(left(name, 1))), age DESC);
CREATE INDEX people_domain ON people ((substr(email, strpos(email, '@') + 1)))
  WHERE email IS NOT NULL AND active;
CREATE INDEX people_kind ON people
  ((CASE WHEN age < 18 THEN 'minor' WHEN age < 65 THEN 'adult' ELSE 'senior' END));
CREATE INDEX people_city ON people ((profile ->> 'city'));
CREATE INDEX people_month ON people ((date_trunc('month', joined)));
CREATE INDEX people_mixed ON people
  ((abs(age - 40) * 3 % 7), (coalesce(nullif(email, ''), 'none') || '/' || concat_ws('-', name, age)));
CREATE INDEX people_words ON people ((replace(rtrim(ltrim(name, 'A'), 'a'), ' ', '_')), (right(name, 2)));
CREATE INDEX people_numbers ON people
  ((round(balance, 1)), (floor(ratio)), (greatest(age, 18)), (power(age, 2)), (mod(age, 7)));
CREATE INDEX people_times ON people
  ((extract(year FROM joined)), (date_part('doy', born)), (to_char(joined, 'YYYY-MM Mon FMDay')));
CREATE INDEX people_texts ON people
  ((md5(name)), (lpad(initcap(name), 14, '.')), (split_part(email, '@', 2)), (reverse(name)))
  WHERE trunc(balance) >= 0 OR sqrt(age) > 2;
ALTER TABLE people ADD CONSTRAINT balance_in_cents CHECK (balance = round(balance, 2));
CREATE UNIQUE INDEX people_code ON people (code) WHERE code IS NOT NULL;
CREATE INDEX people_search ON people USING gin (to_tsvector('english', name));

CREATE TABLE orders (
  id INT PRIMARY KEY,
  person INT NOT NULL REFERENCES people (id) ON DELETE CASCADE,
  total DECIMAL(10, 2) NOT NULL CHECK (total >= 0),
  note TEXT,
  "changedAt" TIMESTAMPTZ,
  changes INT DEFAULT 0
);
CREATE INDEX orders_person ON orders (person, total DESC);
-- A name without quotes is stored in lower case, and one in quotes as it is written.
CREATE INDEX Orders_Changed ON Orders ("changedAt", ID);
CREATE INDEX orders_large ON orders ((total > 100), (octet_length(note))) WHERE note IS NOT NULL;

CREATE VIEW spenders AS
  SELECT p.name, count(*) AS orders, sum(o.total) AS total
  FROM people p JOIN orders o ON o.person = p.id
  GROUP BY p.name HAVING sum(o.total) > 50;

CREATE FUNCTION count_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.total > 1000 THEN
    RAISE EXCEPTION 'order % is too large', NEW.id USING ERRCODE = 'check_violation';
  END IF;
  NEW.changes := OLD.changes + 1;
  NEW.note := upper(NEW.note);
  RETURN NEW;
END $$;
CREATE TRIGGER orders_change BEFORE UPDATE OF total ON orders FOR EACH ROW
  WHEN (NEW.total IS DISTINCT FROM OLD.total AND OLD.note NOT LIKE 'fixed%')
  EXECUTE FUNCTION count_change();

CREATE SEQUENCE tickets_id_seq START WITH 1 INCREMENT BY 1;
CREATE TABLE tickets (id BIGINT PRIMARY KEY, title TEXT);
ALTER SEQUENCE tickets_id_seq OWNED BY tickets.id;
ALTER TABLE tickets ALTER COLUMN id SET DEFAULT nextval('tickets_id_seq'::regclass);

CREATE TIMESERIES TABLE readings (
  device_id BIGINT, time TIMESTAMPTZ, temp REAL, ok BOOLEAN,
  SERIES (device_id, time)
);

INSERT INTO people (name, email, age, balance, joined, born, profile, code, active, ratio, picture) VALUES
  ('Alice', 'alice@example.com', 30, 120.50, '2026-01-15 08:30:00+00', '1996-02-29', '{"city": "Phnom Penh", "tags": ["a", "b"]}', '11111111-2222-3333-4444-555555555555', true, 0.25, '\x0001ff'),
  ('Bopha', 'bopha@Example.org', 17, -3.10, '2026-02-01 00:00:00+07', '2009-07-04', '{"city": "Siem Reap"}', NULL, true, 1e10, NULL),
  ('carl van Der', NULL, 70, 0, '2026-02-28 23:59:59.999999+00', NULL, NULL, 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee', false, -0.5, ''),
  ('Élise', 'elise@example.com', 64, 99999.99, '2025-12-31 17:00:00-07', '1962-12-31', '{"city": null, "n": 1.5}', NULL, false, NULL, NULL),
  ('Anna', 'anna@example.com', 0, 7, '2026-01-31 12:00:00+00', '2026-01-01', '{"city": "Phnom Penh"}', NULL, true, 3, NULL);
INSERT INTO people (name) VALUES ('Running cats');

INSERT INTO orders (id, person, total, note) VALUES
  (1, 1, 60.00, 'first'), (2, 1, 150.25, 'second'), (3, 2, 20.00, NULL),
  (4, 3, 500.00, 'fixed price'), (5, 5, 51.00, 'été');
UPDATE orders SET total = total + 1 WHERE id IN (1, 4);
UPDATE orders SET total = total * 2 WHERE id = 5;
DELETE FROM people WHERE name = 'Bopha';

INSERT INTO tickets (title) VALUES ('one'), ('two');
SELECT setval('tickets_id_seq', 41, true);
INSERT INTO tickets (title) VALUES ('three');

INSERT INTO readings (device_id, time, temp, ok) VALUES
  (1, '2026-03-01 00:00:00+00', 20.5, true), (1, '2026-03-01 00:01:00+00', 21, true),
  (1, '2026-03-01 00:16:00+00', -3.25, false), (2, '2026-03-01 00:00:30+00', 99, NULL),
  (2, '2026-03-02 12:00:00+00', 0, true);

-- Columns that are added when there are rows. Those rows are not written again: they get the
-- default of that moment, and another default later is only for new rows. Only a random UUID
-- writes them again.
ALTER TABLE orders ADD COLUMN seen TIMESTAMPTZ NOT NULL DEFAULT now(), ADD COLUMN stars INT DEFAULT 3;
ALTER TABLE orders ALTER COLUMN stars SET DEFAULT 4;
CREATE INDEX orders_stars ON orders (stars);
ALTER TABLE tickets ADD COLUMN code UUID NOT NULL DEFAULT gen_random_uuid();
