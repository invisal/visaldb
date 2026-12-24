//! Which triggers run, when, and what they can do to the rows.

use super::*;
use crate::relational::check_integrity;

fn with(statements: &[&str]) -> Db {
    let db = Database::new(MemoryStore::new());
    let log = "CREATE TABLE log (n INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, what TEXT)";
    for sql in [log].iter().chain(statements) {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

fn function(name: &str, body: &str) -> String {
    format!("CREATE OR REPLACE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $f${body}$f$")
}

/// Creates a trigger on a table, with a function of its own.
fn trigger(db: &Db, name: &str, when: &str, body: &str) {
    run(db, &function(name, body)).unwrap_or_else(|error| panic!("{body}: {error}"));
    let sql = format!("CREATE TRIGGER {name} {when} EXECUTE FUNCTION {name}()");
    run(db, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// Creates triggers that write into `log` for everything that happens to a table.
fn log_all(db: &Db, table: &str) {
    let body = "BEGIN
        INSERT INTO log (what) VALUES (
            TG_TABLE_NAME || ' ' || lower(TG_WHEN || ' ' || TG_LEVEL || ' ' || TG_OP)
            || coalesce(' ' || OLD.id, '') || coalesce('>' || NEW.id, '')
        );
        IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
        RETURN NEW;
    END";
    for (timing, level) in [
        ("BEFORE", "STATEMENT"),
        ("BEFORE", "ROW"),
        ("AFTER", "ROW"),
        ("AFTER", "STATEMENT"),
    ] {
        let name = format!("{table}_{timing}_{level}").to_lowercase();
        let events = "INSERT OR UPDATE OR DELETE";
        let when = format!("{timing} {events} ON {table} FOR EACH {level}");
        trigger(db, &name, &when, body);
    }
}

/// Returns what is in `log`, and empties it.
fn logged(db: &Db) -> String {
    let found = rows(db, "SELECT what FROM log ORDER BY n");
    run(db, "DELETE FROM log").unwrap();
    found
}

fn changes(db: &Db, sql: &str) -> u64 {
    run(db, sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .changes
}

fn is_fine(db: &Db) {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(wait(check_integrity(&snapshot)).unwrap(), [""; 0]);
}

#[test]
fn triggers_run_in_the_order_of_postgresql() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, a INT)"]);
    log_all(&db, "t");
    run(&db, "INSERT INTO t VALUES (1, 1), (2, 2)").unwrap();
    assert_eq!(
        logged(&db),
        "t before statement insert, t before row insert>1, t before row insert>2, \
         t after row insert>1, t after row insert>2, t after statement insert"
    );
    run(&db, "UPDATE t SET id = id + 5 WHERE id = 2").unwrap();
    assert_eq!(
        logged(&db),
        "t before statement update, t before row update 2>7, t after row update 2>7, \
         t after statement update"
    );
    // Those of the statement also run without rows.
    run(&db, "UPDATE t SET a = 1 WHERE id = 100").unwrap();
    assert_eq!(
        logged(&db),
        "t before statement update, t after statement update"
    );
    run(&db, "INSERT INTO t SELECT * FROM t WHERE false").unwrap();
    assert_eq!(
        logged(&db),
        "t before statement insert, t after statement insert"
    );
    run(&db, "DELETE FROM t").unwrap();
    assert_eq!(
        logged(&db),
        "t before statement delete, t before row delete 1, t before row delete 7, \
         t after row delete 1, t after row delete 7, t after statement delete"
    );
}

#[test]
fn several_triggers_run_by_name_and_pass_the_row_on() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, a TEXT)"]);
    for name in ["c", "a", "b"] {
        let body = format!("BEGIN NEW.a := NEW.a || '{name}'; RETURN NEW; END");
        trigger(&db, name, "BEFORE INSERT ON t FOR EACH ROW", &body);
    }
    run(&db, "INSERT INTO t VALUES (1, '')").unwrap();
    assert_eq!(rows(&db, "SELECT a FROM t"), "abc");
    run(&db, "ALTER TABLE t DISABLE TRIGGER b").unwrap();
    run(&db, "INSERT INTO t VALUES (2, '')").unwrap();
    assert_eq!(rows(&db, "SELECT a FROM t WHERE id = 2"), "ac");
}

#[test]
fn a_changed_row_is_checked_and_indexed_like_any_other() {
    let db = with(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "INSERT INTO p VALUES (1), (2)",
        "CREATE TABLE t (
             id INT PRIMARY KEY, a INT, b INT NOT NULL CHECK (b < 100), p INT REFERENCES p,
             c VARCHAR(4) UNIQUE
         )",
    ]);
    // The statement never names what this changes.
    trigger(
        &db,
        "f",
        "BEFORE INSERT OR UPDATE ON t FOR EACH ROW",
        "BEGIN NEW.b := NEW.a; NEW.p := NEW.a % 5; NEW.c := 'c' || NEW.a; RETURN NEW; END",
    );
    let result = run(
        &db,
        "INSERT INTO t (id, a) VALUES (1, 1), (2, 2) RETURNING b, c",
    )
    .unwrap();
    assert_eq!(result.rows.len(), 2);
    assert_eq!(show(&result.rows[1][1]), "c2");
    let updated = "UPDATE t SET a = 11 WHERE id = 1 RETURNING b, p, c";
    assert_eq!(rows(&db, updated), "11|1|c11");
    assert_eq!(rows(&db, "SELECT id FROM t WHERE c = 'c11'"), "1");
    assert_eq!(rows(&db, "SELECT id FROM t WHERE c = 'c1'"), "");
    for (value, reason) in [
        ("NULL", "cannot be NULL"),
        ("101", "breaks its check"),
        ("3", "has no row with these values"),
        ("2", "another row has the same value"),
    ] {
        let sql = format!("UPDATE t SET a = {value} WHERE id = 1");
        assert!(
            error(&db, &sql).contains(reason),
            "{sql}: {}",
            error(&db, &sql)
        );
        let sql = format!("INSERT INTO t (id, a) VALUES (9, {value})");
        assert!(
            error(&db, &sql).contains(reason),
            "{sql}: {}",
            error(&db, &sql)
        );
    }
    // A trigger can also change the key.
    trigger(
        &db,
        "g",
        "BEFORE UPDATE ON t FOR EACH ROW",
        "BEGIN NEW.id := OLD.id + 10; RETURN NEW; END",
    );
    run(&db, "UPDATE t SET a = 1 WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT id, c FROM t ORDER BY id"), "2|c2, 11|c1");
    is_fine(&db);
}

#[test]
fn null_leaves_a_row_as_it_is() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, a INT)"]);
    trigger(
        &db,
        "f",
        "BEFORE INSERT OR UPDATE OR DELETE ON t FOR EACH ROW",
        "BEGIN
             IF coalesce(OLD.id, NEW.id) = 2 AND coalesce(NEW.a, 0) < 5 THEN RETURN NULL; END IF;
             IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
             RETURN NEW;
         END",
    );
    trigger(
        &db,
        "z",
        "AFTER INSERT OR UPDATE OR DELETE ON t FOR EACH ROW",
        "BEGIN INSERT INTO log (what) VALUES (TG_OP); RETURN NULL; END",
    );
    let insert = run(
        &db,
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3) RETURNING id",
    )
    .unwrap();
    assert_eq!((insert.changes, insert.rows.len()), (2, 2));
    run(&db, "INSERT INTO t VALUES (2, 9)").unwrap();
    let update = run(&db, "UPDATE t SET a = 4 RETURNING id").unwrap();
    assert_eq!((update.changes, update.rows.len()), (2, 2));
    let delete = run(&db, "DELETE FROM t RETURNING id").unwrap();
    assert_eq!((delete.changes, delete.rows.len()), (2, 2));
    assert_eq!(rows(&db, "SELECT id, a FROM t"), "2|9");
    assert_eq!(
        logged(&db),
        "INSERT, INSERT, INSERT, UPDATE, UPDATE, DELETE, DELETE"
    );
}

#[test]
fn conditions_and_columns_choose_the_triggers() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, a INT, b TEXT)"]);
    let body = "BEGIN INSERT INTO log (what) VALUES (TG_NAME || NEW.id); RETURN NEW; END";
    for (name, when) in [
        ("of_a", "AFTER UPDATE OF a ON t FOR EACH ROW"),
        (
            "more",
            "AFTER UPDATE ON t FOR EACH ROW WHEN (NEW.a > OLD.a)",
        ),
        (
            "other",
            "AFTER UPDATE ON t FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*)",
        ),
        ("big", "BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.a > 10)"),
    ] {
        trigger(&db, name, when, body);
    }
    trigger(
        &db,
        "never",
        "AFTER UPDATE ON t WHEN (1 = 2)",
        "BEGIN RAISE 'never'; END",
    );
    run(&db, "INSERT INTO t VALUES (1, 1), (2, 20)").unwrap();
    assert_eq!(logged(&db), "big2");
    run(&db, "UPDATE t SET a = a").unwrap();
    assert_eq!(logged(&db), "of_a1, of_a2");
    run(&db, "UPDATE t SET a = 5").unwrap();
    assert_eq!(logged(&db), "more1, of_a1, other1, of_a2, other2");
    run(&db, "UPDATE t SET b = 'x' WHERE id = 1").unwrap();
    assert_eq!(logged(&db), "other1");
    // The whole row has no column by name.
    run(&db, "ALTER TABLE t DROP COLUMN b").unwrap();
    run(&db, "UPDATE t SET a = 6 WHERE id = 1").unwrap();
    assert_eq!(logged(&db), "more1, of_a1, other1");
    let whole = "CREATE TRIGGER x AFTER UPDATE ON t FOR EACH ROW WHEN (NEW IS NULL) \
                 EXECUTE FUNCTION big()";
    assert!(error(&db, whole).contains("the whole row NEW"));
}

#[test]
fn a_table_can_have_many_columns() {
    let columns: Vec<_> = (0..400).map(|each| format!("c{each} INT")).collect();
    let table = format!(
        "CREATE TABLE t (id INT PRIMARY KEY, {})",
        columns.join(", ")
    );
    let db = with(&[&table, "INSERT INTO t (id) VALUES (1)"]);
    trigger(
        &db,
        "f",
        "AFTER UPDATE ON t FOR EACH ROW WHEN (NEW IS DISTINCT FROM OLD)",
        "BEGIN INSERT INTO log (what) VALUES ('x'); RETURN NULL; END",
    );
    run(&db, "UPDATE t SET c1 = c1").unwrap();
    assert_eq!(logged(&db), "");
    run(&db, "UPDATE t SET c399 = 1").unwrap();
    assert_eq!(logged(&db), "x");
}

/// As in PostgreSQL, a function for a row sees what happened to those before.
#[test]
fn a_function_sees_the_rows_before() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, place INT)"]);
    trigger(
        &db,
        "f",
        "BEFORE INSERT ON t FOR EACH ROW",
        "BEGIN NEW.place := (SELECT coalesce(max(place), 0) + 1 FROM t); RETURN NEW; END",
    );
    run(&db, "INSERT INTO t (id) VALUES (5), (3), (4)").unwrap();
    assert_eq!(
        rows(&db, "SELECT id, place FROM t ORDER BY place"),
        "5|1, 3|2, 4|3"
    );
    trigger(
        &db,
        "g",
        "BEFORE UPDATE ON t FOR EACH ROW",
        "BEGIN NEW.place := (SELECT max(place) + 1 FROM t); RETURN NEW; END",
    );
    run(&db, "UPDATE t SET place = 0").unwrap();
    assert_eq!(
        rows(&db, "SELECT id, place FROM t ORDER BY id"),
        "3|4, 4|5, 5|6"
    );
    // One AFTER sees all of them.
    trigger(
        &db,
        "h",
        "AFTER DELETE ON t FOR EACH ROW",
        "BEGIN INSERT INTO log (what) SELECT count(*)::text FROM t; RETURN NULL; END",
    );
    run(&db, "DELETE FROM t WHERE id < 5").unwrap();
    assert_eq!(logged(&db), "1, 1");
}

#[test]
fn numbers_are_known_to_the_function() {
    let db = with(&[
        "CREATE TABLE t (id INT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, a TEXT DEFAULT 'x')",
        "CREATE TABLE hidden (a INT)",
    ]);
    trigger(
        &db,
        "f",
        "BEFORE INSERT ON t FOR EACH ROW",
        "BEGIN NEW.a := NEW.a || NEW.id; RETURN NEW; END",
    );
    run(&db, "INSERT INTO t DEFAULT VALUES").unwrap_or_default();
    run(&db, "INSERT INTO t (a) VALUES ('y'), ('z')").unwrap();
    let found = rows(&db, "SELECT id, a FROM t WHERE a <> 'x1' ORDER BY id");
    assert!(found.ends_with("z3") || found.ends_with("z2"), "{found}");
    trigger(
        &db,
        "g",
        "BEFORE INSERT ON t FOR EACH ROW",
        "BEGIN NEW.id := NULL; RETURN NEW; END",
    );
    assert!(error(&db, "INSERT INTO t (a) VALUES ('y')").contains("cannot be NULL"));
    // A table without a primary key has numbers that nobody sees.
    trigger(
        &db,
        "h",
        "BEFORE INSERT OR UPDATE OR DELETE ON hidden FOR EACH ROW",
        "BEGIN
             IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
             NEW.a := NEW.a + 1;
             RETURN NEW;
         END",
    );
    run(&db, "INSERT INTO hidden VALUES (1), (1)").unwrap();
    run(&db, "UPDATE hidden SET a = 5").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM hidden"), "6, 6");
    assert_eq!(changes(&db, "DELETE FROM hidden"), 2);
    is_fine(&db);
}

#[test]
fn on_conflict_runs_the_triggers_of_what_it_does() {
    let db = with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, a INT)",
        "INSERT INTO t VALUES (1, 1)",
    ]);
    log_all(&db, "t");
    run(
        &db,
        "INSERT INTO t VALUES (1, 5), (2, 5) ON CONFLICT (id) DO UPDATE SET a = excluded.a",
    )
    .unwrap();
    assert_eq!(
        logged(&db),
        "t before statement insert, t before statement update, t before row insert>1, \
         t before row update 1>1, t before row insert>2, t after row update 1>1, \
         t after row insert>2, t after statement update, t after statement insert"
    );
    run(&db, "INSERT INTO t VALUES (1, 6) ON CONFLICT DO NOTHING").unwrap();
    assert_eq!(
        logged(&db),
        "t before statement insert, t before row insert>1, t after statement insert"
    );
    // What the triggers of INSERT did is in `excluded`.
    trigger(
        &db,
        "zz",
        "BEFORE INSERT ON t FOR EACH ROW",
        "BEGIN NEW.a := NEW.a * 10; RETURN NEW; END",
    );
    trigger(
        &db,
        "zzz",
        "BEFORE UPDATE ON t FOR EACH ROW",
        "BEGIN IF NEW.a > 100 THEN RETURN NULL; END IF; NEW.a := NEW.a + 1; RETURN NEW; END",
    );
    let upsert = |a| {
        format!(
            "INSERT INTO t VALUES (1, {a}) ON CONFLICT (id) DO UPDATE SET a = excluded.a \
             RETURNING a"
        )
    };
    assert_eq!(rows(&db, &upsert(3)), "31");
    let kept = run(&db, &upsert(30)).unwrap();
    assert_eq!((kept.changes, kept.rows.len()), (0, 0));
    assert_eq!(rows(&db, "SELECT a FROM t WHERE id = 1"), "31");
}

#[test]
fn copy_runs_triggers() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, a INT)"]);
    log_all(&db, "t");
    trigger(
        &db,
        "z",
        "BEFORE INSERT ON t FOR EACH ROW",
        "BEGIN
             IF NEW.id = 2 THEN RETURN NULL; END IF;
             IF NEW.id = 9 THEN RAISE 'nine' USING ERRCODE = 'AB123'; END IF;
             NEW.a := NEW.a + 1;
             RAISE NOTICE 'row %', NEW.id;
             RETURN NEW;
         END",
    );
    let mut connection = db.connect(MAIN_BRANCH);
    let copy = connection.prepare("COPY t FROM STDIN").unwrap();
    assert_eq!(
        wait(connection.copy(&copy, b"1\t1\n2\t2\n3\t3\n")).unwrap(),
        2
    );
    let messages = connection.take_messages().into_iter();
    let messages: Vec<_> = messages.map(|each| each.message).collect();
    assert_eq!(messages, ["row 1", "row 3"]);
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|2, 3|4");
    assert_eq!(
        logged(&db),
        "t before statement insert, t before row insert>1, t before row insert>2, \
         t before row insert>3, t after row insert>1, t after row insert>3, \
         t after statement insert"
    );
    let error = wait(connection.copy(&copy, b"8\t1\n9\t9\n")).unwrap_err();
    assert_eq!(error.to_string(), "line 2: nine");
    assert_eq!(rows(&db, "SELECT count(*) FROM t"), "2");
}

#[test]
fn foreign_keys_run_the_triggers_of_the_other_table() {
    let db = with(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE c (
             id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE
         )",
        "CREATE TABLE n (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE SET NULL)",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO c VALUES (10, 1), (11, 1), (12, 2)",
        "INSERT INTO n VALUES (20, 1)",
    ]);
    for table in ["p", "c", "n"] {
        log_all(&db, table);
    }
    run(&db, "DELETE FROM p WHERE id = 1").unwrap();
    let found = logged(&db);
    let position = |what: &str| {
        found
            .find(what)
            .unwrap_or_else(|| panic!("{what}: {found}"))
    };
    // Those AFTER the first table come before those of the others.
    let order = [
        "p before row delete 1",
        "c before row delete 10",
        "c before row delete 11",
        "p after row delete 1",
        "p after statement delete",
        "c after row delete 10",
        "c after statement delete",
    ];
    assert!(order.map(position).is_sorted(), "{found}");
    assert!(position("n before row update 20>20") < position("n after row update 20>20"));
    run(&db, "UPDATE p SET id = 3").unwrap();
    assert!(logged(&db).contains("c before row update 12>12"));
    assert_eq!(rows(&db, "SELECT * FROM c"), "12|3");
    assert_eq!(rows(&db, "SELECT * FROM n"), "20|NULL");
    // Without rows of the other table, nothing runs for it.
    run(&db, "DELETE FROM c").unwrap();
    logged(&db);
    run(&db, "DELETE FROM p").unwrap();
    assert!(!logged(&db).contains("c "));
}

/// In PostgreSQL, a trigger can leave rows without their parent. Here this is an error.
#[test]
fn a_trigger_cannot_break_a_foreign_key() {
    let db = with(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE c (
             id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE
         )",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO c VALUES (10, 1)",
    ]);
    trigger(
        &db,
        "keep",
        "BEFORE DELETE OR UPDATE ON c FOR EACH ROW",
        "BEGIN RETURN NULL; END",
    );
    for sql in ["DELETE FROM p", "UPDATE p SET id = 5 WHERE id = 1"] {
        assert!(error(&db, sql).contains("still need this row"), "{sql}");
    }
    run(&db, &function("keep", "BEGIN NEW.p := 7; RETURN NEW; END")).unwrap();
    let message = error(&db, "UPDATE p SET id = 5 WHERE id = 1");
    assert!(
        message.contains("has no row with these values"),
        "{message}"
    );
    // Another parent that is there is fine.
    run(&db, &function("keep", "BEGIN NEW.p := 2; RETURN NEW; END")).unwrap();
    run(&db, "UPDATE p SET id = 5 WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT p FROM c"), "2");
    // A row that refers to itself, and gets another key each time.
    run(
        &db,
        "CREATE TABLE s (id INT PRIMARY KEY, s INT REFERENCES s ON UPDATE CASCADE)",
    )
    .unwrap();
    run(&db, "INSERT INTO s VALUES (1, 1)").unwrap();
    trigger(
        &db,
        "forever",
        "BEFORE UPDATE ON s FOR EACH ROW",
        "BEGIN NEW.id := NEW.id + 1; RETURN NEW; END",
    );
    assert!(error(&db, "UPDATE s SET id = 5").contains("a trigger has already changed"));
    is_fine(&db);
}

#[test]
fn keys_that_move_up_keep_their_children() {
    let db = with(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON UPDATE CASCADE)",
        "INSERT INTO p VALUES (3), (2), (1)",
        "INSERT INTO c VALUES (1, 1), (2, 2), (3, 3)",
    ]);
    // Rows change one after the other then, here so that no key is there twice.
    trigger(
        &db,
        "f",
        "BEFORE UPDATE ON p FOR EACH ROW",
        "BEGIN RETURN NEW; END",
    );
    run(&db, "UPDATE p SET id = id - 1").unwrap();
    assert_eq!(
        rows(&db, "SELECT id, p FROM c ORDER BY id"),
        "1|0, 2|1, 3|2"
    );
    // Triggers AFTER a row do not change how the rows change.
    run(&db, "DROP TRIGGER f ON p").unwrap();
    trigger(
        &db,
        "g",
        "AFTER UPDATE ON p FOR EACH ROW",
        "BEGIN RETURN NULL; END",
    );
    run(&db, "UPDATE p SET id = id + 1").unwrap();
    assert_eq!(
        rows(&db, "SELECT id, p FROM c ORDER BY id"),
        "1|1, 2|2, 3|3"
    );
    is_fine(&db);
}

#[test]
fn a_change_is_never_lost_to_a_trigger() {
    let db = with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, a INT)",
        "INSERT INTO t VALUES (1, 1), (2, 2)",
    ]);
    let lost = "a trigger has already changed";
    trigger(
        &db,
        "f",
        "BEFORE UPDATE OR DELETE ON t FOR EACH ROW WHEN (OLD.id = 1)",
        "BEGIN UPDATE t SET a = 5 WHERE id = 2; RETURN NEW; END",
    );
    assert!(error(&db, "UPDATE t SET a = 9").contains(lost));
    run(
        &db,
        &function("f", "BEGIN DELETE FROM t WHERE id = 2; RETURN OLD; END"),
    )
    .unwrap();
    assert!(error(&db, "DELETE FROM t").contains(lost));
    run(&db, "DROP TRIGGER f ON t").unwrap();
    trigger(
        &db,
        "g",
        "BEFORE UPDATE ON t WHEN (true)",
        "BEGIN DELETE FROM t WHERE id = 2; RETURN NULL; END",
    );
    assert!(error(&db, "UPDATE t SET a = 9").contains(lost));
    // Other rows are fine.
    run(&db, "UPDATE t SET a = 9 WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|9");
    is_fine(&db);
}

/// The threads of tests have 2 MB of stack, and no optimization.
#[test]
fn triggers_can_run_each_other_but_not_forever() {
    let db = with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, p INT REFERENCES t ON DELETE CASCADE)",
        "CREATE TABLE u (id INT PRIMARY KEY)",
    ]);
    trigger(
        &db,
        "f",
        "AFTER INSERT ON t FOR EACH ROW",
        "BEGIN
             IF NEW.id % 100 > 0 THEN
                 IF true THEN
                     INSERT INTO t (id) SELECT x.id FROM (SELECT NEW.id - 1 AS id) AS x
                         ON CONFLICT (id) DO UPDATE SET p = NULL;
                 END IF;
             END IF;
             RETURN NULL;
         END",
    );
    run(&db, "INSERT INTO t VALUES (31)").unwrap();
    assert_eq!(rows(&db, "SELECT count(*) FROM t"), "32");
    let message = error(&db, "INSERT INTO t VALUES (199)");
    assert!(message.contains("too many triggers"), "{message}");
    assert_eq!(rows(&db, "SELECT count(*) FROM t"), "32");
}

#[test]
fn an_error_undoes_the_statement() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY)"]);
    trigger(
        &db,
        "f",
        "AFTER INSERT ON t FOR EACH ROW",
        "BEGIN
             INSERT INTO log (what) VALUES ('x');
             RAISE NOTICE 'here';
             RAISE 'no % please', NEW.id USING ERRCODE = 'check_violation', HINT = 'try 2';
         END",
    );
    let mut connection = db.connect(MAIN_BRANCH);
    let result = wait(connection.execute("INSERT INTO t VALUES (1)", &[]));
    let Err(Error::Raised(raised)) = result else {
        panic!("{result:?}")
    };
    assert_eq!((&*raised.code, &*raised.message), ("23514", "no 1 please"));
    assert_eq!(raised.hint.as_deref(), Some("try 2"));
    assert_eq!(connection.take_messages()[0].message, "here");
    assert_eq!(connection.take_messages(), []);
    assert_eq!(rows(&db, "SELECT count(*) FROM t"), "0");
    assert_eq!(logged(&db), "");

    // In a transaction, a savepoint can undo it.
    for sql in [
        "BEGIN",
        "INSERT INTO log (what) VALUES ('kept')",
        "SAVEPOINT a",
    ] {
        wait(connection.execute(sql, &[])).unwrap();
    }
    wait(connection.execute("INSERT INTO t VALUES (1)", &[])).unwrap_err();
    for sql in ["ROLLBACK TO a", "COMMIT"] {
        wait(connection.execute(sql, &[])).unwrap();
    }
    assert_eq!(logged(&db), "kept");
}

#[test]
fn a_new_function_is_used_at_once() {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, a INT)"]);
    trigger(
        &db,
        "f",
        "BEFORE INSERT ON t FOR EACH ROW",
        "BEGIN NEW.a := 1; RETURN NEW; END",
    );
    let insert = db.prepare("INSERT INTO t VALUES (?)").unwrap();
    let insert = |id| wait(db.run(MAIN_BRANCH, &insert, &[Value::Integer(id)])).unwrap();
    insert(1);
    // Someone who has read the old one cannot commit after it was replaced.
    let mut other = db.connect(MAIN_BRANCH);
    wait(other.execute("BEGIN", &[])).unwrap();
    wait(other.execute("INSERT INTO t VALUES (100)", &[])).unwrap();
    run(&db, &function("f", "BEGIN NEW.a := 2; RETURN NEW; END")).unwrap();
    let error = wait(other.execute("COMMIT", &[])).unwrap_err();
    assert!(matches!(error, Error::Conflict { .. }), "{error}");
    insert(2);
    run(&db, "ALTER TABLE t DISABLE TRIGGER USER").unwrap();
    insert(3);
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|1, 2|2, 3|NULL");
}

/// What applications have triggers for most of the time.
#[test]
fn totals_and_histories_stay_right() {
    let db = with(&[
        "CREATE TABLE orders (id INT PRIMARY KEY, total DECIMAL(10, 2) NOT NULL DEFAULT 0,
             changed_at TIMESTAMP)",
        "CREATE TABLE items (id INT PRIMARY KEY, order_id INT NOT NULL REFERENCES orders ON DELETE
             CASCADE, price DECIMAL(10, 2) NOT NULL)",
        "CREATE TABLE history (op TEXT, id INT, order_id INT, price DECIMAL(10, 2))",
        "INSERT INTO orders (id) VALUES (1), (2)",
    ]);
    trigger(
        &db,
        "count",
        "AFTER INSERT OR UPDATE OR DELETE ON items FOR EACH ROW",
        "BEGIN
             IF TG_OP <> 'INSERT' THEN
                 UPDATE orders SET total = total - OLD.price WHERE id = OLD.order_id;
             END IF;
             IF TG_OP <> 'DELETE' THEN
                 UPDATE orders SET total = total + NEW.price WHERE id = NEW.order_id;
             END IF;
             RETURN NULL;
         END",
    );
    trigger(
        &db,
        "history_of_items",
        "AFTER UPDATE OR DELETE ON items FOR EACH ROW",
        "BEGIN INSERT INTO history SELECT TG_OP, OLD.*; RETURN NULL; END",
    );
    trigger(
        &db,
        "touch",
        "BEFORE UPDATE ON orders FOR EACH ROW",
        "BEGIN NEW.changed_at := now(); RETURN NEW; END",
    );
    run(
        &db,
        "INSERT INTO items VALUES (1, 1, 1.50), (2, 1, 2), (3, 2, 10)",
    )
    .unwrap();
    run(
        &db,
        "UPDATE items SET order_id = 2, price = price + 1 WHERE id = 2",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT id, total, changed_at IS NULL FROM orders"),
        "1|1.50|false, 2|13.00|false"
    );
    run(&db, "DELETE FROM orders WHERE id = 1").unwrap();
    run(&db, "DELETE FROM items WHERE id = 3").unwrap();
    assert_eq!(rows(&db, "SELECT id, total FROM orders"), "2|3.00");
    assert_eq!(
        rows(&db, "SELECT * FROM history"),
        "UPDATE|2|1|2.00, DELETE|1|1|1.50, DELETE|3|2|10.00"
    );
    is_fine(&db);
}

/// The expected texts are what PostgreSQL returns.
#[test]
fn rows_become_json() {
    let db = with(&[
        r#"CREATE TABLE t (id INT PRIMARY KEY, "Two words" TEXT, d DECIMAL(6, 2), r REAL, b BOOLEAN,
             day DATE, at TIMESTAMP, zoned TIMESTAMPTZ, u UUID, j JSON, jb JSONB, bytes BYTEA)"#,
        "CREATE TABLE audit (n INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, op TEXT,
             old_row JSONB, new_row JSONB, plain JSON)",
    ]);
    trigger(
        &db,
        "f",
        "AFTER INSERT OR UPDATE OR DELETE ON t FOR EACH ROW",
        "DECLARE id TEXT := to_jsonb(NEW) ->> 'id';
         BEGIN
             INSERT INTO audit (op, old_row, new_row, plain)
                 VALUES (TG_OP || coalesce(id, ''), to_jsonb(OLD), to_jsonb(NEW.*), row_to_json(NEW));
             RETURN NULL;
         END",
    );
    run(
        &db,
        r#"INSERT INTO t VALUES (1, 'a "b" \ c
', 1.50, CAST('NaN' AS REAL), true, '2024-01-02', '2024-01-02 03:04:05.6', '2024-01-02 03:04:05+00',
           '11111111-2222-3333-4444-555555555555', '{"z" :1}', '{"z" :1}', '\x00ff')"#,
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT op, old_row IS NULL, plain FROM audit"),
        r#"INSERT1|true|{"id":1,"Two words":"a \"b\" \\ c\n","d":1.50,"r":"NaN","b":true,"day":"2024-01-02","at":"2024-01-02T03:04:05.6","zoned":"2024-01-02T03:04:05+00:00","u":"11111111-2222-3333-4444-555555555555","j":{"z" :1},"jb":{"z": 1},"bytes":"\\x00ff"}"#
    );
    assert_eq!(
        rows(
            &db,
            "SELECT new_row ->> 'Two words', new_row -> 'j', new_row ->> 'day' FROM audit"
        ),
        "a \"b\" \\ c\n|{\"z\": 1}|2024-01-02"
    );
    run(&db, "DELETE FROM audit").unwrap();
    run(&db, "UPDATE t SET id = 2, r = 1e20, \"Two words\" = NULL").unwrap();
    run(&db, "DELETE FROM t").unwrap();
    assert_eq!(
        rows(
            &db,
            "SELECT op, old_row ->> 'id', new_row ->> 'id', new_row ->> 'r', \
             new_row -> 'Two words', plain IS NULL FROM audit ORDER BY n"
        ),
        "UPDATE2|1|2|100000000000000000000|null|false, DELETE|2|NULL|NULL|NULL|true"
    );

    // A RECORD, and what is still refused.
    trigger(
        &db,
        "g",
        "BEFORE INSERT ON t FOR EACH ROW",
        "DECLARE r RECORD;
         BEGIN
             SELECT 5 AS five, 'x' AS x INTO r;
             RAISE EXCEPTION '% % %', to_json(r), to_jsonb(r), r.five = 5;
         END",
    );
    assert_eq!(
        error(&db, "INSERT INTO t (id) VALUES (9)"),
        r#"{"five":5,"x":"x"} {"x": "x", "five": 5} t"#
    );
    let other = function("h", "BEGIN RAISE NOTICE '%', hstore(NEW); RETURN NEW; END");
    assert!(error(&db, &other).contains("the whole row NEW"));
}
