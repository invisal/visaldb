//! Intervals, `date_trunc` and `time_bucket`.

use super::*;
use crate::{relational::Timestamp, rows_read};

fn one(db: &Db, expression: &str) -> String {
    rows(db, &format!("SELECT {expression}"))
}

/// Readings of two devices: every 20 minutes for 3 hours, from 2024-08-15 10:00.
fn readings() -> Db {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE readings (
           device INT, time TIMESTAMPTZ, temp INT, day DATE, local TIMESTAMP,
           PRIMARY KEY (device, time))",
    )
    .unwrap();
    let start = Timestamp::parse("2024-08-15 10:00").unwrap().micros();
    for device in 1..=2 {
        for step in 0..9 {
            let time = Timestamp::new(start + step * 20 * 60 * 1_000_000).unwrap();
            let values = [
                Value::Integer(device),
                Value::Instant(time),
                Value::Integer(device * 100 + step),
                Value::Date(time.into()),
                Value::Timestamp(time),
            ];
            run_with(&db, "INSERT INTO readings VALUES (?, ?, ?, ?, ?)", &values).unwrap();
        }
    }
    db
}

#[test]
fn an_interval_is_added_to_a_time() {
    let db = Database::new(MemoryStore::new());
    for (expression, result) in [
        (
            "TIMESTAMP '2024-01-31 10:00' + INTERVAL '1 month'",
            "2024-02-29 10:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31 10:00' - INTERVAL '1 day'",
            "2024-01-30 10:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31 10:00' - INTERVAL '90 minutes'",
            "2024-01-31 08:30:00",
        ),
        (
            "INTERVAL '1 hour' + TIMESTAMP '2024-01-31 10:00'",
            "2024-01-31 11:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31 10:00' + '1 hour'::interval",
            "2024-01-31 11:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31 10:00' + CAST('1 hour' AS interval)",
            "2024-01-31 11:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31 10:00' + INTERVAL '2' HOUR",
            "2024-01-31 12:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31 10:00' + (INTERVAL '1 day')",
            "2024-02-01 10:00:00",
        ),
        // One after the other, from the left.
        (
            "TIMESTAMP '2024-01-31' + INTERVAL '1 month' + INTERVAL '1 month'",
            "2024-03-29 00:00:00",
        ),
        (
            "TIMESTAMP '2024-01-31' + INTERVAL '1 day' - INTERVAL '1 day'",
            "2024-01-31 00:00:00",
        ),
        (
            "TIMESTAMPTZ '2024-01-31 10:00+02' + INTERVAL '1 day'",
            "2024-02-01 08:00:00+00",
        ),
        // A date gets a time, as in PostgreSQL.
        (
            "DATE '2024-01-31' + INTERVAL '1 hour'",
            "2024-01-31 01:00:00",
        ),
        (
            "DATE '2024-01-31' - INTERVAL '1 day'",
            "2024-01-30 00:00:00",
        ),
        // A text in the statement is a time.
        (
            "'2024-01-31 10:00' + INTERVAL '1 day'",
            "2024-02-01 10:00:00+00",
        ),
        ("CAST(NULL AS TIMESTAMP) + INTERVAL '1 day'", "NULL"),
        ("NULL + INTERVAL '1 day'", "NULL"),
        // In a comparison, and on both sides of it.
        (
            "TIMESTAMP '2024-01-31' + INTERVAL '1 day' = TIMESTAMP '2024-02-01'",
            "true",
        ),
        (
            "TIMESTAMP '2024-02-01' > TIMESTAMP '2024-01-31' + INTERVAL '2 days'",
            "false",
        ),
        (
            "TIMESTAMP '2024-01-31' BETWEEN TIMESTAMP '2024-02-01' - INTERVAL '1 day' \
             AND TIMESTAMP '2024-01-30' + INTERVAL '2 days'",
            "true",
        ),
    ] {
        assert_eq!(one(&db, expression), result, "{expression}");
    }
    let result = run(
        &db,
        "SELECT now() - INTERVAL '1 day' < now(), now() + INTERVAL '1 s' > now()",
    );
    assert_eq!(
        result.unwrap().rows,
        [[Value::Boolean(true), Value::Boolean(true)]]
    );
    let types = run(
        &db,
        "SELECT DATE '2024-01-01' + INTERVAL '1 day', now() - INTERVAL '1 day'",
    );
    assert_eq!(
        types.unwrap().types,
        [Some(Type::Timestamp), Some(Type::Instant)]
    );
}

#[test]
fn a_parameter_next_to_an_interval_is_a_time() {
    let db = Database::new(MemoryStore::new());
    let time = [Value::Instant(
        Timestamp::parse("2024-08-15 10:00").unwrap(),
    )];
    let result = run_with(&db, "SELECT ? + INTERVAL '1 day'", &time).unwrap();
    assert_eq!(show(&result.rows[0][0]), "2024-08-16 10:00:00+00");
    let result = run_with(&db, "SELECT date_trunc('day', ?)", &time).unwrap();
    assert_eq!(show(&result.rows[0][0]), "2024-08-15 00:00:00+00");
    let result = run_with(&db, "SELECT time_bucket('4 hours', ?)", &time).unwrap();
    assert_eq!(show(&result.rows[0][0]), "2024-08-15 08:00:00+00");
}

#[test]
fn a_time_is_cut_to_a_unit() {
    let db = Database::new(MemoryStore::new());
    for (unit, result) in [
        ("microseconds", "2024-08-15 13:47:25.123456"),
        ("milliseconds", "2024-08-15 13:47:25.123"),
        ("second", "2024-08-15 13:47:25"),
        ("minute", "2024-08-15 13:47:00"),
        ("hour", "2024-08-15 13:00:00"),
        ("HOUR", "2024-08-15 13:00:00"),
        ("day", "2024-08-15 00:00:00"),
        ("week", "2024-08-12 00:00:00"),
        ("month", "2024-08-01 00:00:00"),
        ("quarter", "2024-07-01 00:00:00"),
        ("year", "2024-01-01 00:00:00"),
    ] {
        let expression = format!("date_trunc('{unit}', TIMESTAMP '2024-08-15 13:47:25.123456')");
        assert_eq!(one(&db, &expression), result, "{unit}");
    }
    assert_eq!(
        one(&db, "date_trunc('hour', TIMESTAMPTZ '2024-08-15 13:47+01')"),
        "2024-08-15 12:00:00+00"
    );
    assert_eq!(
        one(&db, "date_trunc('month', DATE '2024-08-15')"),
        "2024-08-01 00:00:00"
    );
    assert_eq!(
        one(&db, "pg_catalog.date_trunc('day', '2024-08-15 13:47')"),
        "2024-08-15 00:00:00+00"
    );
    assert_eq!(
        one(&db, "date_trunc('day', CAST(NULL AS TIMESTAMP))"),
        "NULL"
    );
    // Inside another one.
    assert_eq!(
        one(
            &db,
            "date_trunc('day', TIMESTAMP '2024-08-15 13:47' + INTERVAL '11 hours')"
        ),
        "2024-08-16 00:00:00"
    );
    assert_eq!(
        one(
            &db,
            "date_trunc('month', TIMESTAMP '2024-08-15') - INTERVAL '1 day'"
        ),
        "2024-07-31 00:00:00"
    );
}

#[test]
fn a_time_is_put_into_a_bucket() {
    let db = Database::new(MemoryStore::new());
    for (width, result) in [
        ("'1 hour'", "2024-08-15 13:00:00"),
        ("'15 minutes'", "2024-08-15 13:45:00"),
        ("INTERVAL '15 minutes'", "2024-08-15 13:45:00"),
        ("'15 minutes'::interval", "2024-08-15 13:45:00"),
        ("INTERVAL '6' HOUR", "2024-08-15 12:00:00"),
        ("'1 day'", "2024-08-15 00:00:00"),
        ("'1 week'", "2024-08-12 00:00:00"),
        ("'1 month'", "2024-08-01 00:00:00"),
        ("'3 months'", "2024-07-01 00:00:00"),
        ("'1 year'", "2024-01-01 00:00:00"),
    ] {
        let expression = format!("time_bucket({width}, TIMESTAMP '2024-08-15 13:47:25')");
        assert_eq!(one(&db, &expression), result, "{width}");
    }
    assert_eq!(
        one(&db, "time_bucket('1 day', DATE '2024-08-15')"),
        "2024-08-15 00:00:00"
    );
    assert_eq!(
        one(&db, "time_bucket('1 hour', CAST(NULL AS TIMESTAMPTZ))"),
        "NULL"
    );
}

#[test]
fn rows_are_grouped_by_their_bucket() {
    let db = readings();
    assert_eq!(
        rows(
            &db,
            "SELECT time_bucket('1 hour', time) AS hour, count(*), min(temp), max(temp)
             FROM readings WHERE device = 1 GROUP BY hour ORDER BY hour"
        ),
        "2024-08-15 10:00:00+00|3|100|102, 2024-08-15 11:00:00+00|3|103|105, \
         2024-08-15 12:00:00+00|3|106|108"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT device, date_trunc('hour', time), sum(temp) FROM readings
             WHERE time >= '2024-08-15 11:00+00' GROUP BY device, date_trunc('hour', time)
             ORDER BY 1, 2"
        ),
        "1|2024-08-15 11:00:00+00|312, 1|2024-08-15 12:00:00+00|321, \
         2|2024-08-15 11:00:00+00|612, 2|2024-08-15 12:00:00+00|621"
    );
    // The other types of times, and a condition on the bucket.
    assert_eq!(
        rows(
            &db,
            "SELECT time_bucket('90 minutes', local), count(*) FROM readings
             WHERE time_bucket('1 day', day) = TIMESTAMP '2024-08-15' AND device = 2
             GROUP BY 1 ORDER BY 1"
        ),
        "2024-08-15 09:00:00|2, 2024-08-15 10:30:00|4, 2024-08-15 12:00:00|3"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM readings
             WHERE time + INTERVAL '1 hour' > TIMESTAMPTZ '2024-08-15 13:30+00'"
        ),
        "2"
    );
}

/// `now() - interval '1 day'` is known before any row is read, so it is the start of a
/// range of keys like a time that is written out.
#[test]
fn a_time_with_an_interval_is_the_edge_of_a_range() {
    let db = readings();
    let read = |sql: &str| {
        let before = rows_read();
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        rows_read() - before
    };
    let all = read("SELECT * FROM readings WHERE device = 1");
    assert_eq!(all, 9);
    for edge in [
        "TIMESTAMPTZ '2024-08-15 12:00+00'",
        "TIMESTAMPTZ '2024-08-15 13:00+00' - INTERVAL '1 hour'",
        "TIMESTAMPTZ '2024-08-14 12:00+00' + INTERVAL '1 day'",
        "date_trunc('day', TIMESTAMPTZ '2024-08-15 09:00+00') + INTERVAL '12 hours'",
        "time_bucket('12 hours', TIMESTAMPTZ '2024-08-15 20:00+00')",
    ] {
        let sql = format!("SELECT * FROM readings WHERE device = 1 AND time >= {edge}");
        assert_eq!(rows(&db, &sql.replace('*', "count(*)")), "3", "{edge}");
        assert_eq!(read(&sql), 3, "{edge}");
    }
    // The current time too: all rows are older than a day.
    assert_eq!(
        read("SELECT * FROM readings WHERE device = 1 AND time > now() - INTERVAL '1 day'"),
        0
    );
}

#[test]
fn wrong_uses_of_times_are_refused() {
    let db = readings();
    for (sql, reason) in [
        ("SELECT INTERVAL '1 day'", "an interval that is not added"),
        (
            "SELECT INTERVAL '1 day' + INTERVAL '1 day'",
            "an interval that is not added",
        ),
        (
            "SELECT INTERVAL '1 day' - now()",
            "an interval that is not added",
        ),
        (
            "SELECT now() + INTERVAL '1 day' * 2",
            "an interval that is not added",
        ),
        (
            "SELECT now() * INTERVAL '1 day'",
            "an interval that is not added",
        ),
        (
            "SELECT max(INTERVAL '1 day')",
            "an interval that is not added",
        ),
        ("SELECT '1 day'::interval", "type interval"),
        ("SELECT now() + INTERVAL 'soon'", "soon is not an interval"),
        (
            "SELECT now() + INTERVAL '1.5 months'",
            "1.5 months is not an interval",
        ),
        (
            "SELECT now() + INTERVAL '1 2' DAY TO HOUR",
            "with a precision or with TO",
        ),
        (
            "SELECT now() + INTERVAL '1' SECOND (3)",
            "with a precision or with TO",
        ),
        ("SELECT now() + '1 day'::interval(3)", ""),
        ("SELECT now() + '1 day'::interval day", ""),
        ("SELECT now() + ?::interval", "not a text in quotes"),
        (
            "SELECT 5 + INTERVAL '1 day'",
            "an interval needs a time, not INTEGER",
        ),
        (
            "SELECT temp - INTERVAL '1 day' FROM readings",
            "an interval needs a time, not INTEGER",
        ),
        ("SELECT 'a' || 'b' + INTERVAL '1 day'", ""),
        (
            "SELECT date_trunc('hour', temp) FROM readings",
            "date_trunc needs a time, not INTEGER",
        ),
        (
            "SELECT date_trunc('fortnight', now())",
            "date_trunc does not know the unit fortnight",
        ),
        (
            "SELECT date_trunc(now())",
            "date_trunc needs a unit and a time",
        ),
        (
            "SELECT date_trunc('hour', now(), 'UTC')",
            "date_trunc needs a unit and a time",
        ),
        (
            "SELECT date_trunc(?, now())",
            "must be written in the statement",
        ),
        (
            "SELECT date_trunc(DISTINCT 'hour', now())",
            "this use of date_trunc",
        ),
        (
            "SELECT time_bucket('1 hour')",
            "time_bucket needs a width and a time",
        ),
        (
            "SELECT time_bucket(?, now())",
            "must be written in the statement",
        ),
        (
            "SELECT time_bucket(3600, now())",
            "must be written in the statement",
        ),
        (
            "SELECT time_bucket('0 seconds', now())",
            "must be more than nothing",
        ),
        (
            "SELECT time_bucket('-1 hour', now())",
            "must be more than nothing",
        ),
        (
            "SELECT time_bucket('1 month 1 day', now())",
            "either months or days and less",
        ),
        (
            "SELECT time_bucket('soon', now())",
            "soon is not an interval",
        ),
        (
            "SELECT time_bucket('1 hour', temp) FROM readings",
            "time_bucket needs a time, not INTEGER",
        ),
        (
            "SELECT time_bucket('1 hour', now()) OVER ()",
            "this use of time_bucket",
        ),
        (
            "SELECT TIMESTAMP '9999-12-31' + INTERVAL '1 day'",
            "not in the years from 1 to 9999",
        ),
        (
            "SELECT TIMESTAMP '0001-01-01' - INTERVAL '1 second'",
            "not in the years from 1 to 9999",
        ),
        (
            "SELECT time_bucket('7000 days', TIMESTAMP '0001-06-01')",
            "not in the years from 1 to",
        ),
        ("CREATE TABLE t (a INTERVAL)", ""),
        (
            "CREATE TABLE t (a TIMESTAMPTZ DEFAULT now() + INTERVAL '1 day')",
            "DEFAULT",
        ),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(reason), "{sql}: {found}");
    }
}

/// An error for one row must not come when no row needs it.
#[test]
fn a_time_out_of_range_only_fails_for_its_row() {
    let db = readings();
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM readings WHERE device = 9 AND time + INTERVAL '9000 years' > now()"
        ),
        "0"
    );
    let found = error(&db, "SELECT time + INTERVAL '9000 years' FROM readings");
    assert!(found.contains("not in the years from 1 to 9999"), "{found}");
}

#[test]
fn times_are_calculated_in_views_checks_and_indexes() {
    let db = readings();
    for sql in [
        "CREATE VIEW hourly AS
           SELECT device, time_bucket('1 hour', time) AS hour, count(*) AS n
           FROM readings GROUP BY device, time_bucket('1 hour', time)",
        "CREATE INDEX by_hour ON readings (date_trunc('hour', time))",
        "CREATE TABLE stays (
           id INT PRIMARY KEY, arrives TIMESTAMP, leaves TIMESTAMP,
           CHECK (leaves >= arrives + INTERVAL '1 day'))",
        "INSERT INTO stays VALUES (1, '2024-08-15 14:00', '2024-08-16 14:00')",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        rows(
            &db,
            "SELECT hour, n FROM hourly WHERE device = 2 ORDER BY hour"
        ),
        "2024-08-15 10:00:00+00|3, 2024-08-15 11:00:00+00|3, 2024-08-15 12:00:00+00|3"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM readings
             WHERE date_trunc('hour', time) = TIMESTAMPTZ '2024-08-15 11:00+00'"
        ),
        "6"
    );
    let found = error(
        &db,
        "INSERT INTO stays VALUES (2, '2024-08-15 14:00', '2024-08-16 13:59')",
    );
    assert!(found.contains("stays"), "{found}");
}
