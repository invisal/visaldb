//! Cases that no other test had. Each was found by a planted mistake that nothing noticed.

use super::*;

#[test]
fn union_after_union_all_removes_all_duplicates() {
    let db = Database::new(MemoryStore::new());
    // The duplicates come with ALL, after a UNION has already looked for them.
    let sql = "SELECT 1 UNION SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 3 UNION SELECT 4";
    assert_eq!(rows(&db, &format!("{sql} ORDER BY 1")), "1, 2, 3, 4");
}

#[test]
fn do_update_leaves_the_row_if_its_where_is_null() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (id INT PRIMARY KEY, n INT)").unwrap();
    run(&db, "INSERT INTO t VALUES (1, NULL), (2, 5)").unwrap();
    let sql =
        "INSERT INTO t VALUES (1, 9), (2, 9) ON CONFLICT (id) DO UPDATE SET n = 7 WHERE t.n < 6";
    run(&db, sql).unwrap();
    assert_eq!(rows(&db, "SELECT id, n FROM t ORDER BY id"), "1|NULL, 2|7");
}

#[test]
fn a_trigger_does_not_fire_if_its_when_is_null() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE log (n INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, what INT)",
        "CREATE TABLE t (id INT PRIMARY KEY, a INT)",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS \
         $f$BEGIN INSERT INTO log (what) VALUES (NEW.id); RETURN NEW; END$f$",
        "CREATE TRIGGER f AFTER INSERT ON t FOR EACH ROW WHEN (NEW.a > 10) EXECUTE FUNCTION f()",
        "INSERT INTO t VALUES (1, NULL), (2, 20), (3, 5)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(rows(&db, "SELECT what FROM log ORDER BY n"), "2");
}

#[test]
fn a_parent_with_null_in_its_key_has_no_children() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE p (id INT PRIMARY KEY, a INT, b INT, UNIQUE (a, b))",
        "CREATE TABLE c (id INT PRIMARY KEY, a INT, b INT, \
         FOREIGN KEY (a, b) REFERENCES p (a, b) ON DELETE CASCADE)",
        "CREATE TABLE s (id INT PRIMARY KEY, a INT, b INT, \
         FOREIGN KEY (a, b) REFERENCES p (a, b) ON DELETE SET NULL)",
        "CREATE TABLE n (id INT PRIMARY KEY, a INT, b INT, FOREIGN KEY (a, b) REFERENCES p (a, b))",
        "INSERT INTO p VALUES (1, 1, NULL), (2, 1, 2)",
        "INSERT INTO c VALUES (1, 1, NULL), (2, 1, 2)",
        "INSERT INTO s VALUES (1, 1, NULL), (2, 1, 2)",
        "INSERT INTO n VALUES (1, 1, NULL)",
        "DELETE FROM p WHERE id = 1",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(rows(&db, "SELECT id FROM c ORDER BY id"), "1, 2");
    assert_eq!(
        rows(&db, "SELECT id, a, b FROM s ORDER BY id"),
        "1|1|NULL, 2|1|2"
    );
    assert_eq!(rows(&db, "SELECT id FROM n"), "1");
}
