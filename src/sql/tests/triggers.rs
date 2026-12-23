//! Triggers and their functions.

use super::*;
use crate::relational::{Events, Timing, Trigger, check_integrity, list_functions};

const FUNCTION: &str = "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN RETURN NEW; END;
$$";

/// A table with columns `a`, `b` and `c`, and a function `f`.
fn with(statements: &[&str]) -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (a INT PRIMARY KEY, b INT, c TEXT)",
        FUNCTION,
    ]
    .iter()
    .chain(statements)
    {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

fn triggers(db: &Db, table: &str) -> Vec<Trigger> {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(wait(check_integrity(&snapshot)).unwrap(), [""; 0]);
    wait(find_table(&snapshot, table)).unwrap().triggers
}

fn names(db: &Db) -> String {
    let triggers = triggers(db, "t");
    let names: Vec<_> = triggers.iter().map(|each| each.name.as_str()).collect();
    names.join(" ")
}

fn functions(db: &Db) -> Vec<(String, String)> {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    let functions = wait(list_functions(&snapshot)).unwrap().into_iter();
    functions.map(|each| (each.name, each.body)).collect()
}

#[test]
fn triggers_are_stored_as_written() {
    let db = with(&["CREATE TRIGGER z AFTER INSERT ON t EXECUTE FUNCTION f()"]);
    // NEW is not there for DELETE.
    let y = |events: &str| {
        format!(
            "CREATE TRIGGER y BEFORE {events} ON public.t FOR EACH ROW \
             WHEN ((NEW.b > 1) /* why */ AND (CASE WHEN new.a = 1 THEN true END)) \
             EXECUTE PROCEDURE public.f('It''s', 007, 1.50, Name, \"Name\");"
        )
    };
    assert!(error(&db, &y("DELETE OR INSERT")).contains("cannot use NEW"));
    run(&db, &y("UPDATE OF c, a OR INSERT")).unwrap();
    run(
        &db,
        "CREATE TRIGGER \"X\" AFTER UPDATE OR DELETE ON t FOR STATEMENT WHEN (1 = 1)
         EXECUTE FUNCTION f()",
    )
    .unwrap();

    // In the order of their names.
    let found = triggers(&db, "t");
    let [x, y, z] = &found[..] else {
        panic!("{found:?}")
    };
    assert_eq!((&*x.name, &*y.name, &*z.name), ("X", "y", "z"));
    assert_eq!((x.timing, x.for_each_row), (Timing::After, false));
    assert_eq!(x.condition.as_deref(), Some("1 = 1"));
    let events = |insert, update, delete| Events {
        insert,
        update,
        delete,
    };
    assert_eq!(x.events, events(false, true, true));
    assert_eq!((y.timing, y.for_each_row), (Timing::Before, true));
    assert_eq!(y.events, events(true, true, false));
    assert_eq!(y.update_columns, [2, 0]);
    assert_eq!(
        y.condition.as_deref(),
        Some("(NEW.b > 1)   AND (CASE WHEN new.a = 1 THEN true END)")
    );
    assert_eq!(y.arguments, ["It's", "7", "1.50", "name", "Name"]);
    assert_eq!((z.timing, z.for_each_row), (Timing::After, false));
    assert_eq!(
        (z.events, &z.condition),
        (events(true, false, false), &None)
    );
}

#[test]
fn functions_are_created_replaced_and_dropped() {
    let db = with(&[
        "CREATE OR REPLACE FUNCTION f() RETURNS trigger AS
             'BEGIN RAISE ''it''; END' LANGUAGE 'plpgsql'",
        "CREATE OR REPLACE FUNCTION public.\"G\"() RETURNS pg_catalog.trigger
             LANGUAGE plpgsql VOLATILE SECURITY DEFINER AS $x$ BEGIN RAISE $$;$$; END $x$;",
        "ALTER FUNCTION public.f() OWNER TO someone",
    ]);
    let function = |name: &str, body: &str| (name.to_owned(), body.to_owned());
    assert_eq!(
        functions(&db),
        [
            function("f", "BEGIN RAISE 'it'; END"),
            function("G", " BEGIN RAISE $$;$$; END ")
        ]
    );
    assert!(error(&db, FUNCTION).contains("already exists"));
    run(&db, "DROP FUNCTION f(), \"G\"").unwrap();
    assert_eq!(functions(&db), []);
    assert!(error(&db, "DROP FUNCTION f").contains("not found"));
    assert!(error(&db, "ALTER FUNCTION f() OWNER TO x").contains("not found"));
    run(&db, "DROP FUNCTION IF EXISTS f").unwrap();
}

#[test]
fn a_function_that_a_trigger_runs_is_only_dropped_with_it() {
    let db = with(&[
        "CREATE TRIGGER one AFTER INSERT ON t EXECUTE FUNCTION f()",
        "CREATE OR REPLACE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN END'",
        "CREATE TRIGGER two AFTER INSERT ON t EXECUTE FUNCTION g()",
    ]);
    let message = error(&db, "DROP FUNCTION f()");
    assert!(message.contains("needed by trigger \"one\""), "{message}");
    run(&db, "DROP FUNCTION f() CASCADE").unwrap();
    assert_eq!(names(&db), "two");
    // Its triggers go with a table, but not the functions.
    run(&db, "DROP TABLE t").unwrap();
    assert_eq!(functions(&db).len(), 1);
    run(&db, "DROP FUNCTION g()").unwrap();
}

#[test]
fn triggers_are_replaced_renamed_and_dropped() {
    let one = "CREATE TRIGGER one AFTER INSERT ON t EXECUTE FUNCTION f()";
    let db = with(&[
        one,
        "CREATE TRIGGER two AFTER INSERT ON t EXECUTE FUNCTION f()",
        "CREATE TABLE u (a INT)",
        // Each table has its own names.
        "CREATE TRIGGER one AFTER INSERT ON u EXECUTE FUNCTION f()",
    ]);
    assert!(error(&db, one).contains("already exists"));
    run(
        &db,
        "CREATE OR REPLACE TRIGGER one BEFORE DELETE ON t EXECUTE FUNCTION f()",
    )
    .unwrap();
    assert_eq!(triggers(&db, "t")[0].timing, Timing::Before);
    run(&db, "ALTER TRIGGER one ON t RENAME TO zero").unwrap();
    assert_eq!(names(&db), "two zero");
    assert!(error(&db, "ALTER TRIGGER zero ON t RENAME TO two").contains("already exists"));
    run(&db, "DROP TRIGGER zero ON t").unwrap();
    assert!(error(&db, "DROP TRIGGER zero ON t").contains("not found"));
    run(&db, "DROP TRIGGER IF EXISTS zero ON t").unwrap();
    run(&db, "DROP TRIGGER IF EXISTS zero ON missing CASCADE").unwrap();
    assert_eq!(names(&db), "two");
    assert_eq!(triggers(&db, "u").len(), 1);
}

#[test]
fn changes_of_a_table_keep_its_triggers_right() {
    let db = with(&[
        "CREATE TABLE u (x INT, a INT, b INT, c INT)",
        "CREATE TRIGGER one BEFORE UPDATE OF b ON u FOR EACH ROW WHEN (NEW.b > OLD.c)
             EXECUTE FUNCTION f()",
        "ALTER TABLE u DROP COLUMN x",
        "ALTER TABLE u RENAME COLUMN c TO \"new\"",
        "ALTER TABLE u RENAME COLUMN b TO d",
        "ALTER TABLE u ADD COLUMN e INT",
        "ALTER TABLE u ADD PRIMARY KEY (a)",
        "ALTER TABLE u RENAME TO v",
        "ALTER TABLE v ALTER COLUMN e TYPE TEXT",
    ]);
    let found = triggers(&db, "v");
    assert_eq!(found[0].update_columns, [1]);
    assert_eq!(found[0].condition.as_deref(), Some("NEW.d > OLD.new"));

    for column in ["d", "new"] {
        for change in ["DROP COLUMN \"{}\"", "ALTER COLUMN \"{}\" TYPE TEXT"] {
            let sql = format!("ALTER TABLE v {}", change.replace("{}", column));
            let message = error(&db, &sql);
            assert!(message.contains("needed by trigger"), "{sql}: {message}");
        }
    }
    run(&db, "ALTER TABLE v DROP COLUMN \"new\" CASCADE").unwrap();
    assert_eq!(triggers(&db, "v"), []);
}

/// Until triggers can run, a change must not leave them out.
#[test]
fn rows_of_a_table_with_triggers_do_not_change() {
    let db = with(&[
        "INSERT INTO t VALUES (1, 1, 'x')",
        "CREATE TABLE child (
             a INT PRIMARY KEY, t INT REFERENCES t ON DELETE CASCADE ON UPDATE CASCADE
         )",
        "INSERT INTO child VALUES (1, 1)",
        "CREATE TRIGGER one AFTER INSERT ON child EXECUTE FUNCTION f()",
    ]);
    let changes = [
        "INSERT INTO child VALUES (2, 1)",
        "INSERT INTO child VALUES (1, 1) ON CONFLICT DO NOTHING",
        "UPDATE child SET t = 1",
        "DELETE FROM child",
        "DELETE FROM t",
        "UPDATE t SET a = 2",
    ];
    for sql in changes {
        assert!(error(&db, sql).contains("not supported"), "{sql}");
    }
    let mut connection = db.connect(MAIN_BRANCH);
    let copy = connection.prepare("COPY child FROM STDIN").unwrap();
    wait(connection.copy(&copy, b"2\t1\n")).unwrap_err();
    run(&db, "ALTER TABLE child DISABLE TRIGGER one").unwrap();
    for sql in changes {
        run(&db, sql).unwrap();
    }
    run(&db, "ALTER TABLE child ENABLE TRIGGER USER").unwrap();
    assert!(error(&db, changes[0]).contains("not supported"));
    run(&db, "ALTER TABLE IF EXISTS missing DISABLE TRIGGER one").unwrap();
    assert!(error(&db, "ALTER TABLE child DISABLE TRIGGER two").contains("not found"));
}

#[test]
fn wrong_triggers_and_functions_are_refused() {
    let db = with(&["CREATE VIEW v AS SELECT a FROM t"]);
    let trigger = |rest: &str| format!("CREATE TRIGGER one {rest}");
    for (rest, reason) in [
        ("AFTER INSERT ON t EXECUTE FUNCTION g()", "\"g\" not found"),
        ("AFTER INSERT ON u EXECUTE FUNCTION f()", "\"u\" not found"),
        (
            "AFTER INSERT ON v EXECUTE FUNCTION f()",
            "not supported: triggers of views",
        ),
        (
            "AFTER UPDATE OF d ON t EXECUTE FUNCTION f()",
            "\"d\" not found",
        ),
        ("AFTER UPDATE OF a, a ON t EXECUTE FUNCTION f()", "twice"),
        ("AFTER INSERT OR INSERT ON t EXECUTE FUNCTION f()", "twice"),
        ("AFTER INSERT OF a ON t EXECUTE FUNCTION f()", "invalid SQL"),
        (
            "INSTEAD OF INSERT ON t EXECUTE FUNCTION f()",
            "not supported",
        ),
        ("AFTER TRUNCATE ON t EXECUTE FUNCTION f()", "not supported"),
        (
            "AFTER INSERT ON t REFERENCING NEW TABLE AS n EXECUTE FUNCTION f()",
            "not supported",
        ),
        ("AFTER INSERT ON t EXECUTE FUNCTION f", "invalid SQL"),
        ("AFTER INSERT ON t EXECUTE FUNCTION f() x", "invalid SQL"),
        (
            "AFTER INSERT ON t FOR EACH ROW WHEN (OLD.a = 1) EXECUTE FUNCTION f()",
            "cannot use OLD",
        ),
        (
            "AFTER UPDATE ON t WHEN (NEW.a = 1) EXECUTE FUNCTION f()",
            "not FOR EACH ROW",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN (NEW.d = 1) EXECUTE FUNCTION f()",
            "not found",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN (a = 1) EXECUTE FUNCTION f()",
            "more than one table",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN (NEW.a) EXECUTE FUNCTION f()",
            "invalid",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN (NEW.a IN (SELECT a FROM t)) EXECUTE FUNCTION f()",
            "a query or a parameter",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN ($1 = 1) EXECUTE FUNCTION f()",
            "a query or a parameter",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN () EXECUTE FUNCTION f()",
            "invalid SQL",
        ),
        (
            "AFTER UPDATE ON t FOR EACH ROW WHEN NEW.a = 1 EXECUTE FUNCTION f()",
            "invalid SQL",
        ),
    ] {
        let message = error(&db, &trigger(rest));
        assert!(message.contains(reason), "{rest}: {message}");
    }
    for (sql, reason) in [
        (
            "CREATE FUNCTION g(a INT) RETURNS trigger LANGUAGE plpgsql AS ''",
            "arguments",
        ),
        (
            "CREATE FUNCTION g() RETURNS int LANGUAGE plpgsql AS ''",
            "do not return trigger",
        ),
        (
            "CREATE FUNCTION g() RETURNS trigger LANGUAGE sql AS ''",
            "language sql",
        ),
        (
            "CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql",
            "no body",
        ),
        ("CREATE FUNCTION g() RETURNS trigger AS ''", "no LANGUAGE"),
        (
            "CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql STRICT AS ''",
            "not supported",
        ),
        (
            "CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS '' SET x = 1",
            "not supported",
        ),
        (
            "CREATE CONSTRAINT TRIGGER x AFTER INSERT ON t EXECUTE FUNCTION f()",
            "not supported",
        ),
        ("ALTER FUNCTION f() RENAME TO g", "not supported"),
        ("ALTER TABLE t DISABLE TRIGGER ALL", "not supported"),
        ("ALTER TABLE t ENABLE REPLICA TRIGGER one", "not supported"),
        ("ALTER TABLE t ENABLE ROW LEVEL SECURITY", "not supported"),
    ] {
        let message = error(&db, sql);
        assert!(message.contains(reason), "{sql}: {message}");
    }
    assert_eq!(names(&db), "");
}
