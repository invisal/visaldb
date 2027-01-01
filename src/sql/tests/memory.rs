//! A statement that keeps more rows in memory than it may fails, and only that statement.

use super::*;
use crate::memory::set_for_this_thread;

/// A table of 20,000 rows with 100 bytes each, which is 2 MB of text.
fn database() -> Database<MemoryStore> {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, name TEXT)",
        "INSERT INTO t SELECT i, i % 100, repeat('x', 100) FROM generate_series(1, 20000) AS s (i)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

#[test]
fn a_statement_that_keeps_too_many_rows_fails_and_the_next_one_works() {
    let db = database();
    set_for_this_thread(Some(1 << 20));
    for sql in [
        // The result itself.
        "SELECT * FROM t",
        // A sort of all rows.
        "SELECT * FROM t ORDER BY name, id DESC",
        "SELECT DISTINCT name || id FROM t",
        // One group for each row, and one with every value.
        "SELECT name || id, count(*) FROM t GROUP BY 1",
        "SELECT count(DISTINCT name || id) FROM t",
        // The table of a join by hash.
        "SELECT count(*) FROM t AS x JOIN t AS y ON x.name || x.id = y.name || y.id",
    ] {
        let error = run(&db, sql).expect_err(sql);
        assert!(
            matches!(error, Error::StatementMemory(limit) if limit == 1 << 20),
            "{sql}: {error}"
        );
        // Everything that it kept is given back.
        assert_eq!(set_for_this_thread(Some(1 << 20)), 0, "{sql}");
    }
    let message = run(&db, "SELECT * FROM t").unwrap_err().to_string();
    assert!(message.contains("more than 1 MB of memory"), "{message}");
    // What needs little still works, also with all rows read.
    for (sql, rows) in [
        ("SELECT count(*), sum(a) FROM t", 1),
        ("SELECT a, count(*) FROM t GROUP BY a", 100),
        ("SELECT * FROM t LIMIT 100", 100),
        ("SELECT * FROM t WHERE a = 7 AND id < 3000", 30),
        // Only the first rows are kept while it sorts.
        ("SELECT * FROM t ORDER BY name, id DESC LIMIT 100", 100),
        (
            "SELECT x.id FROM t AS x JOIN t AS y ON x.id = y.id WHERE x.id <= 50",
            50,
        ),
    ] {
        let result = run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(result.rows.len(), rows, "{sql}");
        assert_eq!(set_for_this_thread(Some(1 << 20)), 0, "{sql}");
    }
    set_for_this_thread(None);
    assert_eq!(run(&db, "SELECT * FROM t").unwrap().rows.len(), 20_000);
}
