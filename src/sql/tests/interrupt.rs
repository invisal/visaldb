//! Statements that are stopped while they run.

use std::sync::{Arc, atomic::Ordering};

use super::*;
use crate::{
    interrupt::{Cause, Interrupt},
    relational::check_integrity,
};

/// Runs a statement that is stopped at the check after `checks` others. Returns `None` if it
/// was, or else how many checks were left.
fn stopped_after(connection: &mut Connection<MemoryStore>, sql: &str, checks: u64) -> Option<u64> {
    let interrupt = Arc::new(Interrupt::default());
    interrupt.checks_left.store(checks, Ordering::Relaxed);
    match wait(interrupt.run(None, connection.execute(sql, &[]))) {
        Ok(_) => Some(interrupt.checks_left.load(Ordering::Relaxed)),
        Err(Error::Canceled(Cause::Request)) => None,
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn content(db: &Db) -> String {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(wait(check_integrity(&snapshot)).unwrap(), [""; 0]);
    rows(db, "SELECT count(*), sum(a), sum(b) FROM t")
}

const ROWS: u64 = 5000;

fn table() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (a INT PRIMARY KEY, b INT, c TEXT)",
        "CREATE TABLE copy (a INT PRIMARY KEY, b INT, c TEXT)",
        "CREATE TABLE log (id SERIAL PRIMARY KEY, a INT)",
        &format!(
            "INSERT INTO t SELECT i, i % 10, 'text' || i FROM generate_series(1, {ROWS}) AS g(i)"
        ),
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO log (a) VALUES (NEW.a); RETURN NEW; END;
         $$",
        "CREATE TRIGGER logs AFTER INSERT ON copy FOR EACH ROW EXECUTE FUNCTION f()",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

/// Every kind of long work checks often enough, and nothing of it is left once it is stopped.
#[test]
fn long_statements_can_be_stopped() {
    let db = table();
    let before = content(&db);
    // With the fewest checks that each needs: one for every page of about 100 rows, for every
    // row that something is done with, or for every 256 matches of a join.
    let (pages, all) = (ROWS / 400, ROWS);
    for (sql, checks) in [
        ("SELECT count(*) FROM t WHERE c LIKE '%9%'", pages),
        ("SELECT * FROM t ORDER BY c", pages),
        ("SELECT b, count(*) FROM t GROUP BY b", pages),
        ("SELECT DISTINCT c FROM t", pages),
        ("SELECT sum(i) FROM generate_series(1, 5000) AS g(i)", all),
        // Many matches for each row, from a table in memory.
        (
            "SELECT count(*) FROM t x JOIN t y ON x.b = y.b WHERE x.a < 100",
            99 * all / 10 / 256,
        ),
        (
            "SELECT count(*) FROM t x CROSS JOIN t y WHERE x.a < 10",
            9 * all / 256,
        ),
        ("SELECT count(*) FROM t x JOIN t y ON x.a = y.a", 2 * pages),
        (
            "SELECT count(*) FROM t x WHERE a > (SELECT avg(a) FROM t y WHERE y.a < x.a AND y.b = x.b) AND x.a < 100",
            90,
        ),
        ("SELECT a FROM t UNION SELECT b FROM t", 2 * pages),
        ("UPDATE t SET b = b + 1", all),
        ("DELETE FROM t WHERE b < 9", all / 2),
        ("INSERT INTO copy SELECT * FROM t", all),
        ("CREATE INDEX by_c ON t (c)", pages),
        ("ALTER TABLE t ADD CHECK (b < 100)", pages),
    ] {
        let mut connection = db.connect(MAIN_BRANCH);
        for checks in [0, 1, checks / 2, checks - 1] {
            let left = stopped_after(&mut connection, sql, checks);
            assert_eq!(left, None, "{sql}: ran to its end with {checks} checks");
        }
        assert_eq!(content(&db), before, "{sql}");
    }
    assert_eq!(rows(&db, "SELECT count(*) FROM copy"), "0");
    assert_eq!(rows(&db, "SELECT count(*) FROM log"), "0");
}

/// At whatever check a statement is stopped, it says the truth: it has saved everything, or
/// nothing.
#[test]
fn a_stopped_statement_has_saved_nothing() {
    let db = table();
    let mut connection = db.connect(MAIN_BRANCH);
    for sql in [
        "INSERT INTO t VALUES (0, 0, 'new'), (-1, 0, 'new')",
        "UPDATE t SET b = b + 7 WHERE a < 20",
        "DELETE FROM t WHERE a < 0 OR a > 4990",
    ] {
        let before = content(&db);
        let mut checks = 0;
        while stopped_after(&mut connection, sql, checks).is_none() {
            assert_eq!(content(&db), before, "{sql} after {checks} checks");
            checks += 1;
        }
        assert!(checks > 5, "{sql}: only {checks} checks");
        assert_ne!(content(&db), before, "{sql}");
    }
}

/// COMMIT is stopped before it begins, or not at all.
#[test]
fn a_stopped_commit_has_saved_nothing() {
    let db = table();
    let before = content(&db);
    let mut connection = db.connect(MAIN_BRANCH);
    for checks in 0..5 {
        run_on(&mut connection, "BEGIN");
        run_on(&mut connection, "INSERT INTO t VALUES (0, 0, 'new')");
        if stopped_after(&mut connection, "COMMIT", checks).is_some() {
            assert_ne!(content(&db), before);
            return;
        }
        assert_eq!(content(&db), before);
        // It did not begin, so it is still open.
        assert!(connection.in_transaction());
        run_on(&mut connection, "ROLLBACK");
    }
    panic!("COMMIT checks too often");
}

/// As after any other error.
#[test]
fn a_stopped_statement_fails_its_transaction() {
    let db = table();
    let mut connection = db.connect(MAIN_BRANCH);
    run_on(&mut connection, "BEGIN");
    run_on(&mut connection, "INSERT INTO t VALUES (0, 0, 'new')");
    run_on(&mut connection, "SAVEPOINT s");
    assert_eq!(
        stopped_after(&mut connection, "UPDATE t SET b = 0", 100),
        None
    );
    let failed = wait(connection.execute("SELECT 1", &[]));
    assert!(matches!(failed, Err(Error::TransactionFailed)));
    run_on(&mut connection, "ROLLBACK TO s");
    run_on(&mut connection, "COMMIT");
    assert_eq!(rows(&db, "SELECT count(*), sum(b) FROM t"), "5001|22500");
}

#[test]
fn a_copy_can_be_stopped() {
    let db = table();
    let mut connection = db.connect(MAIN_BRANCH);
    let copy = connection.prepare("COPY copy FROM STDIN").unwrap();
    let data: String = (0..1000).map(|row| format!("{row}\t1\ttext\n")).collect();
    let interrupt = Arc::new(Interrupt::default());
    interrupt.checks_left.store(900, Ordering::Relaxed);
    let result = wait(interrupt.run(None, connection.copy(&copy, data.as_bytes())));
    // Without the line, as that has no mistake.
    assert!(matches!(result, Err(Error::Canceled(_))), "{result:?}");
    assert_eq!(rows(&db, "SELECT count(*) FROM copy"), "0");
}

fn run_on(connection: &mut Connection<MemoryStore>, sql: &str) {
    wait(connection.execute(sql, &[])).unwrap_or_else(|error| panic!("{sql}: {error}"));
}
