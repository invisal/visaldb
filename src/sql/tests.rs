use super::*;
use crate::{
    relational::{Type, find_table},
    store::{MAIN_BRANCH, MemoryStore},
    test_util::run as wait,
};

type Db = Database<MemoryStore>;

fn run(db: &Db, sql: &str) -> Result<QueryResult> {
    run_with(db, sql, &[])
}

fn run_with(db: &Db, sql: &str, parameters: &[Value]) -> Result<QueryResult> {
    wait(db.execute(MAIN_BRANCH, sql, parameters))
}

/// Returns the rows as text, such as `1|bob, 2|NULL`.
fn rows(db: &Db, sql: &str) -> String {
    let result = run(db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let rows = result.rows.iter().map(|row| {
        let values: Vec<_> = row.iter().map(show).collect();
        values.join("|")
    });
    rows.collect::<Vec<_>>().join(", ")
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Boolean(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Text(value) => value.clone(),
        Value::Blob(value) => format!("{value:?}"),
    }
}

fn error(db: &Db, sql: &str) -> String {
    match run(db, sql) {
        Ok(result) => panic!("{sql} returned {result:?}"),
        Err(error) => error.to_string(),
    }
}

fn users() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE users (
             id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INT, score REAL DEFAULT 1.5
         )",
        "INSERT INTO users VALUES (1, 'ann', 30, 2.5), (3, 'cat', NULL, 10), (2, 'bob', 25, NULL)",
        "INSERT INTO users (name, id) VALUES ('dan', 2 * 2)",
    ] {
        run(&db, sql).unwrap();
    }
    db
}

#[test]
fn select_returns_the_matching_rows() {
    let db = users();
    let all = "1|ann|30|2.5, 2|bob|25|NULL, 3|cat|NULL|10.0, 4|dan|NULL|1.5";
    assert_eq!(rows(&db, "SELECT * FROM users"), all);
    for (condition, expected) in [
        ("age > 26", "1"),
        ("NOT age > 26", "2"),
        ("age IS NULL", "3, 4"),
        ("age IS NOT NULL AND score IS NULL", "2"),
        ("name = 'bob' OR id = 4", "2, 4"),
        ("id BETWEEN 2 AND 3", "2, 3"),
        ("id NOT BETWEEN 2 AND 3", "1, 4"),
        ("id IN (4, 1, 9)", "1, 4"),
        ("name >= 'bob' AND name < 'd'", "2, 3"),
        ("id = 1.0", "1"),
        ("score > 2", "1, 3"),
        ("u.id % 2 = 0", "2, 4"),
        ("U.ID = -(-1)", "1"),
        ("age = NULL", ""),
        ("NULL", ""),
        ("true", "1, 2, 3, 4"),
        // The row without an age is unknown, so it is in neither of these.
        ("age IN (30, NULL)", "1"),
        ("age NOT IN (30, NULL)", ""),
        ("age NOT IN (30)", "2"),
    ] {
        let sql = format!("SELECT id FROM users AS u WHERE {condition}");
        assert_eq!(rows(&db, &sql), expected, "{condition}");
    }
}

#[test]
fn result_columns_have_names() {
    let db = users();
    let sql = "SELECT ID, id AS number, id  +1, *, (id), 2 IN (1, 2) FROM users WHERE id = 1";
    let result = run(&db, sql).unwrap();
    let expected = [
        "id",
        "number",
        "id +1",
        "id",
        "name",
        "age",
        "score",
        "id",
        "2 IN (1, 2)",
    ];
    assert_eq!(result.columns, expected);
    assert_eq!(rows(&db, sql), "1|1|2|1|ann|30|2.5|1|true");
}

#[test]
fn expressions_without_a_table() {
    let db = users();
    for (expression, expected) in [
        ("1 + 2 * 3", "7"),
        ("7 / 2", "3"),
        ("-7 / 2", "-3"),
        ("-7 % 2", "-1"),
        ("7 / 2.0", "3.5"),
        ("1 + NULL", "NULL"),
        ("NULL AND false", "false"),
        ("NULL AND true", "NULL"),
        ("NULL OR true", "true"),
        ("NOT NULL", "NULL"),
        ("NULL = NULL", "NULL"),
        ("NULL IS NULL", "true"),
        ("1 BETWEEN 2 AND NULL", "false"),
        ("3 BETWEEN NULL AND 2", "false"),
        ("2 BETWEEN 2 AND NULL", "NULL"),
        ("2 BETWEEN 1.5 AND 2", "true"),
        ("'a' < 'b'", "true"),
        ("9007199254740993 = 9007199254740992.0", "false"),
        ("X'00ff'", "[0, 255]"),
        ("'it''s'", "it's"),
        ("-9223372036854775808 % -1", "0"),
        // What comes after is not needed, so it is not an error.
        ("false AND 1 / 0 = 1", "false"),
    ] {
        assert_eq!(rows(&db, &format!("SELECT {expression}")), expected);
    }
    assert_eq!(rows(&db, "SELECT 1 WHERE false"), "");
    for (expression, expected) in [
        ("1 / 0", "division by zero"),
        ("1.0 % 0", "division by zero"),
        (
            "9223372036854775807 + 1",
            "the result is too large for an integer",
        ),
        (
            "-9223372036854775808 / -1",
            "the result is too large for an integer",
        ),
        ("1 = 'a'", "invalid query: cannot compare INTEGER with TEXT"),
        ("1 + 'a'", "invalid query: cannot calculate with TEXT"),
        (
            "1 AND true",
            "invalid query: AND and OR must be BOOLEAN, not INTEGER",
        ),
        ("NOT 1", "invalid query: NOT must be BOOLEAN, not INTEGER"),
        ("*", "invalid query: SELECT * needs a table"),
    ] {
        assert_eq!(error(&db, &format!("SELECT {expression}")), expected);
    }
}

#[test]
fn mistakes_are_reported() {
    let db = users();
    for (sql, expected) in [
        ("SELECT a FROM missing", "table \"missing\" not found"),
        ("SELECT a FROM users", "column \"a\" not found"),
        ("SELECT x.id FROM users", "column \"x.id\" not found"),
        // With an alias, the real name no longer works.
        (
            "SELECT users.id FROM users u",
            "column \"users.id\" not found",
        ),
        (
            "SELECT id FROM users WHERE id",
            "invalid query: a condition must be BOOLEAN, not INTEGER",
        ),
        ("INSERT INTO users VALUES (1, 'x', 1, 1)", "users"),
        ("INSERT INTO users (id, id) VALUES (8, 9)", "twice"),
        ("INSERT INTO users (id, name) VALUES (8)", "expected 2"),
        ("INSERT INTO users (id, name) VALUES (8, 1)", "wrong type"),
        ("INSERT INTO users (id) VALUES (8)", "cannot be NULL"),
        (
            "INSERT INTO users (id, name) VALUES (8, id)",
            "column \"id\" not found",
        ),
        ("CREATE TABLE users (id INT PRIMARY KEY)", "already exists"),
        ("CREATE TABLE t (a INT)", "a primary key is required"),
        (
            "CREATE TABLE t (a INT PRIMARY KEY DEFAULT 'x')",
            "wrong type",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn a_failed_insert_adds_no_rows() {
    let db = users();
    error(
        &db,
        "INSERT INTO users (id, name) VALUES (5, 'x'), (6, 'y'), (1, 'z')",
    );
    assert_eq!(rows(&db, "SELECT id FROM users"), "1, 2, 3, 4");
    let result = run(
        &db,
        "INSERT INTO users (id, name) VALUES (5, 'x'), (6, 'y')",
    );
    assert_eq!(result.unwrap().changes, 2);
    assert_eq!(rows(&db, "SELECT id FROM users"), "1, 2, 3, 4, 5, 6");
}

#[test]
fn parameters_are_only_values() {
    let db = users();
    let name = Value::Text("x'); DROP TABLE users; --".into());
    let sql = "INSERT INTO users (id, name, age) VALUES (?, ?, ?)";
    run_with(&db, sql, &[Value::Integer(9), name.clone(), Value::Null]).unwrap();
    let sql = "SELECT name, $2 FROM users WHERE id = $1";
    let result = run_with(&db, sql, &[Value::Integer(9), Value::Real(0.5)]).unwrap();
    assert_eq!(result.rows, [[name, Value::Real(0.5)]]);

    let wrong_count = run_with(&db, sql, &[Value::Integer(9)]);
    assert!(matches!(
        wrong_count,
        Err(Error::WrongParameterCount {
            expected: 2,
            found: 1
        })
    ));
    let wrong_type = run_with(&db, "SELECT 1 WHERE 1 = ?", &[Value::Text("1".into())]);
    assert!(matches!(wrong_type, Err(Error::InvalidQuery(_))));
}

#[test]
fn tables_are_created_as_written() {
    let db = users();
    let sql = "CREATE TABLE IF NOT EXISTS \"Odd name\" (
        a BOOLEAN, b BIGINT NOT NULL UNIQUE, c DOUBLE PRECISION DEFAULT 1 + 1, d VARCHAR,
        e BLOB DEFAULT X'01', PRIMARY KEY (d, b), CONSTRAINT pair UNIQUE (a, c)
    )";
    run(&db, sql).unwrap();
    run(&db, sql).unwrap();
    run(&db, "CREATE INDEX by_e ON \"Odd name\" (e, b ASC)").unwrap();
    run(&db, "CREATE INDEX IF NOT EXISTS by_e ON \"Odd name\" (a)").unwrap();

    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    let table = wait(find_table(&snapshot, "odd NAME")).unwrap();
    let columns = table.columns.iter();
    let columns: Vec<_> = columns
        .map(|column| {
            (
                &*column.name,
                column.column_type,
                column.not_null,
                show(&column.default),
            )
        })
        .collect();
    let expected = [
        ("a", Type::Boolean, false, "NULL".to_owned()),
        ("b", Type::Integer, true, "NULL".to_owned()),
        ("c", Type::Real, false, "2.0".to_owned()),
        ("d", Type::Text, true, "NULL".to_owned()),
        ("e", Type::Blob, false, "[1]".to_owned()),
    ];
    assert_eq!(columns, expected);
    assert_eq!(table.primary_key, [3, 1]);
    let indexes = table.indexes.iter();
    let indexes: Vec<_> = indexes
        .map(|index| (&*index.name, &*index.columns, index.unique))
        .collect();
    let expected = [
        ("Odd name_b_key", &[1][..], true),
        ("pair", &[0, 2], true),
        ("by_e", &[4, 1], false),
    ];
    assert_eq!(indexes, expected);

    run(&db, "INSERT INTO \"odd name\" (d, b) VALUES ('x', 1)").unwrap();
    let error = error(&db, "INSERT INTO \"odd name\" (d, b) VALUES ('y', 1)");
    assert!(error.contains("Odd name_b_key"), "{error}");
}

#[test]
fn branches_are_separate() {
    let db = users();
    wait(db.store().create_branch("dev", MAIN_BRANCH)).unwrap();
    let insert = "INSERT INTO users (id, name) VALUES (5, 'eve')";
    wait(db.execute("dev", insert, &[])).unwrap();
    assert_eq!(rows(&db, "SELECT id FROM users"), "1, 2, 3, 4");
    let result = wait(db.execute("dev", "SELECT id FROM users", &[])).unwrap();
    assert_eq!(result.rows.len(), 5);
}

#[test]
fn deep_expressions_are_rejected_without_a_crash() {
    let db = users();
    let sql = format!("SELECT 1{}", " + 1".repeat(90));
    assert_eq!(rows(&db, &sql), "91");
    let condition = vec!["id = 1"; 900].join(" OR ");
    let sql = format!("SELECT id FROM users WHERE {condition}");
    assert_eq!(rows(&db, &sql), "1");
    let sql = format!("SELECT 1{}", " + 1".repeat(1_900));
    assert!(error(&db, &sql).contains("too deeply"));
}
