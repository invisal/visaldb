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
