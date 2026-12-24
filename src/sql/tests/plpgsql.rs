//! The language of functions. These tests call a function directly, without a trigger.

use std::sync::Arc;

use super::*;
use crate::{
    Raised, Severity,
    relational::{Event, Events, Timing, Trigger, UnknownFields},
    sql::plpgsql::{About, Rows, parse},
};

fn tables() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (
             id INT PRIMARY KEY, name VARCHAR(5), price DECIMAL(8, 2), code CHAR(3), at TIMESTAMP
         )",
        "CREATE TABLE log (n BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, what TEXT, id INT)",
        "CREATE TABLE u (id INT PRIMARY KEY, name TEXT, total INT)",
        "INSERT INTO u VALUES (1, 'one', 10), (2, 'two', 20), (3, NULL, 30)",
        "CREATE VIEW v AS SELECT id AS key, total FROM u",
    ] {
        run(&db, sql).unwrap();
    }
    db
}

struct Called {
    /// The returned row.
    row: String,
    messages: Vec<Raised>,
}

/// Calls a function for an update of `1, 'old', 1.50` to `1, 'new', 2.00`.
fn call(db: &Db, body: &str) -> Result<Called> {
    call_for(db, body, Event::Update)
}

fn call_for(db: &Db, body: &str, event: Event) -> Result<Called> {
    let body = parse(body)?;
    let mut txn = wait(db.write(MAIN_BRANCH))?;
    let table = Arc::new(wait(find_table(&*txn, "t"))?);
    let trigger = Trigger {
        name: "Check_t".into(),
        function: "f".into(),
        timing: Timing::Before,
        for_each_row: true,
        events: Events::default(),
        update_columns: Vec::new(),
        condition: None,
        arguments: vec!["first".into(), "7".into()],
        is_disabled: false,
        unknown: UnknownFields::default(),
    };
    let about = About {
        trigger: &trigger,
        table: &table,
        event,
    };
    let row = |name: &str, price| {
        Some(vec![
            Value::Integer(1),
            Value::Text(name.into()),
            Value::Decimal(Decimal::new(price, 2)),
            Value::Text("ab".into()),
            Value::Null,
        ])
    };
    let rows = Rows {
        old: row("old", 150).filter(|_| event != Event::Insert),
        new: row("new", 200).filter(|_| event != Event::Delete),
    };
    let messages = Messages::default();
    let session = pg::Session::default();
    let given = Given {
        parameters: &[],
        variables: None,
        session: &session,
        messages: &messages,
        depth: 0,
    };
    let called = body.call(&mut txn, &about, rows, given);
    let row = wait(send(called))?;
    wait(txn.commit())?;
    let row = row.map(|row| row.iter().map(show).collect::<Vec<_>>().join("|"));
    Ok(Called {
        row: row.unwrap_or_else(|| "NULL".into()),
        messages: messages.take(),
    })
}

/// The server moves what it runs to other threads.
fn send<F: Future + Send>(future: F) -> F {
    future
}

/// Returns the row for `BEGIN {steps} RETURN NEW; END`.
fn returned(db: &Db, steps: &str) -> String {
    match call(db, &format!("BEGIN {steps} RETURN NEW; END;")) {
        Ok(called) => called.row,
        Err(error) => panic!("{steps}: {error}"),
    }
}

/// Returns an expression as the text that RAISE makes of it.
fn value(db: &Db, declarations: &str, expression: &str) -> String {
    let body =
        format!("DECLARE {declarations} BEGIN RAISE NOTICE '%', {expression}; RETURN NULL; END");
    match call(db, &body) {
        Ok(called) => called.messages[0].message.clone(),
        Err(error) => format!("error: {error}"),
    }
}

fn failure(db: &Db, body: &str) -> String {
    match call(db, body) {
        Ok(called) => panic!("{body} returned {}", called.row),
        Err(error) => error.to_string(),
    }
}

#[test]
fn new_can_be_changed_and_returned() {
    let db = tables();
    assert_eq!(returned(&db, ""), "1|new|2.00|ab|NULL");
    assert_eq!(
        returned(
            &db,
            "NEW.name := upper(NEW.name); new.\"price\" = NEW.price * 2 + OLD.price;"
        ),
        "1|NEW|5.50|ab|NULL"
    );
    // As a column stores it. Unlike in INSERT, all casts are possible.
    assert_eq!(
        returned(
            &db,
            "NEW.price := 1.005; NEW.name := 12; NEW.id := '7'; NEW.code := 'x  ';
             NEW.at := '2024-02-03';"
        ),
        "7|12|1.01|x|2024-02-03 00:00:00"
    );
    assert_eq!(
        returned(&db, "NEW.id := NULL; NULL;"),
        "NULL|new|2.00|ab|NULL"
    );
    assert!(failure(&db, "BEGIN NEW.name := 'longer'; END").contains("more than 5"));
    assert!(failure(&db, "BEGIN NEW.id := 'x'; END").contains("not a valid"));
    assert!(failure(&db, "BEGIN NEW.other := 1; END").contains("\"new.other\" not found"));
    assert_eq!(
        call(&db, "BEGIN RETURN OLD; END").unwrap().row,
        "1|old|1.50|ab|NULL"
    );
    assert_eq!(call(&db, "BEGIN RETURN NULL; END").unwrap().row, "NULL");
    assert!(failure(&db, "BEGIN END").contains("without RETURN"));
}

#[test]
fn a_row_that_is_not_there_is_null() {
    let db = tables();
    let insert = call_for(
        &db,
        "BEGIN IF OLD.id IS NULL THEN NEW.name := substr(TG_OP, 1, 3); END IF; RETURN NEW; END",
        Event::Insert,
    );
    assert!(insert.unwrap().row.starts_with("1|INS|"));
}

#[test]
fn if_runs_the_first_branch_that_is_true() {
    let db = tables();
    let body = "IF NEW.price > 100 THEN NEW.id := 1;
        ELSIF NEW.price > 1 THEN
            IF (CASE WHEN NEW.id = 1 THEN true ELSE false END) THEN
                NEW.id := 2;
            END IF;
        ELSEIF true THEN NEW.id := 3;
        ELSE NEW.id := 4;
        END IF;";
    assert_eq!(returned(&db, body), "2|new|2.00|ab|NULL");
    assert_eq!(
        returned(&db, "IF NULL THEN NEW.id := 2; ELSE NEW.id := 3; END IF;"),
        "3|new|2.00|ab|NULL"
    );
    // RETURN ends all of it.
    assert_eq!(
        call(
            &db,
            "BEGIN IF true THEN RETURN OLD; END IF; RETURN NEW; END"
        )
        .unwrap()
        .row,
        "1|old|1.50|ab|NULL"
    );
    assert!(failure(&db, "BEGIN IF 1 THEN END IF; END").contains("must be a BOOLEAN"));
}

#[test]
fn variables_have_the_type_of_their_declaration() {
    let db = tables();
    for (declaration, expression, expected) in [
        ("a INT;", "a", "<NULL>"),
        (
            "a INT := 5; b BIGINT DEFAULT a + 1; c CONSTANT int = b * 2;",
            "c",
            "12",
        ),
        ("a integer := 2.5;", "a", "3"),
        ("a NUMERIC(6, 2) := 1.005;", "a", "1.01"),
        ("a numeric := 1.10;", "a", "1.10"),
        ("a double precision := 1.5;", "a + 1", "2.5"),
        (
            "a VARCHAR(3) NOT NULL := 'abc'; -- why\n /* or */",
            "a || 'd'",
            "abcd",
        ),
        (
            "a timestamp with time zone := '2024-01-01 00:00:00+00';",
            "a",
            "2024-01-01 00:00:00+00",
        ),
        (
            "a t.name%TYPE := 'abcde'; b public.t.price%TYPE := 2;",
            "a || b",
            "abcde2.00",
        ),
        ("a t%ROWTYPE;", "a.name", "<NULL>"),
        ("a CHAR(5) := 'x';", "a = 'x  '", "true"),
        ("a TEXT := 'x'; DECLARE b TEXT := 'y';", "a || b", "xy"),
        ("a INT;", "a IS NULL AND NOT FOUND", "true"),
        ("\"A b\" INT := 1;", "\"A b\"", "1"),
        (
            "a VARCHAR(2) := 'abc';",
            "a",
            "error: text for column \"a\" has more than 2 characters",
        ),
        (
            "a INT NOT NULL := NULL;",
            "a",
            "error: column \"a\" cannot be NULL",
        ),
        (
            "r RECORD;",
            "r.a",
            "error: invalid query: row \"r\" has no value yet",
        ),
        ("a x%ROWTYPE;", "1", "error: table \"x\" not found"),
        ("a t.x%TYPE;", "1", "error: column \"x\" not found"),
    ] {
        assert_eq!(
            value(&db, declaration, expression),
            expected,
            "{declaration}"
        );
    }
}

#[test]
fn a_function_knows_why_it_runs() {
    let db = tables();
    for (expression, expected) in [
        ("TG_OP", "UPDATE"),
        ("TG_NAME", "Check_t"),
        ("TG_WHEN || ' ' || tg_level", "BEFORE ROW"),
        ("TG_TABLE_SCHEMA || '.' || TG_TABLE_NAME", "public.t"),
        ("TG_NARGS", "2"),
        ("TG_ARGV[0] || TG_ARGV[ 1 ]", "first7"),
        ("TG_ARGV[2]", "<NULL>"),
        (
            "TG_RELID = (SELECT oid FROM pg_class WHERE relname = 't')",
            "true",
        ),
        (
            "TG_OP IN ('INSERT', 'UPDATE') AND NEW.name <> OLD.name",
            "true",
        ),
        ("current_user", "visaldb"),
    ] {
        assert_eq!(value(&db, "", expression), expected, "{expression}");
    }
}

#[test]
fn whole_rows_can_be_compared() {
    let db = tables();
    for (expression, expected) in [
        ("NEW IS DISTINCT FROM OLD", "true"),
        ("OLD.* IS DISTINCT FROM NEW.*", "true"),
        ("NEW.* IS NOT DISTINCT FROM old.* OR false", "false"),
        ("NOT NEW.* IS DISTINCT FROM NEW.*", "true"),
        ("NEW.name IS DISTINCT FROM OLD.name", "true"),
        ("NEW.at IS DISTINCT FROM OLD.at", "false"),
        ("NEW.at IS NOT DISTINCT FROM NULL", "true"),
    ] {
        assert_eq!(value(&db, "", expression), expected, "{expression}");
    }
}

#[test]
fn statements_use_variables() {
    let db = tables();
    let body = "DECLARE
            factor INT := 2;
        BEGIN
            INSERT INTO log (what, id) VALUES (TG_OP || ' ' || OLD.name, factor);
            INSERT INTO log (what, id) SELECT u.name, u.total * factor FROM u WHERE u.id = NEW.id;
            UPDATE u SET total = total + (factor * NEW.price)::INT WHERE id = OLD.id + 1;
            IF NOT FOUND THEN RAISE 'not found'; END IF;
            DELETE FROM u WHERE id = 3 AND EXISTS (
                SELECT 1 FROM u AS other WHERE other.id = u.id AND other.total > factor
            );
            DELETE FROM u WHERE id > 100;
            IF FOUND THEN RAISE 'found'; END IF;
            RETURN NEW;
        END";
    call(&db, body).unwrap();
    assert_eq!(
        rows(&db, "SELECT what, id FROM log ORDER BY n"),
        "UPDATE old|2, one|20"
    );
    assert_eq!(rows(&db, "SELECT id, total FROM u"), "1|10, 2|24");
}

#[test]
fn a_whole_row_can_be_inserted() {
    let db = tables();
    run(
        &db,
        "CREATE TABLE audit (op TEXT, id INT, name TEXT, price DECIMAL(8, 2), code TEXT, at TIMESTAMP)",
    )
    .unwrap();
    call(
        &db,
        "BEGIN INSERT INTO audit SELECT 'D', OLD.*; INSERT INTO audit SELECT 'I', new.*;
         RETURN NULL; END",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM audit"),
        "D|1|old|1.50|ab|NULL, I|1|new|2.00|ab|NULL"
    );
}

#[test]
fn queries_store_their_result() {
    let db = tables();
    for (declaration, query, expression, expected) in [
        (
            "a INT; b TEXT;",
            "SELECT total, name INTO a, b FROM u WHERE id = 2",
            "a || b",
            "20two",
        ),
        (
            "a INT;",
            "SELECT INTO a total FROM u ORDER BY id DESC",
            "a",
            "30",
        ),
        (
            "a INT := 1;",
            "SELECT total INTO a FROM u WHERE id = 9",
            "a IS NULL AND NOT FOUND",
            "true",
        ),
        ("a INT;", "SELECT count(*) FROM u INTO STRICT a", "a", "3"),
        (
            "a INT;",
            "SELECT total INTO a FROM u WHERE id = 1 UNION SELECT 5 ORDER BY 1",
            "a",
            "5",
        ),
        (
            "r RECORD;",
            "SELECT *, 1 AS more INTO r FROM u WHERE id = 1",
            "r.name || r.more",
            "one1",
        ),
        (
            "r RECORD; s RECORD;",
            "SELECT 1 AS a INTO r; s := r; s.a := 2",
            "r.a + s.a",
            "3",
        ),
        ("r RECORD;", "r := OLD", "r.name", "old"),
        (
            "r u%ROWTYPE;",
            "SELECT * INTO r FROM u WHERE id = 2; r.total := 5",
            "r.total || r.name",
            "5two",
        ),
        (
            "a INT;",
            "INSERT INTO u (id, total) VALUES (9, 90) RETURNING total + id INTO a",
            "a",
            "99",
        ),
        (
            "a INT;",
            "UPDATE u SET total = 0 WHERE id = 1 RETURNING total INTO a",
            "a",
            "0",
        ),
        ("a INT;", "a := total FROM u WHERE id = 2", "a", "20"),
        (
            "a INT;",
            "a := (SELECT sum(total) FROM u WHERE u.id < OLD.id + 2)",
            "a",
            "30",
        ),
        (
            "a INT;",
            "PERFORM 1 FROM u WHERE id = OLD.id",
            "FOUND",
            "true",
        ),
        ("a INT;", "PERFORM 1 FROM u WHERE false", "FOUND", "false"),
        // A view does not know the variables, and has names of its own.
        (
            "total INT := 1; b INT;",
            "SELECT v.key INTO b FROM v WHERE v.key = 2",
            "b",
            "2",
        ),
        (
            "a INT; n INT := 2;",
            "SELECT v.key INTO a FROM v WHERE v.key IN (SELECT key FROM v WHERE key = n)",
            "a",
            "2",
        ),
        (
            "a INT;",
            "SELECT total INTO STRICT a FROM u WHERE id = 100",
            "a",
            "error: query returned no rows",
        ),
        (
            "a INT;",
            "SELECT total INTO STRICT a FROM u",
            "a",
            "error: query returned more than one row",
        ),
        (
            "a INT;",
            "DELETE FROM u RETURNING id INTO a",
            "a",
            "error: query returned more than one row",
        ),
        (
            "a INT;",
            "a := total FROM u",
            "a",
            "error: a subquery that is used as a value returned more than one row",
        ),
    ] {
        let db_of_this = tables();
        let body = format!(
            "DECLARE {declaration} BEGIN {query}; RAISE NOTICE '%', {expression}; RETURN NULL; END"
        );
        let found = match call(&db_of_this, &body) {
            Ok(called) => called.messages[0].message.clone(),
            Err(error) => format!("error: {error}"),
        };
        assert_eq!(found, expected, "{query}");
    }
    assert_eq!(rows(&db, "SELECT count(*) FROM u"), "3");
}

/// As in PostgreSQL, a name that could be both is an error and never a guess.
#[test]
fn a_name_is_a_variable_or_a_column() {
    let db = tables();
    for (query, is_error) in [
        ("PERFORM 1 FROM u WHERE total = 1", true),
        ("PERFORM 1 FROM u WHERE u.total = 1", false),
        (
            "PERFORM 1 FROM u WHERE id IN (SELECT total FROM u AS x)",
            true,
        ),
        (
            "PERFORM 1 FROM u WHERE EXISTS (SELECT 1 FROM t WHERE t.id = total)",
            true,
        ),
        ("PERFORM 1 FROM t WHERE id = total", false),
        ("UPDATE u SET total = 1", false),
        ("UPDATE u SET total = total + 1", true),
        ("INSERT INTO u (id, total) VALUES (total, total)", false),
        ("PERFORM 1 FROM v WHERE v.key = 1", false),
        ("PERFORM 1 FROM v WHERE total = 1", true),
    ] {
        let body = format!("DECLARE total INT := 50; BEGIN {query}; RETURN NULL; END");
        match call(&db, &body) {
            Err(error) => {
                assert!(is_error, "{query}: {error}");
                let error = error.to_string();
                assert!(
                    error.contains("a variable of the function or a column"),
                    "{error}"
                );
            }
            Ok(_) => assert!(!is_error, "{query}"),
        }
    }
    assert!(failure(&db, "BEGIN PERFORM 1 FROM u WHERE x = 1; END").contains("\"x\" not found"));
}

#[test]
fn variables_find_rows_with_an_index() {
    let db = tables();
    // Reading only its row does not conflict with a change of another one.
    let body = "BEGIN UPDATE u SET total = 1 WHERE id = NEW.id; RETURN NULL; END";
    let mut other = wait(db.write(MAIN_BRANCH)).unwrap();
    let change = Prepared::new("UPDATE u SET total = 2 WHERE id = 3").unwrap();
    let session = pg::Session::default();
    let given = Given {
        parameters: &[],
        variables: None,
        session: &session,
        messages: &Messages::default(),
        depth: 0,
    };
    wait(execute::run(&mut other, &change, given)).unwrap();
    call(&db, body).unwrap();
    wait(other.commit()).unwrap();
    assert_eq!(rows(&db, "SELECT total FROM u"), "1, 20, 2");
}

#[test]
fn raise_makes_messages_and_errors() {
    let db = tables();
    let raise = |raise: &str| {
        let body = format!("BEGIN RAISE {raise}; RETURN NULL; END");
        match call(&db, &body) {
            Ok(called) => called.messages.into_iter().next(),
            Err(Error::Raised(raised)) => Some(*raised),
            Err(error) => panic!("{raise}: {error}"),
        }
    };
    let raised = |severity, code: &str, message: &str| Raised {
        severity,
        code: code.into(),
        message: message.into(),
        detail: None,
        hint: None,
    };
    use Severity::{Error as Failed, Info, Notice, Warning};
    for (statement, expected) in [
        ("'no'", Some(raised(Failed, "P0001", "no"))),
        (
            "EXCEPTION 'a % is 100%%, %', 1 + 1, NULL",
            Some(raised(Failed, "P0001", "a 2 is 100%, <NULL>")),
        ),
        (
            "NOTICE '% %', NEW.name, coalesce(NEW.id, 2)",
            Some(raised(Notice, "00000", "new 1")),
        ),
        ("INFO E'a\\nb'", Some(raised(Info, "00000", "a\nb"))),
        ("WARNING $x$it's$x$", Some(raised(Warning, "01000", "it's"))),
        ("DEBUG 'x'", None),
        ("LOG 'x'", None),
        (
            "unique_violation",
            Some(raised(Failed, "23505", "unique_violation")),
        ),
        ("SQLSTATE '22012'", Some(raised(Failed, "22012", "22012"))),
        (
            "EXCEPTION 'x' USING ERRCODE = 'check_violation', DETAIL = 'id ' || NEW.id, HINT := 'h'",
            Some(Raised {
                detail: Some("id 1".into()),
                hint: Some("h".into()),
                ..raised(Failed, "23514", "x")
            }),
        ),
        (
            "USING MESSAGE = 'm', ERRCODE = 'AB123'",
            Some(raised(Failed, "AB123", "m")),
        ),
    ] {
        assert_eq!(raise(statement), expected, "{statement}");
    }
    // Nothing of it is saved after an error.
    failure(&db, "BEGIN DELETE FROM u; RAISE 'x'; END");
    assert_eq!(rows(&db, "SELECT count(*) FROM u"), "3");
}

#[test]
fn what_could_not_run_is_refused_when_the_function_is_created() {
    let db = tables();
    for (body, reason) in [
        ("", "expected BEGIN"),
        ("BEGIN", "END"),
        ("BEGIN RETURN NEW END", "expected ;"),
        ("BEGIN RETURN NEW; END; x", "the end of the function"),
        ("BEGIN RETURN; END", "expected NEW, OLD or NULL"),
        ("BEGIN RETURN 1; END", "not supported: RETURN of"),
        (
            "BEGIN RETURN QUERY SELECT 1; END",
            "not supported: RETURN of",
        ),
        ("BEGIN x := 1; END", "not a variable that can be assigned"),
        ("BEGIN x.a := 1; END", "not a row"),
        (
            "BEGIN TG_OP := 'x'; END",
            "not a variable that can be assigned",
        ),
        ("BEGIN NEW := OLD; END", "not supported: assigning to a row"),
        (
            "DECLARE a CONSTANT INT := 1; BEGIN a := 2; END",
            "is a constant",
        ),
        ("DECLARE a INT; a TEXT; BEGIN END", "declared twice"),
        ("DECLARE a INT NOT NULL; BEGIN END", "needs a default"),
        ("DECLARE a money; BEGIN END", "not supported: type"),
        ("DECLARE a INT[]; BEGIN END", "not supported: type"),
        (
            "DECLARE new INT; BEGIN END",
            "not supported: a variable called new",
        ),
        ("DECLARE a ALIAS FOR b; BEGIN END", "not supported: ALIAS"),
        (
            "DECLARE a CURSOR FOR SELECT 1; BEGIN END",
            "not supported: ALIAS and CURSOR",
        ),
        ("<<a>> BEGIN END", "not supported: labels"),
        (
            "BEGIN LOOP EXIT; END LOOP; END",
            "not supported: LOOP in a function",
        ),
        (
            "BEGIN FOR a IN 1..2 LOOP END LOOP; END",
            "not supported: FOR",
        ),
        (
            "BEGIN WHILE true LOOP END LOOP; END",
            "not supported: WHILE",
        ),
        (
            "BEGIN CASE 1 WHEN 1 THEN END CASE; END",
            "not supported: CASE",
        ),
        ("BEGIN EXECUTE 'x'; END", "not supported: EXECUTE"),
        ("BEGIN BEGIN END; END", "not supported: BEGIN"),
        (
            "BEGIN GET DIAGNOSTICS a = ROW_COUNT; END",
            "not supported: GET",
        ),
        (
            "BEGIN NULL; EXCEPTION WHEN others THEN NULL; END",
            "not supported: EXCEPTION",
        ),
        ("BEGIN IF a THEN NULL; END; END", "expected IF"),
        ("BEGIN IF THEN NULL; END IF; END", "expected an expression"),
        ("BEGIN SELECT 1; END", "needs INTO"),
        ("BEGIN DELETE FROM u RETURNING id; END", "needs INTO"),
        (
            "DECLARE a INT; BEGIN DELETE FROM u INTO a; END",
            "needs a statement that returns",
        ),
        ("BEGIN CREATE TABLE x (a INT); END", "not supported: CREATE"),
        ("BEGIN COMMIT; END", "not supported: COMMIT"),
        ("BEGIN UPDATE u SET; END", "invalid SQL"),
        ("BEGIN PERFORM $1; END", "no parameters"),
        ("BEGIN PERFORM ?; END", "no parameters"),
        ("BEGIN PERFORM lead(1) OVER (); END", "not supported"),
        (
            "BEGIN PERFORM to_jsonb(NEW); END",
            "not supported: the whole row NEW",
        ),
        ("BEGIN PERFORM TG_ARGV[a]; END", "not supported: TG_ARGV"),
        ("BEGIN RAISE; END", "not supported: RAISE without"),
        (
            "BEGIN RAISE '%'; END",
            "1 places for values, but there are 0",
        ),
        (
            "BEGIN RAISE 'x', 1; END",
            "0 places for values, but there are 1",
        ),
        ("BEGIN RAISE nonsense; END", "the error code \"nonsense\""),
        (
            "BEGIN RAISE 'x' USING ERRCODE = 'nonsense'; END",
            "the error code \"nonsense\"",
        ),
        ("BEGIN RAISE 'x' USING MESSAGE = 'y'; END", "MESSAGE twice"),
        (
            "BEGIN RAISE 'x' USING TABLE = 'y'; END",
            "not supported: RAISE with TABLE",
        ),
        ("BEGIN 'x'; END", "expected a statement"),
        ("BEGIN 'x", "invalid SQL"),
    ] {
        let sql = format!("CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $f${body}$f$");
        let message = error(&db, &sql);
        assert!(message.contains(reason), "{body}: {message}");
    }
    let deep = "IF true THEN ".repeat(5_000);
    assert!(parse(&format!("BEGIN {deep}")).is_err());
}

#[test]
fn distinct_from_is_never_null() {
    let db = tables();
    for (expression, expected) in [
        ("1 IS DISTINCT FROM 1", "false"),
        ("1 IS DISTINCT FROM NULL", "true"),
        ("NULL IS DISTINCT FROM NULL", "false"),
        ("1 IS NOT DISTINCT FROM NULL", "false"),
        ("NULL IS NOT DISTINCT FROM NULL", "true"),
        ("1.0 IS NOT DISTINCT FROM 1", "true"),
    ] {
        assert_eq!(
            rows(&db, &format!("SELECT {expression}")),
            expected,
            "{expression}"
        );
    }
    assert_eq!(
        rows(&db, "SELECT id FROM u WHERE name IS DISTINCT FROM 'one'"),
        "2, 3"
    );
    run(&db, "CREATE INDEX u_name ON u (name)").unwrap();
    assert_eq!(
        rows(&db, "SELECT id FROM u WHERE name IS NOT DISTINCT FROM NULL"),
        "3"
    );
    // An index without NULL does not have all rows of these.
    run(&db, "DROP INDEX u_name").unwrap();
    run(
        &db,
        "CREATE INDEX u_some ON u (name) WHERE name IS NOT NULL",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT id FROM u WHERE name IS DISTINCT FROM 'one'"),
        "2, 3"
    );
}
