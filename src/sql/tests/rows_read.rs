//! What counts as a row that was read.

use super::*;
use crate::rows_read;

#[test]
fn statements_count_the_rows_that_they_read() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)",
        "CREATE INDEX t_a ON t (a)",
        "INSERT INTO t SELECT i, i % 10, i FROM generate_series(1, 1000) AS s (i)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let read = |sql: &str| {
        let before = rows_read();
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        rows_read() - before
    };
    assert_eq!(read("SELECT * FROM t WHERE id = 5"), 1);
    assert_eq!(read("SELECT * FROM t WHERE id = 5000"), 0);
    // With an index it is what matches, and without one everything.
    assert_eq!(read("SELECT * FROM t WHERE a = 3"), 100);
    assert_eq!(read("SELECT * FROM t WHERE b = 3"), 1000);
    // It stops once it has enough.
    assert!(read("SELECT * FROM t LIMIT 10") <= 11);
    assert_eq!(read("UPDATE t SET b = 0 WHERE id = 5"), 1);
    assert_eq!(read("DELETE FROM t WHERE id = 5"), 1);
}

#[test]
fn an_array_in_a_parameter_is_looked_up_like_a_list() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a INT, name TEXT, key UUID, price DECIMAL(8, 2))",
        "CREATE INDEX t_a ON t (a)",
        "CREATE INDEX t_name ON t (name)",
        "INSERT INTO t SELECT i, i % 10, 'n' || i, NULL, i FROM generate_series(1, 1000) AS s (i)",
        "UPDATE t SET key = '00000000-0000-0000-0000-000000000001', a = NULL WHERE id = 7",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    // The rows that were found, and how many were read for them.
    let found = |sql: &str, array: &str| {
        let before = rows_read();
        let sql = format!("SELECT id FROM t WHERE {sql} ORDER BY id");
        let result = run_with(&db, &sql, &[Value::Text(array.to_owned())]);
        let result = result.unwrap_or_else(|error| panic!("{sql}: {error}"));
        let ids = result.rows.iter().map(|row| show(&row[0]));
        (ids.collect::<Vec<_>>().join(" "), rows_read() - before)
    };
    assert_eq!(found("id = ANY($1)", "{5,900,5000}"), ("5 900".into(), 2));
    assert_eq!(
        found("id = ANY($1::bigint[])", "{5,900}"),
        ("5 900".into(), 2)
    );
    assert_eq!(found("id = ANY($1::bigint[])", "{}"), (String::new(), 0));
    assert_eq!(
        found("name = ANY($1::text[])", "{n5,\"n,6\",n7}"),
        ("5 7".into(), 2)
    );
    assert_eq!(found("a = ANY($1::int[]) AND id < 30", "{3}").0, "3 13 23");
    // A number that the column cannot have matches nothing, and is no mistake.
    assert_eq!(
        found("a = ANY($1::bigint[]) AND id < 30", "{3,99999999999}").0,
        "3 13 23"
    );
    // Other types, without an index.
    let key = "{00000000-0000-0000-0000-000000000001}";
    assert_eq!(found("key = ANY($1::uuid[])", key).0, "7");
    assert_eq!(found("price = ANY($1::numeric[])", "{2,3.00,3.5}").0, "2 3");
    // As in a list, NULL is never equal, and a row that matches nothing else is not found.
    assert_eq!(found("id = ANY($1)", "{5,NULL}").0, "5");
    assert_eq!(found("NOT id = ANY($1) AND id < 4", "{1,NULL}").0, "");
    assert_eq!(found("NOT id = ANY($1) AND id < 4", "{1}").0, "2 3");
    assert_eq!(found("a = ANY($1) AND id < 10", "{7}").0, "");
}

/// An index on `(team, day)` finds the rows of a day without a condition on the team, if there
/// are few teams: it looks up the day for each team that the index has. See `plan/each.rs`.
#[test]
fn an_index_finds_rows_without_a_condition_on_its_first_column() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, team INT, day INT, title TEXT)",
        "CREATE INDEX t_team ON t (team, day)",
        // 20 teams, of which one is NULL, and 2 rows of each team on each day.
        "INSERT INTO t SELECT i, NULLIF(i % 20, 0), i / 20 % 100, 'title' \
            FROM generate_series(1, 4000) AS s (i)",
        // Every row has a team of its own.
        "CREATE TABLE many (id INT PRIMARY KEY, team INT, day INT)",
        "CREATE INDEX many_team ON many (team, day)",
        "INSERT INTO many SELECT i, i, i / 20 % 100 FROM generate_series(1, 4000) AS s (i)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    // The first value of the result, and how many rows were read for it.
    let found = |sql: &str| {
        let before = rows_read();
        let result = run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        (show(&result.rows[0][0]), rows_read() - before)
    };
    let (count, read) = found("SELECT count(*) FROM t WHERE day = 5");
    assert_eq!((count.as_str(), read < 100), ("40", true), "{read}");
    let (count, read) = found("SELECT count(title) FROM t WHERE day >= 5 AND day < 7");
    assert_eq!((count.as_str(), read < 200), ("80", true), "{read}");
    // Those without a team are found too.
    let (count, read) = found("SELECT count(*) FROM t WHERE day = 5 AND team IS NULL");
    assert_eq!((count.as_str(), read < 100), ("2", true), "{read}");
    let (first, _) = found("SELECT id FROM t WHERE day = 5 ORDER BY id DESC");
    assert_eq!(first, "2119");
    let plan = run(&db, "EXPLAIN SELECT id FROM t WHERE day = 5").unwrap();
    let plan = show(&plan.rows[0][0]);
    assert!(plan.contains("(each team, day =) in 20 places"), "{plan}");

    // With too many teams, reading everything is less work.
    let (count, read) = found("SELECT count(*) FROM many WHERE day = 5");
    assert_eq!((count.as_str(), read), ("40", 4000));
}
