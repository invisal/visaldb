//! Tables that are time series: `CREATE TIMESERIES TABLE`.

use super::*;

const READINGS: &str = "CREATE TIMESERIES TABLE readings (
       device_id BIGINT, time TIMESTAMPTZ, temp REAL, is_open BOOLEAN,
       SERIES (device_id, time))";

fn readings() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        READINGS,
        "INSERT INTO readings VALUES
           (7, '2024-08-15 10:00+00', 21.5, false), (8, '2024-08-15 10:00+00', 19, true),
           (7, '2024-08-15 10:20+00', 21.75, false), (7, '2024-08-15 11:10+00', 22, NULL)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

fn all(db: &Db, statements: &[&str]) {
    for sql in statements {
        run(db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

#[test]
fn a_time_series_is_read_like_a_table() {
    let db = readings();
    assert_eq!(
        rows(
            &db,
            "SELECT device_id, time, temp, is_open FROM readings ORDER BY device_id, time"
        ),
        "7|2024-08-15 10:00:00+00|21.5|false, 7|2024-08-15 10:20:00+00|21.75|false, \
         7|2024-08-15 11:10:00+00|22.0|NULL, 8|2024-08-15 10:00:00+00|19.0|true"
    );
    // The hidden number of a row is not a column.
    assert_eq!(
        rows(&db, "SELECT * FROM readings WHERE device_id = 8"),
        "8|2024-08-15 10:00:00+00|19.0|true"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT time_bucket('1 hour', time) AS hour, count(*), max(temp) FROM readings
             WHERE device_id = 7 AND time >= '2024-08-15 10:00+00' GROUP BY hour ORDER BY hour"
        ),
        "2024-08-15 10:00:00+00|2|21.75, 2024-08-15 11:00:00+00|1|22.0"
    );
    all(
        &db,
        &[
            "CREATE TABLE devices (id BIGINT PRIMARY KEY, room TEXT)",
            "INSERT INTO devices VALUES (7, 'kitchen'), (8, 'hall'), (9, 'roof')",
            "CREATE VIEW warm AS SELECT device_id, time FROM readings WHERE temp > 21.6",
        ],
    );
    assert_eq!(
        rows(
            &db,
            "SELECT d.room, count(r.time), avg(r.temp) FROM devices d
             LEFT JOIN readings r ON r.device_id = d.id GROUP BY d.room ORDER BY d.room"
        ),
        "hall|1|19.0, kitchen|3|21.75, roof|0|NULL"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT r.temp FROM readings r JOIN devices d ON d.id = r.device_id
             WHERE d.room = 'hall'"
        ),
        "19.0"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM warm"), "2");
    assert_eq!(
        rows(
            &db,
            "SELECT DISTINCT ON (device_id) device_id, temp FROM readings ORDER BY device_id, time DESC"
        ),
        "7|22.0, 8|19.0"
    );
    check_integrity(&db);
}

#[test]
fn rows_are_only_added() {
    let db = readings();
    // Without a time it is the current one, and the same row can come twice.
    all(
        &db,
        &[
            "INSERT INTO readings (device_id, temp) VALUES (9, 1)",
            "INSERT INTO readings (device_id, temp) VALUES (9, 1)",
            "INSERT INTO readings SELECT device_id + 100, time, temp, is_open FROM readings
             WHERE device_id = 7",
        ],
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*), count(time), max(time) <= now() FROM readings WHERE device_id = 9"
        ),
        "2|2|true"
    );
    assert_eq!(
        rows(&db, "SELECT count(*) FROM readings WHERE device_id = 107"),
        "3"
    );
    assert_eq!(
        rows(
            &db,
            "INSERT INTO readings VALUES (5, '2024-01-01 00:00+00', 1.5, true) RETURNING device_id, temp"
        ),
        "5|1.5"
    );
    for (sql, reason) in [
        ("INSERT INTO readings (temp) VALUES (1)", "device_id"),
        (
            "INSERT INTO readings VALUES (NULL, now(), 1, true)",
            "device_id",
        ),
        ("INSERT INTO readings VALUES (1, NULL, 1, true)", "time"),
        ("INSERT INTO readings VALUES (1, 'soon', 1, true)", ""),
        ("INSERT INTO readings VALUES (1, now(), 'warm', true)", ""),
        (
            "UPDATE readings SET temp = 0",
            "readings is a time series, and its rows cannot be changed",
        ),
        (
            "UPDATE readings SET temp = 0 WHERE device_id = 404",
            "its rows cannot be changed",
        ),
        (
            "UPDATE readings SET temp = 0 WHERE false RETURNING *",
            "its rows cannot be changed",
        ),
        (
            "DELETE FROM readings",
            "readings is a time series, and its rows are only deleted by their age",
        ),
        (
            "DELETE FROM readings WHERE device_id = 404",
            "only deleted by their age",
        ),
        (
            "DELETE FROM readings WHERE false RETURNING *",
            "only deleted by their age",
        ),
        ("EXPLAIN UPDATE readings SET temp = 0", ""),
        ("EXPLAIN DELETE FROM readings", ""),
        (
            "INSERT INTO readings VALUES (1, now(), 1, true) ON CONFLICT DO NOTHING",
            "does not check for duplicates",
        ),
        (
            "INSERT INTO readings VALUES (1, now(), 1, true)
             ON CONFLICT (device_id, time) DO UPDATE SET temp = 2",
            "does not check for duplicates",
        ),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(reason), "{sql}: {found}");
    }
    assert_eq!(
        rows(&db, "SELECT count(*), count(temp) FROM readings"),
        "10|10"
    );
    check_integrity(&db);
}

/// The same for a time series without rows, as no result may depend on what is stored.
#[test]
fn rows_of_an_empty_time_series_cannot_change_either() {
    let db = Database::new(MemoryStore::new());
    run(&db, READINGS).unwrap();
    assert!(error(&db, "UPDATE readings SET temp = 0").contains("cannot be changed"));
    assert!(error(&db, "DELETE FROM readings").contains("only deleted by their age"));
}

#[test]
fn the_ways_to_write_a_time_series() {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            "create timeseries table a (time timestamptz, n int, series (time))",
            "CREATE TIMESERIES TABLE b (SERIES (site, at), site TEXT, at TIMESTAMPTZ)",
            "CREATE  /* a */ TIMESERIES -- b\n TABLE c (\"Site\" UUID, SERIES(\"Site\",\"At\") , \"At\" TIMESTAMPTZ(3));",
            "CREATE TIMESERIES TABLE IF NOT EXISTS d (
               series SMALLINT NOT NULL, time TIMESTAMPTZ DEFAULT '2024-01-01 00:00+00', keep INT,
               price DECIMAL(12, 4), day DATE, id UUID DEFAULT gen_random_uuid(),
               name VARCHAR(20) CHECK (name <> ''),
               CONSTRAINT cheap CHECK (price < 100),
               SERIES (series, time)
             )",
            "CREATE TIMESERIES TABLE IF NOT EXISTS d (time TIMESTAMPTZ, SERIES (time))",
            "CREATE TIMESERIES TABLE public.e (time TIMESTAMPTZ NOT NULL, SERIES (TIME))",
            // The words mean nothing in other places.
            "CREATE TABLE timeseries (series INT, keep INT)",
            "CREATE TABLE f (timeseries INT, series INT, PRIMARY KEY (series))",
            "INSERT INTO a (n) VALUES (1)",
            "INSERT INTO b (site) VALUES ('x')",
            "INSERT INTO c VALUES ('6e1b0f0a-6f0e-4c0b-9d45-0d2f3f7a9c11', '2024-01-01 00:00:00.1239+00')",
            "INSERT INTO d (series, price, name) VALUES (1, 1.23456, 'a')",
            "INSERT INTO e VALUES (DEFAULT)",
        ],
    );
    assert_eq!(rows(&db, "SELECT n, time <= now() FROM a"), "1|true");
    assert_eq!(
        rows(&db, "SELECT \"At\" FROM c"),
        "2024-01-01 00:00:00.124+00"
    );
    assert_eq!(
        rows(&db, "SELECT series, time, price, keep FROM d"),
        "1|2024-01-01 00:00:00+00|1.2346|NULL"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM e WHERE time <= now()"), "1");
    for (sql, reason) in [
        ("INSERT INTO a (time) VALUES (NULL)", "time"),
        ("INSERT INTO b (at) VALUES (now())", "site"),
        ("INSERT INTO d (series, price) VALUES (1, 100)", "cheap"),
        ("INSERT INTO d (series, name) VALUES (1, '')", ""),
        ("INSERT INTO d (price) VALUES (1)", "series"),
        // It is a table.
        ("CREATE TABLE a (n INT)", "exists"),
        (
            "CREATE TIMESERIES TABLE f (time TIMESTAMPTZ, SERIES (time))",
            "exists",
        ),
        ("CREATE VIEW a AS SELECT 1", "exists"),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(reason), "{sql}: {found}");
    }
    check_integrity(&db);
}

#[test]
fn what_a_time_series_cannot_be() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE devices (id BIGINT PRIMARY KEY)").unwrap();
    let needs = "a time series needs SERIES";
    let duplicates = "does not check for duplicates";
    let many = (0..16).map(|n| format!("c{n} INT, "));
    let many = format!(
        "CREATE TIMESERIES TABLE t ({}time TIMESTAMPTZ, SERIES (time))",
        many.collect::<String>()
    );
    for (sql, reason) in [
        ("CREATE TIMESERIES TABLE t (time TIMESTAMPTZ)", needs),
        ("CREATE TIMESERIES TABLE t (series TIMESTAMPTZ)", needs),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time), SERIES (time))",
            needs,
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES ())",
            needs,
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time,))",
            needs,
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time DESC))",
            needs,
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (lower(time)))",
            needs,
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time) DEFERRABLE)",
            needs,
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES ('time'))",
            needs,
        ),
        ("CREATE TIMESERIES TABLE t", needs),
        ("CREATE TIMESERIES TABLE t (SERIES (time))", ""),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time)",
            "does not end",
        ),
        (
            "CREATE TIMESERIES t (time TIMESTAMPTZ, SERIES (time))",
            "after CREATE TIMESERIES comes TABLE",
        ),
        (
            "CREATE TIMESERIES VIEW t AS SELECT 1",
            "after CREATE TIMESERIES comes TABLE",
        ),
        (
            "CREATE TIMESERIES INDEX t ON devices (id)",
            "after CREATE TIMESERIES comes TABLE",
        ),
        ("CREATE TIMESERIES", "after CREATE TIMESERIES comes TABLE"),
        (
            "CREATE TEMP TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time))",
            "",
        ),
        (
            "CREATE TIMESERIES TEMP TABLE t (time TIMESTAMPTZ, SERIES (time))",
            "",
        ),
        ("CREATE TIMESERIES TABLE t AS SELECT now() AS time", needs),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time)) AS SELECT now()",
            "",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time)) WITH (fillfactor = 70)",
            "",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time)) KEEP 30 DAYS",
            "KEEP",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time)) keep 1 year;",
            "KEEP",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time)) FOREVER",
            "",
        ),
        // The columns of SERIES.
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (at))",
            "column \"at\" not found",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (a, time))",
            "column \"a\" not found",
        ),
        (
            "CREATE TIMESERIES TABLE t (a INT, time TIMESTAMPTZ, SERIES (time, a))",
            "\"a\" must be a TIMESTAMPTZ",
        ),
        (
            "CREATE TIMESERIES TABLE t (a INT, day DATE, SERIES (a, day))",
            "\"day\" must be a TIMESTAMPTZ",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, SERIES (time, time))",
            "must be an integer, a TEXT or a UUID",
        ),
        (
            "CREATE TIMESERIES TABLE t (a REAL, time TIMESTAMPTZ, SERIES (a, time))",
            "must be an integer, a TEXT or a UUID",
        ),
        (
            "CREATE TIMESERIES TABLE t (a BOOLEAN, time TIMESTAMPTZ, SERIES (a, time))",
            "must be an integer, a TEXT or a UUID",
        ),
        (
            "CREATE TIMESERIES TABLE t (a INT, b INT, time TIMESTAMPTZ, SERIES (a, b, time))",
            "one column before the time",
        ),
        // The types.
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a JSON, SERIES (time))",
            "cannot have JSON, as column \"a\" is. Put it into a table that you join",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a JSONB, SERIES (time))",
            "cannot have JSONB",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a BYTEA, SERIES (time))",
            "cannot have BLOB",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a CHAR(3), SERIES (time))",
            "Use TEXT",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a TIMESTAMP, SERIES (time))",
            "Use TIMESTAMPTZ",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMP, SERIES (time))",
            "Use TIMESTAMPTZ",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a DECIMAL, SERIES (time))",
            "Say how many digits, 18 at most",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a DECIMAL(19, 2), SERIES (time))",
            "18 at most",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a INT[], SERIES (time))",
            "",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a SERIAL, SERIES (time))",
            "cannot give numbers to its rows, as column \"a\" wants",
        ),
        (
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, a BIGINT GENERATED ALWAYS AS IDENTITY, SERIES (time))",
            "",
        ),
        (&many, "can have 16 columns, not 17"),
        // Keys.
        (
            "CREATE TIMESERIES TABLE t (a INT PRIMARY KEY, time TIMESTAMPTZ, SERIES (time))",
            duplicates,
        ),
        (
            "CREATE TIMESERIES TABLE t (a INT, time TIMESTAMPTZ, SERIES (time), PRIMARY KEY (a, time))",
            duplicates,
        ),
        (
            "CREATE TIMESERIES TABLE t (a INT UNIQUE, time TIMESTAMPTZ, SERIES (time))",
            duplicates,
        ),
        (
            "CREATE TIMESERIES TABLE t (a INT, time TIMESTAMPTZ, UNIQUE (a, time), SERIES (a, time))",
            duplicates,
        ),
        (
            "CREATE TIMESERIES TABLE t (a BIGINT REFERENCES devices, time TIMESTAMPTZ, SERIES (time))",
            "cannot have a foreign key",
        ),
        (
            "CREATE TIMESERIES TABLE t (a BIGINT, time TIMESTAMPTZ, SERIES (time), FOREIGN KEY (a) REFERENCES devices (id))",
            "cannot have a foreign key",
        ),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(reason), "{sql}: {found}");
    }
    assert_eq!(error(&db, "SELECT * FROM t"), "table \"t\" not found");
    check_integrity(&db);
}

#[test]
fn what_a_time_series_cannot_get_later() {
    let db = readings();
    all(
        &db,
        &[
            "CREATE TABLE devices (id BIGINT PRIMARY KEY, reading BIGINT)",
            "CREATE FUNCTION log() RETURNS trigger AS $$ BEGIN RETURN NEW; END $$ LANGUAGE plpgsql",
            "CREATE SEQUENCE numbers",
        ],
    );
    let duplicates = "does not check for duplicates";
    for (sql, reason) in [
        (
            "CREATE INDEX by_temp ON readings (temp)",
            "readings is a time series, which cannot have an index",
        ),
        (
            "CREATE INDEX by_hour ON readings (date_trunc('hour', time))",
            "cannot have an index",
        ),
        (
            "CREATE INDEX open ON readings (time) WHERE is_open",
            "cannot have an index",
        ),
        (
            "CREATE UNIQUE INDEX once ON readings (device_id, time)",
            duplicates,
        ),
        (
            "ALTER TABLE readings ADD PRIMARY KEY (device_id, time)",
            duplicates,
        ),
        (
            "ALTER TABLE readings ADD UNIQUE (device_id, time)",
            duplicates,
        ),
        (
            "ALTER TABLE readings ADD CONSTRAINT once UNIQUE (device_id, time)",
            duplicates,
        ),
        (
            "ALTER TABLE readings ADD FOREIGN KEY (device_id) REFERENCES devices (id)",
            "cannot have a foreign key",
        ),
        (
            "ALTER TABLE devices ADD FOREIGN KEY (reading) REFERENCES readings (device_id)",
            "readings is a time series, which cannot be the parent of a foreign key",
        ),
        (
            "ALTER TABLE readings ADD CHECK (temp > 0)",
            "cannot get a check after it was created",
        ),
        (
            "ALTER TABLE readings ADD COLUMN n INT CHECK (n > 0)",
            "cannot get a check after it was created",
        ),
        (
            "ALTER TABLE readings DROP COLUMN temp",
            "cannot drop a column",
        ),
        (
            "ALTER TABLE readings DROP COLUMN IF EXISTS nothing",
            "cannot drop a column",
        ),
        (
            "ALTER TABLE readings ALTER COLUMN temp TYPE DECIMAL(5, 2)",
            "cannot change the type of a column",
        ),
        (
            "ALTER TABLE readings ALTER COLUMN temp SET NOT NULL",
            "cannot change whether a column can be NULL",
        ),
        (
            "ALTER TABLE readings ALTER COLUMN time DROP NOT NULL",
            "cannot change whether a column can be NULL",
        ),
        ("ALTER TABLE readings ADD COLUMN n JSON", "cannot have JSON"),
        (
            "ALTER TABLE readings ADD COLUMN n TIMESTAMP",
            "Use TIMESTAMPTZ",
        ),
        ("ALTER TABLE readings ADD COLUMN n SERIAL", ""),
        ("ALTER TABLE readings ADD COLUMN n INT PRIMARY KEY", ""),
        ("ALTER TABLE readings ADD COLUMN n INT UNIQUE", ""),
        (
            "ALTER TABLE readings ADD COLUMN n BIGINT REFERENCES devices",
            "",
        ),
        // Not even half of it.
        (
            "ALTER TABLE readings ADD COLUMN n INT, DROP COLUMN temp",
            "cannot drop a column",
        ),
        (
            "ALTER TABLE readings ALTER COLUMN device_id ADD GENERATED ALWAYS AS IDENTITY",
            "cannot give numbers to its rows",
        ),
        (
            "ALTER SEQUENCE numbers OWNED BY readings.device_id",
            "cannot give numbers to its rows",
        ),
        (
            "CREATE TRIGGER log AFTER INSERT ON readings FOR EACH ROW EXECUTE FUNCTION log()",
            "readings is a time series, which cannot have a trigger",
        ),
        ("ALTER TABLE readings KEEP 30 DAYS", ""),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(reason), "{sql}: {found}");
    }
    assert_eq!(
        rows(&db, "SELECT * FROM readings WHERE device_id = 8"),
        "8|2024-08-15 10:00:00+00|19.0|true"
    );
    check_integrity(&db);
}

#[test]
fn a_time_series_can_change_what_needs_no_row() {
    let db = readings();
    all(
        &db,
        &[
            "ALTER TABLE readings ADD COLUMN battery SMALLINT DEFAULT 100",
            "ALTER TABLE readings ADD COLUMN IF NOT EXISTS battery SMALLINT",
            "ALTER TABLE readings RENAME COLUMN temp TO celsius",
            "ALTER TABLE readings RENAME COLUMN device_id TO device",
            "ALTER TABLE readings ALTER COLUMN celsius SET DEFAULT 20",
            "ALTER TABLE readings RENAME TO measurements",
            "INSERT INTO measurements (device) VALUES (9)",
        ],
    );
    assert_eq!(
        rows(
            &db,
            "SELECT device, celsius, battery FROM measurements ORDER BY device, time"
        ),
        "7|21.5|100, 7|21.75|100, 7|22.0|100, 8|19.0|100, 9|20.0|100"
    );
    // It is still a time series, with the same columns for the series and the time.
    for (sql, reason) in [
        (
            "UPDATE measurements SET celsius = 0",
            "measurements is a time series",
        ),
        ("INSERT INTO measurements (celsius) VALUES (1)", "device"),
        ("SELECT * FROM readings", "not found"),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(reason), "{sql}: {found}");
    }
    // Up to 16 columns, also when they come later.
    for n in 0..11 {
        run(
            &db,
            &format!("ALTER TABLE measurements ADD COLUMN c{n} INT"),
        )
        .unwrap();
    }
    let found = error(&db, "ALTER TABLE measurements ADD COLUMN one_more INT");
    assert!(found.contains("can have 16 columns, not 17"), "{found}");
    check_integrity(&db);

    all(&db, &["DROP TABLE measurements", READINGS]);
    assert_eq!(rows(&db, "SELECT count(*) FROM readings"), "0");
    check_integrity(&db);
}

#[test]
fn a_check_of_a_time_series_can_be_dropped() {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            "CREATE TIMESERIES TABLE t (time TIMESTAMPTZ, n INT CONSTRAINT positive CHECK (n > 0), SERIES (time))",
            "ALTER TABLE t RENAME CONSTRAINT positive TO more",
        ],
    );
    assert!(error(&db, "INSERT INTO t (n) VALUES (0)").contains("more"));
    all(
        &db,
        &[
            "ALTER TABLE t DROP CONSTRAINT more",
            "INSERT INTO t (n) VALUES (0)",
        ],
    );
    assert_eq!(rows(&db, "SELECT n FROM t"), "0");
}

#[test]
fn texts_of_a_time_series_are_short() {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            "CREATE TIMESERIES TABLE views (site TEXT, time TIMESTAMPTZ, path TEXT, code VARCHAR(3), SERIES (site, time))",
        ],
    );
    let insert = "INSERT INTO views (site, path, code) VALUES (?, ?, ?)";
    let text = |text: String| Value::Text(text);
    let short = || text("a".into());
    // Characters count, not bytes.
    for ok in ["a".repeat(255), "é".repeat(255), String::new()] {
        run_with(&db, insert, &[text(ok.clone()), text(ok), short()]).unwrap();
    }
    for long in ["a".repeat(256), "é".repeat(256)] {
        for values in [
            [text(long.clone()), short(), short()],
            [short(), text(long.clone()), short()],
        ] {
            let found = run_with(&db, insert, &values).unwrap_err().to_string();
            assert!(found.contains("has more than 255 characters"), "{found}");
        }
    }
    let found = run_with(&db, insert, &[short(), short(), text("abcd".into())]).unwrap_err();
    assert!(
        found.to_string().contains("has more than 3 characters"),
        "{found}"
    );
    assert_eq!(
        rows(&db, "SELECT count(*), max(length(path)) FROM views"),
        "3|255"
    );
}

#[test]
fn a_time_series_is_rolled_back_like_a_table() {
    let db = readings();
    let mut connection = db.connect(MAIN_BRANCH);
    for sql in [
        "BEGIN",
        "INSERT INTO readings (device_id) VALUES (1)",
        "CREATE TIMESERIES TABLE other (time TIMESTAMPTZ, SERIES (time))",
        "INSERT INTO other VALUES (now())",
        "ROLLBACK",
    ] {
        wait(connection.execute(sql, &[])).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(rows(&db, "SELECT count(*) FROM readings"), "4");
    assert_eq!(
        error(&db, "SELECT * FROM other"),
        "table \"other\" not found"
    );
    check_integrity(&db);
}
