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
