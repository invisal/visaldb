use super::*;
use crate::{
    Error,
    relational::{Decimal, Type, drop_table, find_table},
    store::{MAIN_BRANCH, MemoryStore},
    test_util::run as wait,
};

mod alter;
mod blocks;
mod firing;
mod frameworks;
mod functions;
mod gaps;
mod guides;
mod interrupt;
mod keep;
mod like_postgres;
mod memory;
mod names;
mod plpgsql;
mod queue;
mod rows_read;
mod search;
mod series;
mod times;
mod triggers;
mod writes;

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
        Value::Decimal(value) => value.to_string(),
        Value::Timestamp(value) => value.to_string(),
        Value::Date(value) => value.to_string(),
        Value::Uuid(value) => value.to_string(),
        Value::Json(value) => value.as_str().to_owned(),
        Value::Jsonb(value) => value.as_str().to_owned(),
        Value::Instant(value) => format!("{value}+00"),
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
        "2 in (1, 2)",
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
                show(&column.default.value(Default::default()).unwrap()),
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

/// Runs a statement, and returns how many rows it changed.
fn change(db: &Db, sql: &str) -> u64 {
    run(db, sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .changes
}

#[test]
fn update_changes_the_matching_rows() {
    let db = users();
    assert_eq!(
        change(
            &db,
            "UPDATE users SET age = age + 1, score = id WHERE id < 3"
        ),
        2
    );
    let expected = "1|ann|31|1.0, 2|bob|26|2.0, 3|cat|NULL|10.0, 4|dan|NULL|1.5";
    assert_eq!(rows(&db, "SELECT * FROM users"), expected);

    // Every value comes from the row as it was before.
    run(&db, "CREATE TABLE pair (id INT PRIMARY KEY, a INT, b INT)").unwrap();
    run(&db, "INSERT INTO pair VALUES (1, 10, 20)").unwrap();
    assert_eq!(
        change(&db, "UPDATE pair AS p SET a = b, b = a WHERE p.id = 1"),
        1
    );
    assert_eq!(rows(&db, "SELECT * FROM pair"), "1|20|10");

    assert_eq!(change(&db, "UPDATE users SET age = 1 WHERE id = 99"), 0);
    assert_eq!(change(&db, "UPDATE users SET age = NULL"), 4);
    assert_eq!(
        rows(&db, "SELECT id FROM users WHERE age IS NULL"),
        "1, 2, 3, 4"
    );
    let sql = "UPDATE users SET name = ? WHERE id = ?";
    run_with(&db, sql, &[Value::Text("zoe".into()), Value::Integer(2)]).unwrap();
    assert_eq!(rows(&db, "SELECT name FROM users WHERE id = 2"), "zoe");
}

#[test]
fn update_can_move_keys_onto_each_other() {
    let db = users();
    run(&db, "CREATE UNIQUE INDEX by_name ON users (name)").unwrap();
    assert_eq!(change(&db, "UPDATE users SET id = id + 1"), 4);
    assert_eq!(
        rows(&db, "SELECT id, name FROM users"),
        "2|ann, 3|bob, 4|cat, 5|dan"
    );
    assert_eq!(change(&db, "UPDATE users SET id = 7 - id"), 4);
    assert_eq!(
        rows(&db, "SELECT id, name FROM users"),
        "2|dan, 3|cat, 4|bob, 5|ann"
    );
    assert_eq!(rows(&db, "SELECT id FROM users WHERE name = 'cat'"), "3");

    run(
        &db,
        "CREATE TABLE places (id INT PRIMARY KEY, place INT UNIQUE)",
    )
    .unwrap();
    run(&db, "INSERT INTO places VALUES (1, 1), (2, 2), (3, 3)").unwrap();
    assert_eq!(change(&db, "UPDATE places SET place = place + 1"), 3);
    assert_eq!(rows(&db, "SELECT * FROM places"), "1|2, 2|3, 3|4");
    assert_eq!(rows(&db, "SELECT id FROM places WHERE place = 3"), "2");

    // Two rows would get the same value, or one that another row keeps.
    for sql in [
        "UPDATE users SET id = 1",
        "UPDATE users SET name = 'x'",
        "UPDATE users SET id = id + 2 WHERE id < 4",
        "UPDATE users SET name = 'ann' WHERE id = 2",
    ] {
        let error = run(&db, sql).unwrap_err();
        assert!(
            matches!(error, Error::DuplicateKey(_) | Error::DuplicateValue(_)),
            "{sql}: {error}"
        );
    }
    assert_eq!(
        rows(&db, "SELECT id, name FROM users"),
        "2|dan, 3|cat, 4|bob, 5|ann"
    );
}

#[test]
fn update_changes_a_row_only_once() {
    let db = users();
    run(&db, "CREATE INDEX by_age ON users (age)").unwrap();
    let values: Vec<_> = (10..2_000).map(|id| format!("({id}, 'x', {id})")).collect();
    let sql = format!(
        "INSERT INTO users (id, name, age) VALUES {}",
        values.join(", ")
    );
    run(&db, &sql).unwrap();
    // This moves each row ahead in the index that it is found with.
    let plan = rows(
        &db,
        "EXPLAIN UPDATE users SET age = age + 100 WHERE age >= 1900",
    );
    assert!(plan.contains("by_age"), "{plan}");
    assert_eq!(
        change(&db, "UPDATE users SET age = age + 100 WHERE age >= 1900"),
        100
    );
    assert_eq!(
        rows(&db, "SELECT id FROM users WHERE age = 1999 OR age = 2099"),
        "1999"
    );
}

#[test]
fn delete_removes_the_matching_rows() {
    let db = users();
    run(&db, "CREATE INDEX by_age ON users (age)").unwrap();
    assert_eq!(change(&db, "DELETE FROM users WHERE age = 30 OR id = 4"), 2);
    assert_eq!(rows(&db, "SELECT id FROM users"), "2, 3");
    assert_eq!(rows(&db, "SELECT id FROM users WHERE age = 30"), "");
    assert_eq!(change(&db, "DELETE FROM users WHERE NULL"), 0);
    assert_eq!(change(&db, "DELETE FROM users u WHERE u.id = 2"), 1);
    assert_eq!(change(&db, "DELETE FROM users"), 1);
    assert_eq!(rows(&db, "SELECT * FROM users"), "");
}

#[test]
fn wrong_updates_change_nothing() {
    let db = users();
    let before = rows(&db, "SELECT * FROM users");
    for (sql, expected) in [
        (
            "UPDATE users SET missing = 1",
            "column \"missing\" not found",
        ),
        (
            "UPDATE users SET age = missing",
            "column \"missing\" not found",
        ),
        ("UPDATE missing SET age = 1", "table \"missing\" not found"),
        ("DELETE FROM missing", "table \"missing\" not found"),
        ("UPDATE users SET age = 1, AGE = 2", "twice"),
        // Known from the types, even if no row matches.
        ("UPDATE users SET age = 'x' WHERE id = 99", "wrong type"),
        ("UPDATE users SET age = 1.5 WHERE id = 99", "wrong type"),
        (
            "UPDATE users SET name = NULL WHERE id > 1",
            "cannot be NULL",
        ),
        // Only fails at the third row.
        ("UPDATE users SET age = 10 / (id - 3)", "division by zero"),
        (
            "DELETE FROM users WHERE 10 / (id - 3) < 0",
            "division by zero",
        ),
        ("UPDATE users SET age = 1 WHERE id", "must be BOOLEAN"),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(rows(&db, "SELECT * FROM users"), before);
}

#[test]
fn updates_at_the_same_time_are_not_lost() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE counters (id INT PRIMARY KEY, n INT)").unwrap();
    run(&db, "INSERT INTO counters VALUES (1, 0), (2, 0)").unwrap();
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let db = &db;
            scope.spawn(move || {
                for i in 0..100 {
                    let id = 1 + (thread + i) % 2;
                    let sql = format!("UPDATE counters SET n = n + 1 WHERE id = {id}");
                    // Waiting for a turn can return `Pending`.
                    let update = db.execute(MAIN_BRANCH, &sql, &[]);
                    assert_eq!(crate::test_util::block_on(update).unwrap().changes, 1);
                }
            });
        }
    });
    assert_eq!(rows(&db, "SELECT n FROM counters"), "200, 200");
}

#[test]
fn order_by_sorts_the_rows() {
    let db = users();
    for (order, expected) in [
        ("name DESC", "4, 3, 2, 1"),
        // NULL is smaller than everything else, unless the query says otherwise.
        ("age, id", "3, 4, 2, 1"),
        ("age DESC, id DESC", "1, 2, 4, 3"),
        ("age NULLS LAST, id", "2, 1, 3, 4"),
        ("age DESC NULLS FIRST, id", "3, 4, 1, 2"),
        ("score - id", "2, 4, 1, 3"),
        ("-id", "4, 3, 2, 1"),
        ("id % 2, u.id DESC", "4, 2, 3, 1"),
        ("id, id DESC", "1, 2, 3, 4"),
        ("NULL, id", "1, 2, 3, 4"),
    ] {
        let sql = format!("SELECT id FROM users u ORDER BY {order}");
        assert_eq!(rows(&db, &sql), expected, "{order}");
    }
    // Finds several rows by their key, which is not the order that is asked for.
    let sql = "SELECT id FROM users WHERE id IN (1, 4, 2) ORDER BY name DESC";
    assert_eq!(rows(&db, sql), "4, 2, 1");
    // Names and numbers of columns in the result.
    let sql = "SELECT name, -id AS age FROM users ORDER BY age LIMIT 2";
    assert_eq!(rows(&db, sql), "dan|-4, cat|-3");
    assert_eq!(
        rows(&db, "SELECT name, id % 2 FROM users ORDER BY 2, 1 DESC"),
        "dan|0, bob|0, cat|1, ann|1"
    );
    assert_eq!(
        rows(&db, "SELECT * FROM users WHERE id < 3 ORDER BY 2 DESC"),
        "2|bob|25|NULL, 1|ann|30|2.5"
    );
    let result = run(&db, "SELECT 1 + 1 ORDER BY 1 LIMIT 1").unwrap();
    assert_eq!(
        (result.columns, result.rows),
        (vec!["1 + 1".into()], vec![vec![Value::Integer(2)]])
    );
    for (sql, expected) in [
        (
            "SELECT id FROM users ORDER BY 2",
            "ORDER BY 2 is not a column of the result",
        ),
        (
            "SELECT id FROM users ORDER BY 0",
            "ORDER BY 0 is not a column of the result",
        ),
        (
            "SELECT id FROM users ORDER BY missing",
            "column \"missing\" not found",
        ),
    ] {
        assert!(error(&db, sql).contains(expected), "{sql}");
    }
}

#[test]
fn limit_returns_some_of_the_rows() {
    let db = users();
    for (limit, expected) in [
        ("LIMIT 2", "1, 2"),
        ("LIMIT 2 OFFSET 1", "2, 3"),
        ("OFFSET 3", "4"),
        ("LIMIT 1 + 1", "1, 2"),
        ("LIMIT 0", ""),
        ("WHERE id > 1 LIMIT 2 OFFSET 1", "3, 4"),
        (
            "WHERE id IN (1, 3, 4) ORDER BY id DESC LIMIT 1 OFFSET 1",
            "3",
        ),
        ("WHERE id IN (1, 3, 4) ORDER BY id DESC OFFSET 2", "1"),
        ("LIMIT 9 OFFSET 9", ""),
        ("LIMIT 9223372036854775807 OFFSET 2", "3, 4"),
        ("ORDER BY id DESC LIMIT 2", "4, 3"),
        ("ORDER BY id DESC LIMIT 2 OFFSET 3", "1"),
        ("ORDER BY id DESC LIMIT 0", ""),
    ] {
        let sql = format!("SELECT id FROM users {limit}");
        assert_eq!(rows(&db, &sql), expected, "{limit}");
    }
    for limit in [
        "LIMIT -1",
        "LIMIT 1.5",
        "LIMIT 'a'",
        "LIMIT NULL",
        "LIMIT 1 OFFSET -1",
    ] {
        let error = error(&db, &format!("SELECT id FROM users {limit}"));
        assert!(
            error.contains("must be an integer that is not negative"),
            "{limit}: {error}"
        );
    }
    error(&db, "SELECT id FROM users LIMIT id");
    assert_eq!(rows(&db, "SELECT 1 LIMIT 1 OFFSET 1"), "");
    // Nothing after the last row that is needed is read.
    assert_eq!(rows(&db, "SELECT 1 / (id - 3) FROM users LIMIT 1"), "0");
}

fn sales() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE sales (id INT PRIMARY KEY, shop TEXT, item INT, price REAL)",
        "CREATE INDEX by_item ON sales (item)",
        "INSERT INTO sales VALUES
             (1, 'b', 7, 1.5), (2, 'a', 7, 2.0), (3, 'b', NULL, 0.5), (4, NULL, 8, NULL),
             (5, 'a', 8, 4.0), (6, NULL, 7, 1.0)",
    ] {
        run(&db, sql).unwrap();
    }
    db
}

#[test]
fn group_by_makes_one_row_of_each_group() {
    let db = sales();
    for (sql, expected) in [
        // All rows are one group, also if there are none.
        (
            "SELECT count(*), count(item), sum(item), avg(item), min(shop), max(price) FROM sales",
            "6|5|37|7.4|a|4.0",
        ),
        (
            "SELECT count(*), count(item), sum(item), avg(item), min(shop), max(price) FROM sales WHERE id > 9",
            "0|0|NULL|NULL|NULL|NULL",
        ),
        ("SELECT count(*) FROM sales WHERE id > 9 GROUP BY shop", ""),
        ("SELECT count(*) + 1, 5", "2|5"),
        ("SELECT count(*) WHERE false", "0"),
        // NULL is a group like any other.
        (
            "SELECT shop, count(*), sum(price) FROM sales GROUP BY shop ORDER BY shop",
            "NULL|2|1.0, a|2|6.0, b|2|2.0",
        ),
        (
            "SELECT item, shop, count(*) FROM sales GROUP BY shop, item ORDER BY shop, item",
            "7|NULL|1, 8|NULL|1, 7|a|1, 8|a|1, NULL|b|1, 7|b|1",
        ),
        (
            "SELECT count(DISTINCT item), sum(DISTINCT item), count(DISTINCT shop), avg(DISTINCT item) FROM sales",
            "2|15|2|7.5",
        ),
        ("SELECT count(ALL shop) FROM sales", "4"),
        // Expressions of keys, and keys that are expressions.
        (
            "SELECT id % 2 + 1, (id % 2) * 10, sum(id) FROM sales GROUP BY id % 2 ORDER BY 1",
            "1|0|12, 2|10|9",
        ),
        (
            "SELECT id % 2 AS odd, count(*) FROM sales GROUP BY odd ORDER BY odd DESC",
            "1|3, 0|3",
        ),
        (
            "SELECT id % 2, count(*) FROM sales GROUP BY 1 ORDER BY 1",
            "0|3, 1|3",
        ),
        // The column of the table comes before the alias.
        (
            "SELECT -item AS id, count(*) FROM sales GROUP BY id, item LIMIT 1",
            "-7|1",
        ),
        ("SELECT sum(id * 2) / count(*) FROM sales", "7"),
        // HAVING and ORDER BY can have aggregates that are not returned.
        (
            "SELECT shop FROM sales GROUP BY shop HAVING sum(price) > 1 ORDER BY max(id) DESC",
            "a, b",
        ),
        (
            "SELECT shop FROM sales GROUP BY shop HAVING shop IS NOT NULL ORDER BY shop LIMIT 1 OFFSET 1",
            "b",
        ),
        ("SELECT shop FROM sales GROUP BY shop LIMIT 1 OFFSET 1", "a"),
        ("SELECT 1 FROM sales HAVING count(*) > 6", ""),
        ("SELECT 1 FROM sales HAVING count(*) > 5", "1"),
        ("SELECT shop FROM sales GROUP BY shop LIMIT 0", ""),
        // The order of an index gives these.
        ("SELECT min(item) FROM sales", "7"),
        ("SELECT max(item) FROM sales", "8"),
        ("SELECT min(id), min(id) + 1 FROM sales WHERE id > 2", "3|4"),
        ("SELECT max(item) FROM sales WHERE item IS NULL", "NULL"),
        ("SELECT count(*) FROM sales WHERE item IN (7, 9, 8)", "5"),
        ("SELECT count(*) FROM sales WHERE item < 8", "3"),
        (
            "SELECT count(*) FROM sales WHERE item < 8 OR id = 5 OR id = 1",
            "4",
        ),
        ("SELECT count(*) FROM sales LIMIT 1 OFFSET 1", ""),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    let names = run(
        &db,
        "SELECT DISTINCT count(*), Sum( id ) AS total, shop FROM sales GROUP BY shop",
    );
    assert_eq!(names.unwrap().columns, ["count(*)", "total", "shop"]);

    let outside = "cannot be used here";
    for (sql, expected) in [
        (
            "SELECT shop, count(*) FROM sales",
            "column shop must be in GROUP BY",
        ),
        (
            "SELECT * FROM sales GROUP BY shop",
            "column id must be in GROUP BY",
        ),
        (
            "SELECT shop FROM sales GROUP BY shop ORDER BY id",
            "column id must be in GROUP BY",
        ),
        (
            "SELECT shop FROM sales GROUP BY shop HAVING id > 1",
            "column id must be in GROUP BY",
        ),
        ("SELECT id FROM sales WHERE count(*) > 1", outside),
        ("SELECT sum(count(*)) FROM sales", outside),
        ("SELECT id FROM sales LIMIT count(*)", outside),
        ("UPDATE sales SET item = count(*)", outside),
        ("INSERT INTO sales (id) VALUES (count(*))", outside),
        (
            "SELECT count(*) FROM sales GROUP BY count(*)",
            "GROUP BY cannot use",
        ),
        (
            "SELECT count(*) FROM sales GROUP BY 1",
            "GROUP BY cannot use",
        ),
        (
            "SELECT shop FROM sales GROUP BY 2",
            "GROUP BY 2 is not a column of the result",
        ),
        ("SELECT sum(shop) FROM sales", "cannot calculate with TEXT"),
        (
            "SELECT sum(id + 9223372036854775800) FROM sales",
            "too large",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    // Only the result has to fit.
    let sql = "SELECT sum(x) FROM big";
    run(&db, "CREATE TABLE big (id INT PRIMARY KEY, x BIGINT)").unwrap();
    run(
        &db,
        "INSERT INTO big VALUES (1, 9223372036854775807), (2, 5), (3, -6)",
    )
    .unwrap();
    assert_eq!(rows(&db, sql), "9223372036854775806");
}

#[test]
fn real_sums_do_not_depend_on_the_order() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE r (id INT PRIMARY KEY, x REAL)").unwrap();
    run(
        &db,
        "INSERT INTO r VALUES (1, 1e100), (2, 1), (3, -1e100), (4, 1e300), (5, -0.0), (6, 0.0)",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT sum(x), avg(x) FROM r WHERE id < 4"),
        "1.0|0.3333333333333333"
    );
    assert_eq!(
        rows(&db, "SELECT sum(x * 1e200) FROM r WHERE id IN (2, 4)"),
        "inf"
    );
    assert_eq!(
        rows(&db, "SELECT count(*) FROM r WHERE id > 4 GROUP BY x"),
        "2"
    );
}

#[test]
fn distinct_returns_equal_rows_once() {
    let db = sales();
    for (sql, expected) in [
        ("SELECT DISTINCT shop FROM sales", "b, a, NULL"),
        (
            "SELECT DISTINCT shop FROM sales ORDER BY shop DESC",
            "b, a, NULL",
        ),
        (
            "SELECT DISTINCT shop, item FROM sales ORDER BY 2, 1 LIMIT 3",
            "b|NULL, NULL|7, a|7",
        ),
        // These count rows of the result.
        ("SELECT DISTINCT shop FROM sales LIMIT 2", "b, a"),
        (
            "SELECT DISTINCT shop FROM sales LIMIT 2 OFFSET 1",
            "a, NULL",
        ),
        (
            "SELECT DISTINCT shop FROM sales ORDER BY shop LIMIT 1 OFFSET 1",
            "a",
        ),
        ("SELECT DISTINCT count(*) FROM sales GROUP BY shop", "2"),
        ("SELECT ALL item FROM sales WHERE id < 3", "7, 7"),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    let error = error(&db, "SELECT DISTINCT shop FROM sales ORDER BY id");
    assert!(error.contains("with DISTINCT"), "{error}");
}

#[test]
fn counting_sees_the_changes_of_the_transaction() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE n (id INT PRIMARY KEY, x INT)").unwrap();
    run(&db, "CREATE INDEX by_x ON n (x)").unwrap();
    let values: Vec<_> = (0..20_000).map(|i| format!("({i}, {i})")).collect();
    run(&db, &format!("INSERT INTO n VALUES {}", values.join(", "))).unwrap();

    let mut connection = db.connect(MAIN_BRANCH);
    let mut execute = |sql: &str| wait(connection.execute(sql, &[])).unwrap().rows;
    execute("BEGIN");
    for sql in [
        "DELETE FROM n WHERE id >= 5000 AND id < 9000",
        "DELETE FROM n WHERE id = 15000",
        "INSERT INTO n VALUES (-1, -1), (30000, 3)",
        "UPDATE n SET x = x + 10000 WHERE id < 50",
    ] {
        execute(sql);
        // The condition that is always true makes it look at every row.
        for condition in [
            "id >= 0",
            "x < 12000",
            "id > 100 AND id <= 16000",
            "x >= 4000",
        ] {
            let sql = format!("SELECT count(*) FROM n WHERE {condition}");
            assert_eq!(
                execute(&sql),
                execute(&format!("{sql} AND id = id + 0")),
                "{sql}"
            );
        }
        assert_eq!(
            execute("SELECT count(*) FROM n"),
            execute("SELECT count(id) FROM n")
        );
    }
}

#[test]
fn the_smallest_and_largest_see_the_changes_of_the_transaction() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE n (id INT PRIMARY KEY)").unwrap();
    let values: Vec<_> = (0..2_000).map(|i| format!("({i})")).collect();
    run(&db, &format!("INSERT INTO n VALUES {}", values.join(", "))).unwrap();
    let mut connection = db.connect(MAIN_BRANCH);
    let mut execute = |sql: &str| wait(connection.execute(sql, &[])).unwrap().rows;
    let of = |values: [i64; 3]| vec![values.map(Value::Integer).to_vec()];
    let sql = "SELECT min(id), max(id), count(*) FROM n";
    execute("BEGIN");
    assert_eq!(execute(sql), of([0, 1999, 2000]));
    execute("DELETE FROM n WHERE id < 10 OR id > 1500");
    assert_eq!(execute(sql), of([10, 1500, 1491]));
    execute("INSERT INTO n VALUES (-5), (9000)");
    assert_eq!(execute(sql), of([-5, 9000, 1493]));
    execute("DELETE FROM n");
    assert_eq!(
        execute(sql),
        [[Value::Null, Value::Null, Value::Integer(0)]]
    );
}

#[test]
fn the_smallest_and_largest_conflict_with_new_ones() {
    for (id, conflicts) in [(-1, true), (3_000, true), (1_000, false)] {
        let db = Database::new(MemoryStore::new());
        run(&db, "CREATE TABLE n (id INT PRIMARY KEY)").unwrap();
        run(&db, "CREATE TABLE found (id INT PRIMARY KEY)").unwrap();
        let values = (0..2_000).filter(|i| *i != 1_000).map(|i| format!("({i})"));
        let values = values.collect::<Vec<_>>().join(", ");
        run(&db, &format!("INSERT INTO n VALUES {values}")).unwrap();
        let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
        wait(one.execute("BEGIN", &[])).unwrap();
        wait(one.execute("SELECT min(id), max(id) FROM n", &[])).unwrap();
        wait(one.execute("INSERT INTO found VALUES (1)", &[])).unwrap();
        wait(other.execute(&format!("INSERT INTO n VALUES ({id})"), &[])).unwrap();
        let result = wait(one.execute("COMMIT", &[]));
        assert_eq!(result.is_err(), conflicts, "{id}: {result:?}");
    }
}

#[test]
fn counting_conflicts_with_new_rows() {
    let db = sales();
    let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(one.execute("SELECT count(*) FROM sales", &[])).unwrap();
    wait(one.execute("UPDATE sales SET item = 6 WHERE id = 1", &[])).unwrap();
    wait(other.execute("INSERT INTO sales (id) VALUES (100)", &[])).unwrap();
    let result = wait(one.execute("COMMIT", &[]));
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
}

#[test]
fn large_values_are_read_between_small_ones() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE l (id INT PRIMARY KEY, t TEXT)").unwrap();
    let mut connection = db.connect(MAIN_BRANCH);
    let mut execute = |sql: &str, parameters: &[Value]| {
        let result = wait(connection.execute(sql, parameters));
        result.unwrap_or_else(|error| panic!("{sql}: {error}")).rows
    };
    execute("BEGIN", &[]);
    let text = |id: i64| match id % 3 {
        0 => format!("{id}").repeat(2_000),
        _ => format!("{id}"),
    };
    for id in 0..300 {
        let row = [Value::Integer(id), Value::Text(text(id))];
        execute("INSERT INTO l VALUES (?, ?)", &row);
    }
    // First with the changes in memory, and then from the store.
    for _ in 0..2 {
        let ids: Vec<_> = (0..300).filter(|id| id % 2 == 0).collect();
        let mut expected: Vec<_> = ids.iter().map(|id| vec![Value::Text(text(*id))]).collect();
        let sql = "SELECT t FROM l WHERE id % 2 = 0 ORDER BY id";
        assert!(execute(sql, &[]) == expected);
        expected.reverse();
        assert!(execute(&format!("{sql} DESC"), &[]) == expected);
        assert!(execute(&format!("{sql} DESC LIMIT 9 OFFSET 7"), &[]) == expected[7..16]);
        let found = execute("SELECT count(*), max(id) FROM l WHERE t > '1'", &[]);
        let matching = (0..300).filter(|id| text(*id).as_str() > "1").count() as i64;
        assert_eq!(found, [[Value::Integer(matching), Value::Integer(299)]]);
        execute("COMMIT", &[]);
        execute("BEGIN", &[]);
    }
}

/// Users 1 to 4 with orders, of which 3 has none. Order 14 has no user.
fn shop() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, city INT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INT, amount REAL)",
        "CREATE TABLE cities (id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO users VALUES (1, 'Ann', 1), (2, 'Bob', 2), (3, 'Cid', NULL), (4, 'Dan', 1)",
        "INSERT INTO orders VALUES (10, 1, 5.0), (11, 2, 2.0), (12, 1, 1.0), (13, 4, 4.0),
            (14, NULL, 3.0)",
        "INSERT INTO cities VALUES (1, 'Rome'), (2, 'Oslo'), (3, 'Lima')",
    ] {
        run(&db, sql).unwrap();
    }
    db
}

#[test]
fn join_combines_matching_rows() {
    let db = shop();
    let check = |db: &Db| {
        let join = "SELECT name, o.id FROM users u JOIN orders AS o ON o.user_id = u.id";
        let all = "Ann|10, Ann|12, Bob|11, Dan|13";
        assert_eq!(rows(db, &format!("{join} ORDER BY o.user_id, o.id")), all);
        assert_eq!(rows(db, &format!("{join} WHERE amount > 4.5")), "Ann|10");
        assert_eq!(rows(db, &format!("{join} AND amount > 4.5")), "Ann|10");
        assert_eq!(
            rows(db, &format!("{join} ORDER BY amount LIMIT 2 OFFSET 1")),
            "Bob|11, Dan|13"
        );
        // The same with other words.
        for from in [
            "users u INNER JOIN orders o ON u.id = o.user_id",
            "users u, orders o WHERE u.id = o.user_id",
            "orders o CROSS JOIN users u WHERE u.id = o.user_id",
        ] {
            let sql = format!("SELECT name, o.id FROM {from} ORDER BY 1, 2");
            assert_eq!(rows(db, &sql), all);
        }

        let cities = "SELECT c.name, count(*), sum(amount) FROM orders o
            JOIN users u ON u.id = o.user_id JOIN cities c ON u.city = c.id
            GROUP BY c.name ORDER BY c.name";
        assert_eq!(rows(db, cities), "Oslo|1|2.0, Rome|3|10.0");
        // A table with itself.
        let same = "SELECT a.name, b.name FROM users a JOIN users b ON a.city = b.city
            WHERE a.id < b.id";
        assert_eq!(rows(db, same), "Ann|Dan");
        assert_eq!(rows(db, "SELECT count(*) FROM users, orders"), "20");
        let largest = "SELECT max(o.id) FROM orders o JOIN users u ON u.id = o.user_id";
        assert_eq!(rows(db, largest), "13");
    };
    check(&db);
    run(&db, "CREATE INDEX by_user ON orders (user_id)").unwrap();
    check(&db);
}

#[test]
fn left_join_keeps_rows_without_a_match() {
    let db = shop();
    let check = |db: &Db| {
        let join = "SELECT u.name, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id";
        let order = "ORDER BY u.id, o.id";
        assert_eq!(
            rows(db, &format!("{join} {order}")),
            "Ann|10, Ann|12, Bob|11, Cid|NULL, Dan|13"
        );
        // ON decides what matches, and WHERE what is in the result.
        assert_eq!(
            rows(db, &format!("{join} AND o.amount > 3 {order}")),
            "Ann|10, Bob|NULL, Cid|NULL, Dan|13"
        );
        assert_eq!(
            rows(db, &format!("{join} AND u.id = 1 {order}")),
            "Ann|10, Ann|12, Bob|NULL, Cid|NULL, Dan|NULL"
        );
        assert_eq!(
            rows(db, &format!("{join} WHERE o.amount > 3 {order}")),
            "Ann|10, Dan|13"
        );
        assert_eq!(rows(db, &format!("{join} WHERE o.id IS NULL")), "Cid|NULL");
        assert_eq!(
            rows(db, &format!("{join} AND false WHERE u.id < 3 {order}")),
            "Ann|NULL, Bob|NULL"
        );

        let counts = "SELECT u.name, count(o.id) FROM users u
            LEFT OUTER JOIN orders o ON o.user_id = u.id GROUP BY u.name ORDER BY 1";
        assert_eq!(rows(db, counts), "Ann|2, Bob|1, Cid|0, Dan|1");
        // One row of the second table, but all of the first.
        let one = "SELECT o.id, u.name FROM orders o LEFT JOIN users u ON u.id = 1
            WHERE o.id < 12 ORDER BY o.id";
        assert_eq!(rows(db, one), "10|Ann, 11|Ann");
        // A column that only the ON of a later table uses.
        let chain = "SELECT o.id, c.name FROM orders o LEFT JOIN users u ON u.id = o.user_id
            LEFT JOIN cities c ON c.id = u.city AND o.amount < 5 ORDER BY o.id";
        assert_eq!(
            rows(db, chain),
            "10|NULL, 11|Oslo, 12|Rome, 13|Rome, 14|NULL"
        );
    };
    check(&db);
    run(&db, "CREATE INDEX by_user ON orders (user_id)").unwrap();
    check(&db);
}

#[test]
fn join_returns_the_columns_of_all_tables() {
    let db = shop();
    let from = "FROM users u JOIN cities ON u.city = cities.id WHERE u.id = 2";
    let result = run(&db, &format!("SELECT * {from}")).unwrap();
    assert_eq!(result.columns, ["id", "name", "city", "id", "name"]);
    assert_eq!(rows(&db, &format!("SELECT * {from}")), "2|Bob|2|2|Oslo");
    assert_eq!(
        rows(&db, &format!("SELECT cities.*, u.id {from}")),
        "2|Oslo|2"
    );
    assert_eq!(rows(&db, "SELECT U.* FROM users u WHERE id = 2"), "2|Bob|2");

    for (sql, expected) in [
        (
            "SELECT id FROM users JOIN cities ON city = cities.id",
            "column id is in more than one table",
        ),
        (
            "SELECT 1 FROM users JOIN users ON true",
            "users is in FROM twice",
        ),
        ("SELECT users.id FROM users u", "ColumnNotFound"),
        ("SELECT x.* FROM users u", "TableNotFound"),
        // ON can only use the tables before it.
        (
            "SELECT 1 FROM users u JOIN orders o ON c.id = 1 JOIN cities c ON true",
            "ColumnNotFound",
        ),
        ("SELECT 1 FROM users u JOIN orders o ON o.id", "a condition"),
    ] {
        let found = format!("{:?}", run(&db, sql).unwrap_err());
        assert!(found.contains(expected), "{sql}: {found}");
    }
}

#[test]
fn join_compares_integers_with_reals() {
    let db = Database::new(MemoryStore::new());
    let large = i64::MAX;
    for sql in [
        "CREATE TABLE a (i BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE b (r REAL PRIMARY KEY, n REAL)",
        &format!("INSERT INTO a VALUES (0, 0), (2, 2), (3, NULL), ({large}, {large})"),
        "INSERT INTO b VALUES (0.0, -0.0), (2.0, 2.0), (2.5, 2.5), (3.0, NULL),
            (9223372036854775808.0, 9223372036854775808.0)",
    ] {
        run(&db, sql).unwrap();
    }
    for (on, expected) in [
        ("a.i = b.r", "0|0.0, 2|2.0, 3|3.0"),
        ("a.n = b.n", "0|0.0, 2|2.0"),
        ("a.n = b.r", "0|0.0, 2|2.0"),
        ("a.i = b.n", "0|0.0, 2|2.0"),
    ] {
        let sql = format!("SELECT i, r FROM a JOIN b ON {on} ORDER BY i");
        assert_eq!(rows(&db, &sql), expected, "{on}");
    }
    // For one row, the other is looked up by its key.
    for (key, expected) in [("2.0", "2|2.0"), ("2.5", ""), ("9223372036854775808.0", "")] {
        let sql = format!("SELECT i, r FROM b JOIN a ON i = r WHERE r = {key}");
        let plan = rows(&db, &format!("EXPLAIN {sql}"));
        assert!(plan.contains("join: search a by primary key"), "{plan}");
        assert_eq!(rows(&db, &sql), expected, "{key}");
    }
}

#[test]
fn join_uses_the_cheapest_way() {
    let db = shop();
    let values = |range: std::ops::Range<i64>, row: &dyn Fn(i64) -> String| {
        range.map(row).collect::<Vec<_>>().join(", ")
    };
    let users = values(100..1100, &|id| format!("({id}, 'x', {})", id % 3));
    run(&db, &format!("INSERT INTO users VALUES {users}")).unwrap();
    let orders = values(100..5100, &|id| format!("({id}, {}, 1.0)", 100 + id % 1000));
    run(&db, &format!("INSERT INTO orders VALUES {orders}")).unwrap();
    let plan = |sql: &str| rows(&db, &format!("EXPLAIN {sql}"));

    let one = "SELECT * FROM orders o JOIN users u ON u.id = o.user_id WHERE o.id = 200";
    let by_key = "join: search users by primary key (id =), about 1 rows for each";
    assert!(plan(one).contains(by_key), "{}", plan(one));
    // Without an index, a hash table is better than reading all for each row.
    let of_user = "SELECT o.id FROM users u JOIN orders o ON o.user_id = u.id WHERE u.id = 100";
    assert!(plan(of_user).contains("hash table"), "{}", plan(of_user));
    let all = "SELECT u.name, o.amount FROM orders o JOIN users u ON u.id = o.user_id";
    assert!(plan(all).contains("hash table: read all of users"));
    // The first rows in order need neither a hash table nor sorting.
    let first = format!("{all} ORDER BY o.id DESC LIMIT 3");
    assert!(plan(&first).contains(by_key), "{}", plan(&first));
    assert!(!plan(&first).contains("sort"));

    run(&db, "CREATE INDEX by_user ON orders (user_id)").unwrap();
    let by_index = "join: search orders by index by_user (user_id =), without reading the \
        table, about 5 rows for each";
    assert!(plan(of_user).contains(by_index), "{}", plan(of_user));
    assert_eq!(rows(&db, of_user), "1000, 2000, 3000, 4000, 5000");
}

#[test]
fn join_sees_the_changes_of_the_transaction() {
    let db = shop();
    let mut connection = db.connect(MAIN_BRANCH);
    let mut run = |sql: &str| wait(connection.execute(sql, &[])).unwrap();
    run("BEGIN");
    run("INSERT INTO orders VALUES (15, 3, 6.0)");
    run("DELETE FROM orders WHERE user_id = 1");
    let sql = "SELECT u.id, o.id FROM users u JOIN orders o ON o.user_id = u.id ORDER BY 2";
    let found: Vec<_> = run(sql).rows.iter().map(|row| row[0].clone()).collect();
    assert_eq!(found, [2, 4, 3].map(Value::Integer));
    run("COMMIT");
}

#[test]
fn prepared_statements_run_with_other_parameters() {
    let db = shop();
    let join = "SELECT u.name, o.id FROM orders o JOIN users u ON u.id = o.user_id
        WHERE u.id = ? ORDER BY o.id";
    let prepared = db.prepare(join).unwrap();
    for id in [1, 3, 2, 1] {
        let parameters = [Value::Integer(id)];
        let result = wait(db.run(MAIN_BRANCH, &prepared, &parameters));
        assert_eq!(
            result.unwrap(),
            run_with(&db, join, &parameters).unwrap(),
            "{id}"
        );
    }
    assert!(matches!(
        wait(db.run(MAIN_BRANCH, &prepared, &[])),
        Err(Error::WrongParameterCount {
            expected: 1,
            found: 0
        })
    ));

    // In a transaction, and the same one in another connection.
    let insert = db.prepare("INSERT INTO cities VALUES (?, ?)").unwrap();
    let begin = db.prepare("BEGIN").unwrap();
    let mut connection = db.connect(MAIN_BRANCH);
    wait(connection.run(&begin, &[])).unwrap();
    for id in 10..20 {
        let values = [Value::Integer(id), Value::Text(format!("City {id}"))];
        assert_eq!(wait(connection.run(&insert, &values)).unwrap().changes, 1);
    }
    let outside = [Value::Integer(20), Value::Null];
    wait(db.connect(MAIN_BRANCH).run(&insert, &outside)).unwrap();
    wait(connection.execute("COMMIT", &[])).unwrap();
    assert_eq!(rows(&db, "SELECT count(*) FROM cities"), "14");

    // A mistake fails the transaction, as it does without preparing.
    wait(connection.run(&begin, &[])).unwrap();
    assert!(wait(connection.run(&insert, &[])).is_err());
    let failed = wait(connection.run(&insert, &outside));
    assert!(matches!(failed, Err(Error::TransactionFailed)));
    drop(connection);

    assert!(db.prepare("SELEC").is_err());
}

#[test]
fn prepared_statements_notice_changed_tables() {
    let db = Database::new(MemoryStore::new());
    let all = db.prepare("SELECT * FROM T WHERE b = ?").unwrap();
    let explain = db.prepare("EXPLAIN SELECT * FROM t WHERE b = ?").unwrap();
    let insert = db.prepare("INSERT INTO t VALUES (1, ?)").unwrap();
    let two = [Value::Integer(2)];
    let run_prepared = |prepared| wait(db.run(MAIN_BRANCH, prepared, &two));
    let is_missing = |result| matches!(result, Err(Error::TableNotFound(name)) if name == "t");
    assert!(is_missing(run_prepared(&all)));

    run(&db, "CREATE TABLE t (a INT PRIMARY KEY, b INT)").unwrap();
    run_prepared(&insert).unwrap();
    let others: Vec<_> = (100..1000).map(|a| format!("({a}, {a})")).collect();
    run(&db, &format!("INSERT INTO t VALUES {}", others.join(", "))).unwrap();
    assert_eq!(run_prepared(&all).unwrap().columns, ["a", "b"]);
    let plan = |prepared| show(&run_prepared(prepared).unwrap().rows[0][0]);
    assert!(plan(&explain).starts_with("read all"));
    run(&db, "CREATE INDEX by_b ON t (b)").unwrap();
    assert!(plan(&explain).starts_with("search t by index by_b"));
    assert_eq!(run_prepared(&all).unwrap().rows.len(), 1);

    // Drop the table, and create another one with the same name.
    let mut txn = wait(db.write(MAIN_BRANCH)).unwrap();
    wait(drop_table(&mut txn, "t")).unwrap();
    wait(txn.commit()).unwrap();
    assert!(is_missing(run_prepared(&all)));
    run(
        &db,
        "CREATE TABLE t (b INT PRIMARY KEY, a INT, c TEXT DEFAULT 'x')",
    )
    .unwrap();
    // The last column gets its default.
    run_prepared(&insert).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|2|x");
    run(&db, "INSERT INTO t VALUES (2, 5, 'y')").unwrap();
    let result = run_prepared(&all).unwrap();
    assert_eq!(result.columns, ["b", "a", "c"]);
    assert_eq!(result.rows[0][2], Value::Text("y".into()));
}

#[test]
fn prepared_statements_choose_the_plan_for_each_run() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (a INT PRIMARY KEY, b INT, c INT)").unwrap();
    run(&db, "CREATE INDEX by_b ON t (b)").unwrap();
    let values: Vec<_> = (0..2000).map(|a| format!("({a}, {a}, 0)")).collect();
    run(&db, &format!("INSERT INTO t VALUES {}", values.join(", "))).unwrap();
    let explain = db.prepare("EXPLAIN SELECT c FROM t WHERE b < ?").unwrap();
    for (limit, expected) in [(5, "search t by index"), (1900, "read all"), (5, "search")] {
        let result = wait(db.run(MAIN_BRANCH, &explain, &[Value::Integer(limit)]));
        let plan = show(&result.unwrap().rows[0][0]);
        assert!(plan.starts_with(expected), "{limit}: {plan}");
    }
}

#[test]
fn prepared_statements_conflict_with_changes_of_the_table() {
    // The table is not decoded again, but still counts as read.
    let db = shop();
    let insert = db.prepare("INSERT INTO cities VALUES (?, 'x')").unwrap();
    wait(db.run(MAIN_BRANCH, &insert, &[Value::Integer(50)])).unwrap();
    let mut connection = db.connect(MAIN_BRANCH);
    wait(connection.execute("BEGIN", &[])).unwrap();
    wait(connection.run(&insert, &[Value::Integer(51)])).unwrap();
    run(&db, "CREATE INDEX by_name ON cities (name)").unwrap();
    let result = wait(connection.execute("COMMIT", &[]));
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
}

#[test]
fn threads_can_share_a_prepared_statement() {
    let db = shop();
    let insert = db.prepare("INSERT INTO cities VALUES (?, 'x')").unwrap();
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let (db, insert) = (&db, &insert);
            scope.spawn(move || {
                for id in 0..50 {
                    let id = Value::Integer(100 + thread * 50 + id);
                    crate::test_util::block_on(db.run(MAIN_BRANCH, insert, &[id])).unwrap();
                }
            });
        }
    });
    assert_eq!(rows(&db, "SELECT count(*) FROM cities"), "203");
}

#[test]
fn tables_and_indexes_can_be_dropped() {
    let db = users();
    run(&db, "CREATE TABLE other (id INT PRIMARY KEY)").unwrap();
    run(&db, "CREATE INDEX by_age ON users (age)").unwrap();
    let prepared = db.prepare("SELECT * FROM users WHERE age = 30").unwrap();
    let prepared_rows =
        || wait(db.run(MAIN_BRANCH, &prepared, &[])).map(|result| result.rows.len());
    assert_eq!(prepared_rows().unwrap(), 1);

    run(&db, "DROP INDEX BY_AGE").unwrap();
    assert_eq!(prepared_rows().unwrap(), 1);
    assert_eq!(
        error(&db, "DROP INDEX by_age"),
        "index \"by_age\" not found"
    );
    run(&db, "DROP INDEX IF EXISTS by_age").unwrap();

    // All or nothing.
    assert_eq!(
        error(&db, "DROP TABLE users, missing"),
        "table \"missing\" not found"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM users"), "4");
    run(&db, "DROP TABLE IF EXISTS missing, Users, other CASCADE").unwrap();
    error(&db, "SELECT * FROM users");
    error(&db, "SELECT * FROM other");
    assert!(matches!(prepared_rows(), Err(Error::TableNotFound(_))));

    // A new one starts empty, and has nothing of the old one.
    run(&db, "CREATE TABLE users (age INT, name TEXT PRIMARY KEY)").unwrap();
    assert_eq!(prepared_rows().unwrap(), 0);
    run(&db, "INSERT INTO users VALUES (30, 'x')").unwrap();
    let found = wait(db.run(MAIN_BRANCH, &prepared, &[])).unwrap();
    assert_eq!(found.columns, ["age", "name"]);
    assert_eq!(found.rows.len(), 1);
}

#[test]
fn rows_read_for_update_cannot_change_before_commit() {
    let db = users();
    let mut first = db.connect(MAIN_BRANCH);
    wait(first.execute("BEGIN", &[])).unwrap();
    let select = "SELECT age FROM users WHERE id = 1 FOR UPDATE";
    assert_eq!(wait(first.execute(select, &[])).unwrap().rows.len(), 1);
    run(&db, "UPDATE users SET age = 31 WHERE id = 1").unwrap();
    wait(first.execute("UPDATE users SET age = 50 WHERE id = 2", &[])).unwrap();
    let result = wait(first.execute("COMMIT", &[]));
    assert!(matches!(result, Err(Error::Conflict { .. })));
}

#[test]
fn times_are_values() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, at TIMESTAMP, v TEXT DEFAULT 'x')",
        "INSERT INTO t VALUES (1, '2024-02-29 12:30:00.5', '2024-02-29 12:30:00.5'), (2, TIMESTAMP '1969-12-31 23:59:59', 'a')",
        "INSERT INTO t (id, at) VALUES (3, '2024-03-01'), (4, NULL), (5, CAST('2024-03-01T00:00:00' AS TIMESTAMP))",
        "CREATE TABLE k (at TIMESTAMP WITHOUT TIME ZONE, n INT, PRIMARY KEY (at, n))",
        "INSERT INTO k SELECT at, id FROM t WHERE at IS NOT NULL",
    ] {
        run(&db, sql).unwrap();
    }
    let check = || {
        for (condition, expected) in [
            ("at = '2024-03-01'", "3, 5"),
            ("at > '2024-02-29 12:30:00.499999'", "1, 3, 5"),
            ("'2024-02-29 12:30:00.5' >= at", "1, 2"),
            ("at BETWEEN '1969-12-31' AND '1970-01-01'", "2"),
            (
                "at IN ('2024-03-01 00:00', '1969-12-31 23:59:59')",
                "2, 3, 5",
            ),
            ("at < CURRENT_TIMESTAMP", "1, 2, 3, 5"),
            ("at = CAST(v AS TIMESTAMP)", "1"),
            ("CAST(at AS TEXT) = v", "1"),
            ("COALESCE(at, '2000-01-01') = '2000-01-01'", "4"),
            (
                "'2024-03-01' IN (SELECT k.at FROM k WHERE k.n = t.id)",
                "3, 5",
            ),
            ("at = (SELECT MAX(at) FROM k)", "3, 5"),
            ("CASE at WHEN '2024-03-01' THEN TRUE ELSE FALSE END", "3, 5"),
        ] {
            // Other rows have a text that is not a time.
            let first = if condition.contains("CAST(v") {
                "id = 1 AND"
            } else {
                ""
            };
            let sql = format!("SELECT id FROM t WHERE {first} {condition} ORDER BY id");
            assert_eq!(rows(&db, &sql), expected, "{condition}");
        }
    };
    check();
    run(&db, "CREATE INDEX by_time ON t (at DESC, v)").unwrap();
    check();
    assert_eq!(
        rows(&db, "SELECT at FROM t ORDER BY at DESC NULLS LAST LIMIT 3"),
        "2024-03-01 00:00:00, 2024-03-01 00:00:00, 2024-02-29 12:30:00.5"
    );
    let groups = "SELECT at, COUNT(*) FROM k GROUP BY at ORDER BY 1 LIMIT 1";
    assert_eq!(rows(&db, groups), "1969-12-31 23:59:59|1");
    run(&db, "UPDATE t SET at = '2030-01-01' WHERE id = 4").unwrap();
    assert_eq!(
        rows(&db, "SELECT at FROM t WHERE id = 4"),
        "2030-01-01 00:00:00"
    );
    for sql in [
        "INSERT INTO t VALUES (9, '2024-02-30', '')",
        "INSERT INTO t VALUES (9, 5, '')",
        "INSERT INTO t SELECT 9, v, v FROM t",
        // Also without rows.
        "SELECT id FROM t WHERE at = 'soon' AND id = 99",
        "SELECT id FROM t WHERE at = v",
        "SELECT id FROM t WHERE at > 5",
        "SELECT at + 1 FROM t",
        "SELECT SUM(at) FROM t",
        "SELECT CAST(at AS INT) FROM t",
        "SELECT CURRENT_TIMESTAMP(3)",
        "SELECT TIME '10:00'",
        "CREATE TABLE u (a TIMESTAMP(7))",
        "CREATE TABLE u (a INT DEFAULT CURRENT_TIMESTAMP)",
        "CREATE TABLE u (a TEXT DEFAULT CAST(now() AS TEXT))",
        "CREATE TABLE u (a TIMESTAMP DEFAULT 'soon')",
    ] {
        error(&db, sql);
    }
}

#[test]
fn dates_are_values() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, day DATE, at TIMESTAMP, v TEXT DEFAULT 'x')",
        // As in PostgreSQL, a time in a date means nothing.
        "INSERT INTO t VALUES (1, '2024-02-29', '2024-02-29', '2024-02-29'), (2, DATE '1969-12-31', '1969-12-31 10:00', 'a')",
        "INSERT INTO t (id, day, at) VALUES (3, '2024-03-01 23:59', DATE '2024-03-01'), (4, NULL, NULL), (5, CAST('2024-03-01' AS DATE), '2024-02-29 00:00:01')",
        "INSERT INTO t (id, day) VALUES (6, '0001-01-01'), (7, '9999-12-31')",
        "CREATE TABLE k (day DATE, n INT, PRIMARY KEY (day, n))",
        "INSERT INTO k SELECT day, id FROM t WHERE day IS NOT NULL",
        "CREATE TABLE times (at TIMESTAMP PRIMARY KEY)",
        "INSERT INTO times VALUES ('2024-02-29'), ('2024-03-01 12:00')",
        "CREATE TABLE days (day DATE PRIMARY KEY)",
        "INSERT INTO days VALUES ('2024-02-29'), ('2024-03-01')",
    ] {
        run(&db, sql).unwrap();
    }
    let check = || {
        for (condition, expected) in [
            ("day = '2024-03-01'", "3, 5"),
            ("day = '2024-03-01 05:00'", "3, 5"),
            ("day > '2024-02-28'", "1, 3, 5, 7"),
            ("day BETWEEN '1969-12-31' AND '2024-02-29'", "1, 2"),
            ("day IN ('2024-02-29', '1969-12-31')", "1, 2"),
            // A date is the time at which it starts.
            ("day = at", "1, 3"),
            ("day > at", "5"),
            ("day = TIMESTAMP '2024-03-01'", "3, 5"),
            ("day = TIMESTAMP '2024-03-01 12:00'", ""),
            (
                "day < TIMESTAMP '2024-03-01 12:00' AND day > '2000-01-01'",
                "1, 3, 5",
            ),
            ("day <= TIMESTAMP '2024-02-29 23:59' AND id < 6", "1, 2"),
            ("day > TIMESTAMP '2024-02-29 00:00'", "3, 5, 7"),
            ("day > TIMESTAMP '2024-02-29 00:01' AND id < 6", "3, 5"),
            ("day >= TIMESTAMP '2024-02-29 00:01' AND id < 6", "3, 5"),
            ("day >= TIMESTAMP '9999-12-31 00:01'", ""),
            ("at = DATE '2024-03-01'", "3"),
            ("at >= DATE '2024-02-29' AND at < DATE '2024-03-01'", "1, 5"),
            ("'2024-02-29' BETWEEN day AND at", "1"),
            ("day IN (SELECT at FROM times)", "1"),
            ("at IN (SELECT day FROM days)", "1, 3"),
            ("EXISTS (SELECT 1 FROM times WHERE times.at = t.day)", "1"),
            ("day = (SELECT MAX(day) FROM days)", "3, 5"),
            ("COALESCE(day, at, '2000-01-01') = '2000-01-01'", "4"),
            (
                "CASE day WHEN '2024-03-01' THEN TRUE ELSE FALSE END",
                "3, 5",
            ),
            (
                "day <= CURRENT_DATE AND CURRENT_DATE <= now()",
                "1, 2, 3, 5, 6",
            ),
            ("CAST(day AS TEXT) = v", "1"),
            ("CAST(at AS DATE) = '2024-02-29'", "1, 5"),
        ] {
            let sql = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
            assert_eq!(rows(&db, &sql), expected, "{condition}");
        }
        for (sql, expected) in [
            (
                "SELECT id, times.at FROM t JOIN times ON times.at = t.day ORDER BY id",
                "1|2024-02-29 00:00:00",
            ),
            (
                "SELECT id, days.day FROM t JOIN days ON days.day = t.at ORDER BY id",
                "1|2024-02-29, 3|2024-03-01",
            ),
        ] {
            assert_eq!(rows(&db, sql), expected, "{sql}");
        }
    };
    check();
    run(&db, "CREATE INDEX by_day ON t (day DESC, v)").unwrap();
    run(&db, "CREATE INDEX by_time ON t (at)").unwrap();
    check();
    for (sql, expected) in [
        (
            "SELECT day FROM t WHERE id > 5 ORDER BY day",
            "0001-01-01, 9999-12-31",
        ),
        (
            "SELECT day, COUNT(*) FROM k WHERE n < 6 GROUP BY day ORDER BY 1 DESC",
            "2024-03-01|2, 2024-02-29|1, 1969-12-31|1",
        ),
        (
            "SELECT MIN(day), MAX(day), COUNT(DISTINCT day) FROM t",
            "0001-01-01|9999-12-31|5",
        ),
        // Equal ones are one row, with the type of both.
        (
            "SELECT day FROM days UNION SELECT at FROM times ORDER BY 1",
            "2024-02-29 00:00:00, 2024-03-01 00:00:00, 2024-03-01 12:00:00",
        ),
        (
            "SELECT COALESCE(day, at) FROM t WHERE id = 1",
            "2024-02-29 00:00:00",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    run(&db, "UPDATE t SET day = '2030-01-01' WHERE id = 4").unwrap();
    run(&db, "UPDATE t SET day = at, at = day WHERE id = 5").unwrap();
    assert_eq!(
        rows(&db, "SELECT day, at FROM t WHERE id IN (4, 5) ORDER BY id"),
        "2030-01-01|NULL, 2024-02-29|2024-03-01 00:00:00"
    );
    run(&db, "CREATE TABLE d (id INT PRIMARY KEY, a DATE DEFAULT CURRENT_DATE, b DATE DEFAULT '2024-01-02', c DATE DEFAULT now())").unwrap();
    run(&db, "INSERT INTO d (id) VALUES (1)").unwrap();
    let defaults = "SELECT a = CURRENT_DATE, b, c = a FROM d";
    // Unless it is midnight right now.
    assert_eq!(rows(&db, defaults), "true|2024-01-02|true");
    check_integrity(&db);
    for sql in [
        "INSERT INTO t (id, day) VALUES (9, '2024-02-30')",
        "INSERT INTO t (id, day) VALUES (9, '10000-01-01')",
        "INSERT INTO t (id, day) VALUES (9, 5)",
        "INSERT INTO t (id, day) SELECT 9, v FROM t",
        "SELECT id FROM t WHERE day = 'soon' AND id = 99",
        "SELECT id FROM t WHERE day = v",
        "SELECT id FROM t WHERE day > 5",
        "SELECT SUM(day) FROM t",
        "SELECT CAST(day AS INT) FROM t",
        "SELECT CURRENT_DATE()",
        "CREATE TABLE u (a INT DEFAULT CURRENT_DATE)",
        "CREATE TABLE u (a TIMESTAMP DEFAULT CURRENT_DATE)",
        "CREATE TABLE u (a DATE DEFAULT 'soon')",
    ] {
        error(&db, sql);
    }
}

#[test]
fn blobs_can_be_written_as_text() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE t (id INT PRIMARY KEY, b BYTEA DEFAULT '\\x07', v TEXT)",
    )
    .unwrap();
    run(&db, r"INSERT INTO t VALUES (1, '\x', ''), (2, '\x00fF', '\x00ff'), (3, 'a\\\001', 'a'), (4, x'61', 'a')").unwrap();
    run(&db, "INSERT INTO t (id) VALUES (5)").unwrap();
    for (condition, expected) in [
        (r"b = '\x'", "1"),
        (r"b = '\x00ff'", "2"),
        (r"b = x'615c01'", "3"),
        ("b = 'a'", "4"),
        (r"b IN ('\x07', 'a')", "4, 5"),
        ("CAST(b AS TEXT) = v", "2"),
        ("CAST(v AS BYTEA) = b", "1, 2, 4"),
    ] {
        let sql = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
        assert_eq!(rows(&db, &sql), expected, "{condition}");
    }
    for sql in [
        r"INSERT INTO t VALUES (9, '\x0', '')",
        r"INSERT INTO t VALUES (9, '\xzz', '')",
        r"INSERT INTO t VALUES (9, 'a\b', '')",
        "INSERT INTO t VALUES (9, 5, '')",
        "INSERT INTO t SELECT 9, v, v FROM t",
        "SELECT id FROM t WHERE b = v",
    ] {
        error(&db, sql);
    }
}

#[test]
fn the_time_stays_the_same_in_a_transaction() {
    use crate::relational::Timestamp;
    use std::{
        thread::sleep,
        time::{Duration, SystemTime},
    };

    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (id INT PRIMARY KEY, at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, old TIMESTAMP DEFAULT '2000-01-01')").unwrap();
    run(&db, "CREATE VIEW v AS SELECT now() AS at").unwrap();
    let before = Timestamp::from(SystemTime::now());
    let mut connection = db.connect(MAIN_BRANCH);
    let mut execute = |sql: &str| {
        sleep(Duration::from_millis(2));
        wait(connection.execute(sql, &[])).unwrap().rows
    };
    execute("BEGIN");
    execute("INSERT INTO t (id) VALUES (1)");
    execute("INSERT INTO t (id, at) VALUES (2, LOCALTIMESTAMP)");
    let same = "SELECT COUNT(*), MIN(at) FROM t WHERE at = now() AND at = (SELECT at FROM v)";
    let found = execute(same);
    let Value::Timestamp(time) = found[0][1] else {
        panic!("{found:?}");
    };
    assert_eq!(found[0][0], Value::Integer(2));
    assert!(time >= before && time <= SystemTime::now().into());
    execute("COMMIT");
    // Each statement without BEGIN has its own time, also if it was prepared.
    assert_eq!(execute(same)[0][0], Value::Integer(0));
    let insert = db.prepare("INSERT INTO t (id) VALUES (?)").unwrap();
    for id in 3..5 {
        sleep(Duration::from_millis(2));
        wait(db.run(MAIN_BRANCH, &insert, &[Value::Integer(id)])).unwrap();
    }
    assert_eq!(
        rows(&db, "SELECT COUNT(DISTINCT at), MAX(old) FROM t"),
        "3|2000-01-01 00:00:00"
    );
    assert!(error(&db, "INSERT INTO t (id, at) VALUES (9, NULL)").contains("at"));
}

#[test]
fn spaces_at_the_end_of_char_mean_nothing() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (c CHAR(4) PRIMARY KEY, one CHARACTER, v TEXT, n INT DEFAULT 1)",
        "INSERT INTO t VALUES ('ab  ', 'x      ', 'ab ', 1), ('b', ' ', 'b', 2), (' c', NULL, 'ab', 3)",
        "CREATE INDEX by_v ON t (v)",
        "CREATE TABLE child (id INT PRIMARY KEY, c CHAR(9) REFERENCES t ON DELETE CASCADE)",
        "INSERT INTO child VALUES (1, 'ab    '), (2, 'b')",
    ] {
        run(&db, sql).unwrap();
    }
    assert_eq!(rows(&db, "SELECT c, one FROM t"), " c|NULL, ab|x, b|");
    // Spaces at the end only count if no side is a CHAR.
    for (condition, expected) in [
        ("c = 'ab'", "1"),
        ("c = 'ab        '", "1"),
        ("'ab ' = c", "1"),
        ("c = ' ab'", ""),
        ("c <> 'ab '", "3, 2"),
        ("c > 'ab '", "2"),
        ("c >= 'ab ' AND c <= 'b '", "1, 2"),
        ("c BETWEEN 'ab  ' AND 'ab  '", "1"),
        ("c IN ('ab ', 'b  ')", "1, 2"),
        ("c NOT IN ('ab ', 'b  ')", "3"),
        ("c = CAST('ab ' AS TEXT)", "1"),
        ("c = CAST('ab ' AS CHAR(3))", "1"),
        ("v = CAST('ab ' AS CHAR(3))", "3, 1"),
        ("v = CAST('ab ' AS TEXT)", "1"),
        ("one = 'x '", "1"),
        ("one = '   '", "2"),
        ("c = v", "1, 2"),
        ("c IN (SELECT v FROM t)", "1, 2"),
        ("v IN (SELECT c FROM t)", "3, 1, 2"),
        ("v IN (SELECT d.c FROM t d WHERE d.n = t.n)", "1, 2"),
        ("NULLIF(v, c) = 'ab'", "3"),
        ("NULLIF(v, one) = 'ab '", "1"),
        ("v = 'ab '", "1"),
        ("'ab ' IN (SELECT c FROM child)", "3, 1, 2"),
        ("'ab ' IN (SELECT d.c FROM child d WHERE d.c = t.c)", "1"),
        (
            "(SELECT MAX(d.c) FROM child d WHERE d.c = t.c) = 'b  '",
            "2",
        ),
        ("CASE c WHEN 'b ' THEN TRUE ELSE FALSE END", "2"),
        ("CASE 'b ' WHEN c THEN TRUE ELSE FALSE END", "2"),
        ("NULLIF(c, 'b  ') IS NULL", "2"),
        ("COALESCE(one, 'z ') = 'z '", "3"),
    ] {
        let sql = format!("SELECT n FROM t WHERE {condition}");
        assert_eq!(rows(&db, &sql), expected, "{condition}");
    }
    for (sql, expected) in [
        // With an index for each side.
        (
            "SELECT a.n, b.n FROM t a JOIN t b ON a.c = b.v ORDER BY 1, 2",
            "1|1, 1|3, 2|2",
        ),
        (
            "SELECT a.n, b.n FROM t a LEFT JOIN t b ON b.c = a.v ORDER BY 1",
            "1|1, 2|2, 3|1",
        ),
        (
            "SELECT n FROM (SELECT c AS d, n FROM t LIMIT 9) q WHERE d = 'b '",
            "2",
        ),
        (
            "SELECT CAST('abc' AS CHAR), CAST('a b' AS CHAR(2)), CAST(12 AS CHAR(5))",
            "a|a|12",
        ),
        (
            "SELECT COUNT(*) FROM (SELECT c FROM t UNION SELECT c FROM child) q",
            "3",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for sql in [
        "INSERT INTO t (c) VALUES ('b  ')",
        "INSERT INTO t (c) VALUES ('abcde')",
        "UPDATE t SET one = 'xy' WHERE n = 1",
        "CREATE TABLE u (id INT PRIMARY KEY, a CHAR(0))",
        "SELECT c + 1 FROM t",
        "SELECT n FROM t WHERE c IN (SELECT d.v FROM t d WHERE d.n = t.n)",
        "CREATE TABLE u (id INT PRIMARY KEY, a VARCHAR(4) REFERENCES t)",
    ] {
        error(&db, sql);
    }
    run(&db, "UPDATE t SET v = c, one = v WHERE c = 'b '").unwrap();
    run(&db, "DELETE FROM t WHERE c = 'ab   '").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM child"), "2");
    assert_eq!(rows(&db, "SELECT one, v FROM t WHERE c = 'b'"), "b|b");
}

#[test]
fn the_length_of_text_can_have_a_limit() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE t (id INT, name VARCHAR(4) DEFAULT 'none', code CHARACTER VARYING(2),
         CONSTRAINT pk_t PRIMARY KEY (id), CONSTRAINT one_code UNIQUE (code))",
    )
    .unwrap();
    // The limit counts characters, not bytes. Only spaces can be too many.
    let insert = "INSERT INTO t VALUES (1, 'កខគឃ', NULL), (2, 'abc    ', 'ab  ')";
    run(&db, insert).unwrap();
    run(&db, "INSERT INTO t (id) VALUES (3)").unwrap();
    let all = "1|កខគឃ|NULL, 2|abc |ab, 3|none|NULL";
    assert_eq!(rows(&db, "SELECT * FROM t"), all);

    let expected = "text for column \"name\" has more than 4 characters";
    for sql in [
        "INSERT INTO t VALUES (4, 'abcde', NULL)",
        "UPDATE t SET name = 'abcde' WHERE id = 1",
        "INSERT INTO t VALUES (4, '     x', NULL)",
    ] {
        assert_eq!(error(&db, sql), expected, "{sql}");
    }
    let found = error(&db, "INSERT INTO t VALUES (4, 'a', 'ab ')");
    assert!(found.contains("one_code"), "{found}");
    // Searching for a longer text is not a mistake, and does not cut it.
    for text in ["abc", "ab ", "abcde"] {
        let sql = format!("SELECT id FROM t WHERE code = '{text}' OR name = '{text}'");
        assert_eq!(rows(&db, &sql), "", "{text}");
    }
    assert_eq!(rows(&db, "SELECT id FROM t WHERE code = 'ab'"), "2");

    for sql in [
        "CREATE TABLE u (id INT PRIMARY KEY, a VARCHAR(0))",
        "CREATE TABLE u (id INT PRIMARY KEY, a VARCHAR(10485761))",
        "CREATE TABLE u (id INT PRIMARY KEY, a VARCHAR(2) DEFAULT 'abc')",
    ] {
        error(&db, sql);
    }
}

/// Parents with two children, of which one has a child too.
fn families() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE parents (id INT PRIMARY KEY, code VARCHAR(1) UNIQUE, n REAL)",
        "CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents)",
        "CREATE TABLE pets (
             id INT PRIMARY KEY, child INT, code TEXT,
             FOREIGN KEY (child) REFERENCES children (id) ON DELETE CASCADE,
             CONSTRAINT by_code FOREIGN KEY (code) REFERENCES parents (code) ON DELETE SET NULL
         )",
        "INSERT INTO parents VALUES (1, 'a', 1), (2, 'b', 2), (3, 'c', 3)",
        "INSERT INTO children VALUES (10, 1), (11, 1), (20, 2), (30, NULL)",
        "INSERT INTO pets VALUES (100, 10, 'c'), (101, 10, NULL), (200, 20, 'a')",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

fn indexes(db: &Db, table: &str) -> Vec<String> {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    let table = wait(find_table(&snapshot, table)).unwrap();
    let names = table.indexes.into_iter().map(|index| index.name);
    names.collect()
}

#[test]
fn rows_need_their_parents() {
    let db = families();
    let missing =
        "foreign key \"children_parent_fkey\": table \"parents\" has no row with these values";
    for sql in [
        "INSERT INTO children VALUES (40, 4)",
        "INSERT INTO children VALUES (40, 1), (41, 4)",
        "UPDATE children SET parent = 4 WHERE id = 10",
        "UPDATE children SET parent = id",
    ] {
        assert_eq!(error(&db, sql), missing, "{sql}");
    }
    assert_eq!(rows(&db, "SELECT count(*) FROM children"), "4");
    run(&db, "UPDATE children SET parent = 3 WHERE id = 30").unwrap();
    run(
        &db,
        "UPDATE children SET parent = NULL, id = 31 WHERE id = 30",
    )
    .unwrap();
    // As it would be stored.
    run(&db, "UPDATE parents SET code = 'c    ' WHERE id = 3").unwrap();

    let needed =
        "foreign key \"children_parent_fkey\": rows of table \"children\" still need this row";
    for sql in [
        "DELETE FROM parents WHERE id = 1",
        "DELETE FROM parents",
        "UPDATE parents SET id = 9 WHERE id = 1",
        "UPDATE parents SET id = id + 1",
    ] {
        assert_eq!(error(&db, sql), needed, "{sql}");
    }
    // Another row takes over the key that is needed.
    run(&db, "UPDATE parents SET id = 3 - id WHERE id < 3").unwrap();
    run(&db, "UPDATE parents SET n = 5, id = id").unwrap();
    run(&db, "UPDATE parents SET id = 9 WHERE id = 3").unwrap();
    assert_eq!(rows(&db, "SELECT id, code FROM parents"), "1|b, 2|a, 9|c");
}

#[test]
fn deleting_a_row_can_delete_or_change_those_that_need_it() {
    let db = families();
    let deleted = run(&db, "DELETE FROM children WHERE id = 10").unwrap();
    assert_eq!(deleted.changes, 1);
    assert_eq!(rows(&db, "SELECT * FROM pets"), "200|20|a");
    run(&db, "DELETE FROM children").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM pets"), "");

    let db = families();
    run(&db, "DELETE FROM parents WHERE code = 'c'").unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM pets"),
        "100|10|NULL, 101|10|NULL, 200|20|a"
    );
    assert_eq!(
        rows(&db, "SELECT id FROM pets WHERE code IS NULL"),
        "100, 101"
    );
    // NOT NULL is still true.
    run(&db, "CREATE TABLE strict (id INT PRIMARY KEY, p INT NOT NULL REFERENCES pets ON DELETE SET NULL)").unwrap();
    run(&db, "INSERT INTO strict VALUES (1, 200)").unwrap();
    assert_eq!(
        error(&db, "DELETE FROM children WHERE id = 20"),
        "column \"p\" cannot be NULL"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM pets"), "3");
}

#[test]
fn rows_can_refer_to_their_own_table() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t (id) ON DELETE CASCADE)",
    )
    .unwrap();
    run(
        &db,
        "INSERT INTO t VALUES (3, 2), (2, 1), (1, 1), (5, 6), (6, 5), (7, NULL)",
    )
    .unwrap();
    error(&db, "INSERT INTO t VALUES (8, 9)");
    run(&db, "DELETE FROM t WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM t"), "5, 6, 7");
    run(&db, "DELETE FROM t WHERE id = 6").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM t"), "7");
    run(&db, "DROP TABLE t").unwrap();

    // Without CASCADE, all of them can go at the same time.
    run(
        &db,
        "CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t)",
    )
    .unwrap();
    run(&db, "INSERT INTO t VALUES (1, 2), (2, 1)").unwrap();
    error(&db, "DELETE FROM t WHERE id = 1");
    run(&db, "DELETE FROM t").unwrap();
}

#[test]
fn foreign_keys_can_have_several_columns() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE p (a INT, b TEXT, c INT, PRIMARY KEY (a, b))",
        // In another order than the key, which the index of the child has too.
        "CREATE TABLE c (x TEXT, y INT, z INT, PRIMARY KEY (y, x, z),
         FOREIGN KEY (x, y) REFERENCES p (b, a) ON DELETE CASCADE)",
        "INSERT INTO p VALUES (1, 'x', 0), (1, 'y', 0), (2, 'x', 0)",
        "INSERT INTO c VALUES ('x', 1, 1), ('x', 1, 2), ('y', 1, 1), ('x', 2, 1)",
        "DELETE FROM p WHERE a = 1 AND b = 'x'",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(rows(&db, "SELECT * FROM c"), "y|1|1, x|2|1");
    error(&db, "INSERT INTO c VALUES ('y', 2, 1)");
    // The primary key can find them.
    assert!(indexes(&db, "c").is_empty());
}

#[test]
fn automatic_indexes_make_room_for_those_of_the_user() {
    let db = families();
    assert_eq!(indexes(&db, "children"), ["children_parent_fkey"]);
    let needed = "\"children_parent_fkey\" is still needed by foreign key \"children_parent_fkey\"";
    assert_eq!(error(&db, "DROP INDEX children_parent_fkey"), needed);

    run(&db, "CREATE INDEX mine ON children (parent)").unwrap();
    assert_eq!(indexes(&db, "children"), ["mine"]);
    error(&db, "DELETE FROM parents WHERE id = 1");
    // It comes back, with all rows.
    run(&db, "DROP INDEX mine").unwrap();
    assert_eq!(indexes(&db, "children"), ["children_parent_fkey"]);
    error(&db, "DELETE FROM parents WHERE id = 1");

    // Also if it has more columns, or the same name.
    run(
        &db,
        "CREATE INDEX children_parent_fkey ON children (parent, id)",
    )
    .unwrap();
    assert_eq!(indexes(&db, "children"), ["children_parent_fkey"]);
    error(&db, "DELETE FROM parents WHERE id = 1");
    run(&db, "CREATE INDEX second ON children (parent)").unwrap();
    assert_eq!(indexes(&db, "children"), ["children_parent_fkey", "second"]);
    run(&db, "DROP INDEX children_parent_fkey").unwrap();
    assert_eq!(indexes(&db, "children"), ["second"]);
    // This one cannot find rows by parent.
    run(&db, "CREATE INDEX other ON children (id, parent)").unwrap();
    run(&db, "DROP INDEX second").unwrap();
    assert_eq!(indexes(&db, "children"), ["other", "children_parent_fkey"]);

    // A unique index that others refer to has to stay, unless there is another one.
    let found = error(&db, "DROP INDEX parents_code_key");
    assert!(found.contains("by_code"), "{found}");
    run(&db, "CREATE UNIQUE INDEX code ON parents (code)").unwrap();
    run(&db, "DROP INDEX parents_code_key").unwrap();
}

#[test]
fn tables_that_others_need_are_not_dropped() {
    let db = families();
    let found = error(&db, "DROP TABLE parents");
    assert_eq!(
        found,
        "\"parents\" is still needed by foreign key \"children_parent_fkey\""
    );
    run(&db, "DROP TABLE parents CASCADE").unwrap();
    // Only the foreign keys are gone.
    run(&db, "INSERT INTO children VALUES (40, 4)").unwrap();
    assert!(indexes(&db, "children").is_empty());
    assert_eq!(indexes(&db, "pets"), ["pets_child_fkey"]);
    run(&db, "DROP TABLE pets").unwrap();
    run(&db, "DELETE FROM children").unwrap();
    run(&db, "DROP TABLE children").unwrap();

    let db = families();
    run(&db, "DROP TABLE parents, pets, children").unwrap();
}

#[test]
fn wrong_foreign_keys_are_rejected() {
    let db = families();
    for foreign_key in [
        "a INT REFERENCES missing",
        "a INT REFERENCES parents (missing)",
        "a INT REFERENCES parents (n)",
        "a TEXT REFERENCES parents",
        "a INT, FOREIGN KEY (a, id) REFERENCES parents",
        "a INT, FOREIGN KEY (b) REFERENCES parents",
        "a INT CONSTRAINT x REFERENCES parents, CONSTRAINT x FOREIGN KEY (a) REFERENCES children",
    ] {
        error(
            &db,
            &format!("CREATE TABLE t (id INT PRIMARY KEY, {foreign_key})"),
        );
        error(&db, "SELECT * FROM t");
    }
}

#[test]
fn a_parent_cannot_disappear_while_a_row_is_added() {
    for (first, second) in [
        (
            "DELETE FROM parents WHERE id = 3",
            "INSERT INTO children VALUES (40, 3)",
        ),
        (
            "INSERT INTO children VALUES (40, 3)",
            "DELETE FROM parents WHERE id = 3",
        ),
        (
            "DROP TABLE pets, children",
            "DELETE FROM parents WHERE id = 3",
        ),
        (
            "CREATE TABLE more (id INT PRIMARY KEY REFERENCES parents)",
            "DELETE FROM parents WHERE id = 3",
        ),
    ] {
        let db = families();
        let (mut a, mut b) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
        for (connection, sql) in [(&mut a, first), (&mut b, second)] {
            wait(connection.execute("BEGIN", &[])).unwrap();
            wait(connection.execute(sql, &[])).unwrap();
        }
        wait(a.execute("COMMIT", &[])).unwrap();
        let result = wait(b.execute("COMMIT", &[]));
        assert!(matches!(result, Err(Error::Conflict { .. })), "{first}");
    }
}

#[test]
fn rows_get_numbers() {
    for definition in [
        "INTEGER PRIMARY KEY AUTOINCREMENT",
        "INT NOT NULL AUTO_INCREMENT PRIMARY KEY",
        "SERIAL PRIMARY KEY",
        "BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY",
    ] {
        let db = Database::new(MemoryStore::new());
        let all = "SELECT id, name FROM t";
        run(&db, &format!("CREATE TABLE t (id {definition}, name TEXT)")).unwrap();
        assert_eq!(rows(&db, "INSERT INTO t (name) VALUES ('a'), ('b')"), "");
        assert_eq!(rows(&db, all), "1|a, 2|b");
        // Own values are possible, and the numbers go on after them.
        let mixed =
            "INSERT INTO t VALUES (NULL, 'c'), (10, 'd'), (NULL, 'e'), (5, 'f') RETURNING id";
        assert_eq!(rows(&db, mixed), "3, 10, 11, 5");
        run(&db, "UPDATE t SET id = 20 WHERE id = 5").unwrap();
        let insert = "INSERT INTO t (name) VALUES ('g') RETURNING id";
        assert_eq!(rows(&db, insert), "21");
        error(&db, "INSERT INTO t VALUES (21, 'x')");
        error(&db, "INSERT INTO t (name) VALUES (1)");
    }
}

#[test]
fn numbers_are_never_used_again() {
    let insert = "INSERT INTO t (name) VALUES ('x') RETURNING id";
    for (remove, next) in [
        ("DELETE FROM t WHERE id = 3", "4"),
        ("DELETE FROM t WHERE id >= 2", "4"),
        ("DELETE FROM t", "4"),
        ("DELETE FROM t WHERE id = 2", "4"),
        ("UPDATE t SET id = 1 - id WHERE id = 3", "4"),
        ("UPDATE t SET id = id + 5", "9"),
        ("DELETE FROM parents", "4"),
    ] {
        for is_again in [false, true] {
            let mut db = Database::new(MemoryStore::new());
            for sql in [
                "CREATE TABLE parents (id INT PRIMARY KEY)",
                "INSERT INTO parents VALUES (1)",
                "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT,
                     parent INT DEFAULT 1 REFERENCES parents ON DELETE CASCADE)",
                "INSERT INTO t (name) VALUES ('a'), ('b'), ('c')",
                remove,
            ] {
                run(&db, sql).unwrap();
            }
            if is_again {
                db.forget_numbers();
            }
            run(&db, "DELETE FROM t WHERE id > 0").unwrap();
            if is_again {
                db.forget_numbers();
            }
            if remove.contains("parents") {
                run(&db, "INSERT INTO parents VALUES (1)").unwrap();
            }
            assert_eq!(rows(&db, insert), next, "{remove}");
        }
    }
    // A new table has nothing to do with an old one.
    let db = Database::new(MemoryStore::new());
    let create = "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT)";
    for end in ["ROLLBACK", "COMMIT"] {
        let mut connection = db.connect(MAIN_BRANCH);
        for sql in ["BEGIN", create, insert, insert] {
            wait(connection.execute(sql, &[])).unwrap();
        }
        wait(connection.execute(end, &[])).unwrap();
    }
    assert_eq!(rows(&db, insert), "3");
    run(&db, "DELETE FROM t").unwrap();
    run(&db, "DROP TABLE t").unwrap();
    run(&db, create).unwrap();
    assert_eq!(rows(&db, insert), "1");
    run(&db, "INSERT INTO t VALUES (2147483647, 'last')").unwrap();
    assert!(error(&db, insert).contains("no numbers left"));
}

#[test]
fn rows_added_at_the_same_time_get_different_numbers() {
    for create in [
        "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT)",
        "CREATE TABLE t (name TEXT)",
    ] {
        let db = Database::new(MemoryStore::new());
        run(&db, create).unwrap();
        let insert = "INSERT INTO t (name) VALUES ('x')";
        run(&db, insert).unwrap();
        let mut connections: Vec<_> = (0..5).map(|_| db.connect(MAIN_BRANCH)).collect();
        for sql in ["BEGIN", insert, insert, "COMMIT"] {
            for connection in &mut connections {
                wait(connection.execute(sql, &[])).unwrap(); // Never a conflict.
            }
        }
        assert_eq!(rows(&db, "SELECT COUNT(*) FROM t"), "11");
    }
}

#[test]
fn the_highest_deleted_number_stays_whoever_commits_last() {
    // The first one to commit deletes a higher number, or a lower one.
    for (first, second) in [("id >= 4", "id = 3"), ("id = 3", "id >= 4")] {
        let mut db = Database::new(MemoryStore::new());
        run(&db, "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
        run(&db, "INSERT INTO t (name) VALUES ('a'), ('b'), ('c')").unwrap();
        let (mut a, mut b) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
        let delete = |condition: &str| format!("DELETE FROM t WHERE {condition}");
        // These know only the rows up to 3, so 3 is the highest for them.
        let third = if first == "id = 3" { &mut a } else { &mut b };
        wait(third.execute("BEGIN", &[])).unwrap();
        wait(third.execute(&delete("id = 3"), &[])).unwrap();
        run(&db, "INSERT INTO t (name) VALUES ('d'), ('e')").unwrap();
        let higher = if first == "id = 3" { &mut b } else { &mut a };
        wait(higher.execute("BEGIN", &[])).unwrap();
        wait(higher.execute(&delete("id >= 4"), &[])).unwrap();
        wait(a.execute("COMMIT", &[])).unwrap();
        wait(b.execute("COMMIT", &[])).unwrap();
        drop((a, b));
        db.forget_numbers();
        let insert = "INSERT INTO t (name) VALUES ('x') RETURNING id";
        assert_eq!(rows(&db, insert), "6", "{first}, {second}");
    }
}

#[test]
fn branches_have_their_own_numbers() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT)").unwrap();
    let insert = "INSERT INTO t (name) VALUES ('x') RETURNING id";
    let next = |branch| wait(db.execute(branch, insert, &[])).unwrap().rows[0][0].clone();
    assert_eq!(next(MAIN_BRANCH), Value::Integer(1));
    wait(db.store().create_branch("dev", MAIN_BRANCH)).unwrap();
    assert_eq!(next("dev"), Value::Integer(2));
    assert_eq!(next(MAIN_BRANCH), Value::Integer(2));
    assert_eq!(next(MAIN_BRANCH), Value::Integer(3));
    // This replaces the branch with one that has more rows.
    wait(db.store().delete_branch("dev")).unwrap();
    wait(db.store().create_branch("dev", MAIN_BRANCH)).unwrap();
    assert_eq!(next("dev"), Value::Integer(4));
}

#[test]
fn tables_do_not_need_a_primary_key() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (a INT, b TEXT UNIQUE)").unwrap();
    run(&db, "CREATE INDEX by_a ON t (a)").unwrap();
    let insert = "INSERT INTO t VALUES (1, 'x'), (1, 'y'), (NULL, NULL), (1, NULL) RETURNING *";
    let all = "1|x, 1|y, NULL|NULL, 1|NULL";
    assert_eq!(rows(&db, insert), all);
    assert_eq!(rows(&db, "SELECT * FROM t"), all);
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t WHERE a = 1"), "3");
    assert_eq!(rows(&db, "SELECT DISTINCT a FROM t ORDER BY a"), "NULL, 1");
    let join = "SELECT * FROM t x JOIN t y ON x.b = y.b ORDER BY x.b";
    assert_eq!(rows(&db, join), "1|x|1|x, 1|y|1|y");
    assert_eq!(run(&db, "SELECT * FROM t").unwrap().columns, ["a", "b"]);
    run(&db, "UPDATE t SET a = 2 WHERE b = 'y'").unwrap();
    run(&db, "DELETE FROM t WHERE a = 1 AND b IS NULL").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|x, 2|y, NULL|NULL");
    run(&db, "CREATE TABLE child (b TEXT REFERENCES t (b))").unwrap();
    run(&db, "INSERT INTO child VALUES ('x'), ('x')").unwrap();
    error(&db, "DELETE FROM t WHERE b = 'x'");

    // Nothing can see the hidden key.
    for sql in [
        "SELECT \"\" FROM t",
        "UPDATE t SET \"\" = 1",
        "INSERT INTO t (\"\") VALUES (1)",
        "INSERT INTO t VALUES (1, 'z', 1)",
        "CREATE INDEX i ON t (\"\")",
        "CREATE TABLE u (a INT REFERENCES t)",
        "CREATE TABLE u (a INT REFERENCES t (\"\"))",
    ] {
        error(&db, sql);
    }
}

#[test]
fn wrong_numbered_columns_are_rejected() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE a (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n INT)",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "INSERT INTO a (n) VALUES (7) RETURNING n, id"),
        "7|1"
    );
    for (sql, expected) in [
        ("INSERT INTO a VALUES (5, 5)", "always gets its number"),
        (
            "INSERT INTO a (n, id) VALUES (5, 5)",
            "always gets its number",
        ),
        ("UPDATE a SET id = 5", "always gets its number"),
        (
            "CREATE TABLE t (id TEXT PRIMARY KEY AUTOINCREMENT)",
            "INTEGER",
        ),
        (
            "CREATE TABLE t (id SERIAL DEFAULT 1 PRIMARY KEY)",
            "no default",
        ),
        (
            "CREATE TABLE t (id INT PRIMARY KEY, n SERIAL)",
            "first of the primary key",
        ),
        ("CREATE TABLE t (id SERIAL)", "first of the primary key"),
        (
            "CREATE TABLE t (a INT, id SERIAL, PRIMARY KEY (a, id))",
            "first of the primary key",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    // This is no keyword where a name is expected.
    run(
        &db,
        "CREATE TABLE t (auto_increment INT, b INT AUTO_INCREMENT, PRIMARY KEY (b))",
    )
    .unwrap();
    rows(&db, "SELECT auto_increment FROM t");
}

#[test]
fn insert_returns_what_was_stored() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE t (id SERIAL PRIMARY KEY, r REAL, v VARCHAR(2), d INT DEFAULT 9)",
    )
    .unwrap();
    let sql = "INSERT INTO t (r, v) VALUES (?, 'ab   '), (2, ?) RETURNING *, r * ? AS \"more\", d+1, t.id";
    let parameters = [Value::Integer(1), Value::Null, Value::Integer(3)];
    let result = run_with(&db, sql, &parameters).unwrap();
    assert_eq!(result.columns, ["id", "r", "v", "d", "more", "d+1", "id"]);
    let expected =
        "[Integer(1), Real(1.0), Text(\"ab\"), Integer(9), Real(3.0), Integer(10), Integer(1)]";
    assert_eq!(format!("{:?}", result.rows[0]), expected);
    assert_eq!((result.rows.len(), result.changes), (2, 2));

    let prepared = db
        .prepare("INSERT INTO t (v) VALUES ($1) RETURNING id, v")
        .unwrap();
    let description = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    assert_eq!(description.parameters, [Some(Type::Text)]);
    assert_eq!(description.columns, ["id", "v"]);
    assert_eq!(description.types, [Some(Type::Int32), Some(Type::Text)]);
    for sql in [
        "INSERT INTO t (r) VALUES (1) RETURNING nothing",
        "INSERT INTO t (r) VALUES (1) RETURNING COUNT(*)",
        "INSERT INTO t (r) VALUES (1) RETURNING 1 / 0",
    ] {
        error(&db, sql);
    }
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t"), "2");
}

#[test]
fn rows_can_come_from_a_query() {
    let db = users();
    run(
        &db,
        "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT, size REAL DEFAULT 7)",
    )
    .unwrap();
    let copy = "INSERT INTO t (name, size) SELECT name, id FROM users WHERE id > 1 ORDER BY id DESC LIMIT 2";
    assert_eq!(run(&db, copy).unwrap().changes, 2);
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|dan|4.0, 2|cat|3.0");
    // From the same table, which must not go on with the new rows.
    let double = "INSERT INTO t (name) SELECT name FROM t RETURNING id + 1, size";
    let result = run(&db, double).unwrap();
    assert_eq!(result.columns, ["id + 1", "size"]);
    assert_eq!(
        rows(&db, "SELECT * FROM t WHERE id > 2"),
        "3|dan|7.0, 4|cat|7.0"
    );
    let count = "INSERT INTO t SELECT 10 * COUNT(*), 'n', NULL FROM t HAVING COUNT(*) > 0";
    run(&db, count).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t WHERE id > 4"), "40|n|NULL");
    for (sql, expected) in [
        ("INSERT INTO t SELECT id FROM users", "expected 3"),
        ("INSERT INTO t SELECT * FROM users", "expected 3"),
        // Also an error if there are no rows.
        (
            "INSERT INTO t (name) SELECT id FROM users WHERE id > 99",
            "wrong type",
        ),
        ("INSERT INTO t (id) SELECT 1", "primary key"),
        ("INSERT INTO t (id) SELECT id FROM missing", "not found"),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }

    let sql = "INSERT INTO t (name) SELECT name FROM users WHERE id = ? RETURNING id";
    let description = wait(
        db.connect(MAIN_BRANCH)
            .describe(&db.prepare(sql).unwrap(), &[]),
    );
    let description = description.unwrap();
    assert_eq!(description.parameters, [Some(Type::Int32)]);
    assert_eq!(description.columns, ["id"]);
    assert_eq!(
        run_with(&db, sql, &[Value::Integer(1)]).unwrap().rows,
        [[Value::Integer(41)]]
    );
}

#[test]
fn a_plus_in_front_changes_nothing() {
    let db = users();
    assert_eq!(
        rows(
            &db,
            "SELECT + 5, - + - + id, +NULL, + 1.5 FROM users WHERE + id = + 2"
        ),
        "5|2|NULL|1.5"
    );
    error(&db, "SELECT + name FROM users");
    error(&db, "SELECT + (1 = 1)");
}

#[test]
fn values_can_be_converted() {
    let db = users();
    for (sql, expected) in [
        ("CAST(id AS TEXT)", "1"),
        ("CAST(2.5 AS INT)", "2"),
        ("CAST(3.5 AS INT)", "4"),
        ("CAST(-2.6 AS INT)", "-3"),
        ("CAST(id AS REAL) / 2", "0.5"),
        ("CAST(0.1 AS TEXT)", "0.1"),
        ("CAST(' 12 ' AS BIGINT) + 1", "13"),
        (
            "CAST('-9223372036854775808' AS BIGINT)",
            "-9223372036854775808",
        ),
        ("'1e3'::float8", "1000.0"),
        ("CAST('yes' AS BOOLEAN)", "true"),
        ("CAST('Fal' AS BOOLEAN)", "false"),
        ("CAST(id = 1 AS INT)", "1"),
        ("CAST(0 AS BOOLEAN)", "false"),
        ("CAST(NULL AS INT)", "NULL"),
        ("CAST('សួស្តី' AS VARCHAR(2))", "សួ"),
        ("CAST(12345 AS VARCHAR(3))", "123"),
        ("ABS(-5)", "5"),
        ("ABS(id - 3.5)", "2.5"),
        ("ABS(NULL)", "NULL"),
    ] {
        let sql = format!("SELECT {sql} FROM users WHERE id = 1");
        assert_eq!(rows(&db, &sql), expected, "{sql}");
    }
    for (sql, expected) in [
        ("CAST(name AS INT)", "\"ann\" is not a valid INTEGER"),
        ("CAST('' AS REAL)", "is not a valid REAL"),
        ("CAST('o' AS BOOLEAN)", "is not a valid BOOLEAN"),
        ("CAST('' AS BOOLEAN)", "is not a valid BOOLEAN"),
        ("CAST('1.5' AS INT)", "is not a valid INTEGER"),
        ("CAST('9223372036854775808' AS INT)", "too large"),
        ("CAST(9223372036854775808.0 AS INT)", "too large"),
        ("CAST('1e999' AS REAL)", "too large"),
        ("CAST(x'00' AS INT)", "cannot convert BLOB to INTEGER"),
        ("CAST(1.5 AS BOOLEAN)", "cannot convert REAL to BOOLEAN"),
        ("CAST(1 AS BLOB)", "cannot convert INTEGER to BLOB"),
        ("ABS(name)", "cannot calculate with TEXT"),
        ("ABS(-9223372036854775808)", "too large"),
        ("ABS(1, 2)", "wrong number of arguments"),
    ] {
        let error = error(&db, &format!("SELECT {sql} FROM users"));
        assert!(error.contains(expected), "{sql}: {error}");
    }
    // Nobody needs the value, so it is no error.
    assert_eq!(
        rows(&db, "SELECT CAST('x' AS INT) FROM users WHERE id > 99"),
        ""
    );
}

#[test]
fn case_and_coalesce_choose_a_value() {
    let db = users();
    for (sql, expected) in [
        (
            "CASE WHEN age > 26 THEN 'old' WHEN age > 20 THEN 'young' ELSE '?' END",
            "old, young, ?, ?",
        ),
        ("CASE WHEN age > 26 THEN id END", "1, NULL, NULL, NULL"),
        (
            "CASE id WHEN 1 THEN 'one' WHEN 1 + 1 THEN 'two' END",
            "one, two, NULL, NULL",
        ),
        // NULL is not equal to NULL.
        (
            "CASE age WHEN NULL THEN 1 WHEN 25.0 THEN 2 ELSE 3 END",
            "3, 2, 3, 3",
        ),
        // Only what is needed is calculated.
        (
            "CASE WHEN id = 1 THEN 0 ELSE 12 / (id - 1) END",
            "0, 12, 6, 4",
        ),
        ("CASE WHEN id > 0 THEN id ELSE 1 / 0 END", "1, 2, 3, 4"),
        // All results have the same type.
        (
            "CASE WHEN id < 3 THEN id ELSE 0.5 END",
            "1.0, 2.0, 0.5, 0.5",
        ),
        ("COALESCE(age, id * 100)", "30, 25, 300, 400"),
        ("COALESCE(age, score, 7)", "30.0, 25.0, 10.0, 1.5"),
        ("COALESCE(NULL, age)", "30, 25, NULL, NULL"),
        ("COALESCE(id, 1 / 0)", "1, 2, 3, 4"),
        ("NULLIF(id, 2)", "1, NULL, 3, 4"),
        ("NULLIF(id, age)", "1, 2, 3, 4"),
        ("NULLIF(id, 3.0)", "1, 2, NULL, 4"),
        ("100 / NULLIF(id - 1, 0)", "NULL, 100, 50, 33"),
    ] {
        assert_eq!(
            rows(&db, &format!("SELECT {sql} FROM users")),
            expected,
            "{sql}"
        );
    }
    for (sql, expected) in [
        (
            "SELECT SUM(CASE WHEN age IS NULL THEN 1 ELSE 0 END), COALESCE(SUM(age), 0) FROM users",
            "2|55",
        ),
        ("SELECT COALESCE(SUM(age), 0) FROM users WHERE id > 99", "0"),
        (
            "SELECT CASE WHEN id < 3 THEN 'a' ELSE 'b' END AS kind, COUNT(*), CASE WHEN COUNT(age) > 0 THEN 1 END
             FROM users GROUP BY kind ORDER BY kind DESC",
            "b|2|NULL, a|2|1",
        ),
        ("SELECT id FROM users WHERE CASE WHEN id = 2 THEN TRUE END", "2"),
        ("SELECT id FROM users ORDER BY COALESCE(age, 26), ABS(id - 4)", "2, 4, 3, 1"),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    run(
        &db,
        "UPDATE users SET age = CASE name WHEN 'cat' THEN 40 ELSE age END WHERE id > 1",
    )
    .unwrap();
    assert_eq!(rows(&db, "SELECT age FROM users"), "30, 25, 40, NULL");
    for sql in [
        "SELECT CASE WHEN id THEN 1 END FROM users",
        "SELECT CASE id WHEN 'a' THEN 1 END FROM users",
        "SELECT CASE WHEN TRUE THEN 1 ELSE 'a' END",
        "SELECT COALESCE(id, name) FROM users",
        "SELECT COALESCE()",
        "SELECT NULLIF(1)",
        "SELECT NULLIF(1, 'a')",
        "SELECT CASE WHEN name = 'ann' THEN age END, COUNT(*) FROM users GROUP BY name",
    ] {
        error(&db, sql);
    }
}

#[test]
fn parameters_get_the_types_that_case_and_cast_need() {
    use Type::{Boolean, Int32, Real, Text};

    let db = users();
    let connection = &mut db.connect(MAIN_BRANCH);
    for (sql, expected) in [
        ("SELECT CAST(? AS INT)", vec![Int32]),
        ("SELECT COALESCE(score, ?) FROM users", vec![Real]),
        ("SELECT NULLIF(?, name) FROM users", vec![Text]),
        (
            "SELECT CASE WHEN ? THEN ? ELSE 'a' END",
            vec![Boolean, Text],
        ),
        (
            "SELECT CASE ? WHEN id THEN 1.5 ELSE ? END FROM users",
            vec![Int32, Real],
        ),
        ("SELECT ABS(?) > 1.5", vec![Real]),
    ] {
        let description = wait(connection.describe(&db.prepare(sql).unwrap(), &[])).unwrap();
        let expected: Vec<_> = expected.into_iter().map(Some).collect();
        assert_eq!(description.parameters, expected, "{sql}");
    }
}

/// Adds a table with the IDs of some users, one of them NULL.
fn users_and_visits() -> Db {
    let db = users();
    run(&db, "CREATE TABLE visits (who INT, day INT)").unwrap();
    run(
        &db,
        "INSERT INTO visits VALUES (1, 10), (3, 11), (3, 12), (NULL, 13)",
    )
    .unwrap();
    db
}

#[test]
fn queries_can_be_inside_expressions() {
    let db = users_and_visits();
    for (sql, expected) in [
        (
            "SELECT name FROM users WHERE id IN (SELECT who FROM visits)",
            "ann, cat",
        ),
        // As one is NULL, nobody knows whether the others are in the list.
        (
            "SELECT name FROM users WHERE id NOT IN (SELECT who FROM visits)",
            "",
        ),
        (
            "SELECT name FROM users WHERE id NOT IN (SELECT who FROM visits WHERE who > 0)",
            "bob, dan",
        ),
        (
            "SELECT name FROM users WHERE age NOT IN (SELECT who FROM visits WHERE who > 9)",
            "ann, bob, cat, dan",
        ),
        (
            "SELECT NULL IN (SELECT who FROM visits), 2 IN (SELECT who FROM visits), 1.0 IN (SELECT who FROM visits)",
            "NULL|NULL|true",
        ),
        (
            "SELECT name FROM users WHERE age = (SELECT MAX(age) FROM users)",
            "ann",
        ),
        (
            "SELECT name FROM users WHERE id > (SELECT AVG(id) FROM users)",
            "cat, dan",
        ),
        (
            "SELECT (SELECT day FROM visits WHERE who = 1) + 1, (SELECT day FROM visits WHERE who = 9)",
            "11|NULL",
        ),
        (
            "SELECT COUNT(*) FROM users WHERE EXISTS (SELECT * FROM visits WHERE day > 12)",
            "4",
        ),
        (
            "SELECT COUNT(*) FROM users WHERE NOT EXISTS (SELECT 1 FROM visits WHERE day > 12)",
            "0",
        ),
        // In each other, and everywhere in a query.
        (
            "SELECT name FROM users WHERE id IN (SELECT who FROM visits WHERE day = (SELECT MAX(day) - 1 FROM visits))",
            "cat",
        ),
        (
            "SELECT u.name, v.day FROM users u JOIN visits v ON v.who = u.id AND v.day > (SELECT MIN(day) FROM visits)",
            "cat|11, cat|12",
        ),
        (
            "SELECT who, COUNT(*) FROM visits GROUP BY who HAVING COUNT(*) > (SELECT 1)",
            "3|2",
        ),
        (
            "SELECT id FROM users ORDER BY id = (SELECT 3) DESC, id LIMIT (SELECT 2)",
            "3, 1",
        ),
        (
            "SELECT CASE WHEN EXISTS (SELECT 1) THEN (SELECT 'yes') END, COALESCE((SELECT NULL), 5)",
            "yes|5",
        ),
        (
            "SELECT name FROM users WHERE id IN (SELECT who FROM visits) OR id = (SELECT 4)",
            "ann, cat, dan",
        ),
        (
            "SELECT name FROM users WHERE id IN (SELECT who FROM visits ORDER BY day DESC LIMIT 2)",
            "cat",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        ("SELECT (SELECT id FROM users)", "more than one row"),
        (
            "SELECT (SELECT id, name FROM users WHERE id = 1)",
            "must have one column",
        ),
        ("SELECT 1 IN (SELECT * FROM users)", "must have one column"),
        (
            "SELECT name IN (SELECT id FROM users) FROM users",
            "cannot compare",
        ),
        (
            "SELECT 1 + (SELECT name FROM users WHERE id = 1)",
            "cannot calculate",
        ),
        ("SELECT id FROM users WHERE (SELECT 1)", "must be BOOLEAN"),
        ("SELECT (SELECT COUNT(*) FROM nowhere)", "\"nowhere\""),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn changes_can_use_queries() {
    let db = users_and_visits();
    for (sql, expected) in [
        (
            "INSERT INTO users (id, name) VALUES ((SELECT MAX(id) + 1 FROM users), 'eve'), ((SELECT MAX(id) + 2 FROM users), 'fay') RETURNING id, name",
            "5|eve, 6|fay",
        ),
        (
            "INSERT INTO visits SELECT id, (SELECT MAX(day) FROM visits) FROM users WHERE id > (SELECT 5) RETURNING *",
            "6|13",
        ),
        (
            "UPDATE users SET age = (SELECT COUNT(*) FROM visits), score = 0 WHERE id IN (SELECT who FROM visits)",
            "",
        ),
        ("SELECT id, age FROM users WHERE score = 0", "1|5, 3|5, 6|5"),
        // All rows are compared with the number from before.
        (
            "DELETE FROM users WHERE id > (SELECT COUNT(*) FROM users) - 2",
            "",
        ),
        ("SELECT id FROM users", "1, 2, 3, 4"),
        (
            "DELETE FROM users WHERE id NOT IN (SELECT id FROM users ORDER BY id LIMIT 1)",
            "",
        ),
        ("SELECT id FROM users", "1"),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
}

#[test]
fn queries_in_expressions_find_rows_by_index() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE big (id SERIAL PRIMARY KEY, a INT)").unwrap();
    run(
        &db,
        "INSERT INTO big (a) VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10)",
    )
    .unwrap();
    for _ in 0..3 {
        run(
            &db,
            "INSERT INTO big (a) SELECT x.a * 10 + y.a FROM big x, big y",
        )
        .unwrap();
        run(&db, "DELETE FROM big WHERE id > 3000").unwrap();
    }
    let explain = |sql: &str| rows(&db, &format!("EXPLAIN {sql}"));
    let found = explain("SELECT * FROM big WHERE id = (SELECT MAX(id) FROM big)");
    assert!(found.starts_with("subquery 1: "), "{found}");
    assert!(
        found.ends_with("search big by primary key (id =), about 1 rows"),
        "{found}"
    );
    let found = explain("SELECT * FROM big WHERE id IN (SELECT a FROM big WHERE id < 5)");
    assert!(
        found.ends_with("search big by primary key (id =) in 4 places, about 4 rows"),
        "{found}"
    );
    let found = explain("SELECT * FROM big WHERE EXISTS (SELECT 1 FROM big WHERE id < 0)");
    assert!(found.ends_with("the condition is never true"), "{found}");
}

#[test]
fn parameters_can_be_in_every_query() {
    let db = users_and_visits();
    let sql = "SELECT ? AS x, name FROM users WHERE id IN (SELECT who FROM visits WHERE day > ? ORDER BY day LIMIT ? OFFSET ?)
               AND name < ? ORDER BY id OFFSET ? LIMIT ?";
    let prepared = db.prepare(sql).unwrap();
    let types = [
        None,
        Some(Type::Int32),
        Some(Type::Integer),
        Some(Type::Integer),
        Some(Type::Text),
        Some(Type::Integer),
        Some(Type::Integer),
    ];
    let description = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    assert_eq!(description.parameters, types);
    assert_eq!(description.columns, ["x", "name"]);
    let integers = |values: [i64; 3]| values.map(Value::Integer);
    let [day, limit, offset] = integers([9, 2, 0]);
    let parameters = [
        Value::Integer(7),
        day,
        limit,
        offset,
        Value::Text("z".into()),
        Value::Integer(1),
        Value::Integer(5),
    ];
    let result = wait(db.run(MAIN_BRANCH, &prepared, &parameters)).unwrap();
    assert_eq!(
        result.rows,
        [[Value::Integer(7), Value::Text("cat".into())]]
    );

    let sql = "SELECT (SELECT day+1 FROM visits WHERE who = ?) AS a, (SELECT 'x, y'), id+1 FROM users LIMIT 1";
    let result = run_with(&db, sql, &[Value::Integer(1)]).unwrap();
    assert_eq!(result.columns[0], "a");
    assert_eq!(result.columns[2], "id+1");
    assert_eq!(result.rows[0][0], Value::Integer(11));
    let sql = "INSERT INTO visits VALUES ((SELECT 1), 2) RETURNING day, who + 1";
    assert_eq!(run(&db, sql).unwrap().columns, ["day", "who + 1"]);
    let description = wait(
        db.connect(MAIN_BRANCH).describe(
            &db.prepare(
                "SELECT (SELECT name FROM users WHERE id = ?), ? IN (SELECT who FROM visits)",
            )
            .unwrap(),
            &[],
        ),
    );
    let description = description.unwrap();
    assert_eq!(description.parameters, [Some(Type::Int32); 2]);
    assert_eq!(description.types, [Some(Type::Text), Some(Type::Boolean)]);
}

#[test]
fn queries_in_expressions_can_use_the_outer_row() {
    let db = users_and_visits();
    run(
        &db,
        "CREATE TABLE notes (id INT PRIMARY KEY, day INT, text TEXT)",
    )
    .unwrap();
    run(
        &db,
        "INSERT INTO notes VALUES (1, 10, 'a'), (2, 12, 'b'), (3, 12, 'c')",
    )
    .unwrap();
    for (sql, expected) in [
        (
            "SELECT name FROM users WHERE EXISTS (SELECT 1 FROM visits WHERE who = users.id)",
            "ann, cat",
        ),
        (
            "SELECT name FROM users u WHERE NOT EXISTS (SELECT 1 FROM visits WHERE who = u.id)",
            "bob, dan",
        ),
        // Without a row there is no NULL either, so NOT IN is true.
        (
            "SELECT name FROM users u WHERE 11 NOT IN (SELECT day FROM visits WHERE who = u.id)",
            "ann, bob, dan",
        ),
        (
            "SELECT name, (SELECT COUNT(*) FROM visits WHERE who = id) FROM users",
            "ann|1, bob|0, cat|2, dan|0",
        ),
        (
            "SELECT id, (SELECT MAX(day) + 1 FROM visits WHERE who = id) AS x FROM users ORDER BY x DESC, id",
            "3|13, 1|11, 2|NULL, 4|NULL",
        ),
        // Also when it compares other than with =, and with a calculation.
        (
            "SELECT id, (SELECT COUNT(*) FROM visits v WHERE v.who < u.id) FROM users u",
            "1|0, 2|1, 3|1, 4|3",
        ),
        (
            "SELECT id FROM users u WHERE EXISTS (SELECT 1 FROM visits WHERE who = u.id - 1)",
            "2, 4",
        ),
        // A name belongs to the closest query that has it.
        (
            "SELECT COUNT(*) FROM visits WHERE day = (SELECT MAX(day) FROM notes)",
            "1",
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT id FROM notes WHERE id = id)",
            "1, 2, 3",
        ),
        // Two levels up, and only from there.
        (
            "SELECT id FROM users u WHERE EXISTS (SELECT 1 FROM visits v WHERE v.who = u.id AND EXISTS (SELECT 1 FROM notes n WHERE n.day = v.day AND n.id < u.id))",
            "3",
        ),
        (
            "SELECT id, (SELECT COUNT(*) + (SELECT COUNT(*) FROM notes n WHERE n.id > u.id) FROM visits WHERE who = 9) FROM users u",
            "1|2, 2|1, 3|0, 4|0",
        ),
        // In groups and joins.
        (
            "SELECT who, (SELECT name FROM users WHERE id = who), COUNT(*) FROM visits GROUP BY who ORDER BY who",
            "NULL|NULL|1, 1|ann|1, 3|cat|2",
        ),
        (
            "SELECT SUM((SELECT COUNT(*) FROM visits WHERE who = id)) FROM users",
            "3",
        ),
        (
            "SELECT who FROM visits v GROUP BY who HAVING COUNT(*) > (SELECT COUNT(*) FROM notes WHERE id = v.who) ORDER BY who",
            "NULL, 3",
        ),
        (
            "SELECT (SELECT COUNT(*) FROM visits WHERE who = id) AS n, COUNT(*) FROM users GROUP BY n ORDER BY n",
            "0|2, 1|1, 2|1",
        ),
        (
            "SELECT u.id, v.day FROM users u JOIN visits v ON v.who = u.id AND EXISTS (SELECT 1 FROM notes n WHERE n.day = v.day)",
            "1|10, 3|12",
        ),
        (
            "SELECT u.id FROM users u LEFT JOIN visits v ON v.who = u.id WHERE (SELECT COUNT(*) FROM notes n WHERE n.day = v.day) = 0 ORDER BY u.id",
            "2, 3, 4",
        ),
        (
            "SELECT DISTINCT (SELECT COUNT(*) > 0 FROM visits WHERE who = id) FROM users LIMIT 1",
            "true",
        ),
        (
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM visits WHERE who = id) LIMIT 1 OFFSET 1",
            "3",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "SELECT (SELECT day FROM visits WHERE who = id) FROM users",
            "more than one row",
        ),
        (
            "SELECT (SELECT day FROM visits WHERE who = name) FROM users",
            "cannot compare",
        ),
        (
            "SELECT (SELECT 1 FROM visits WHERE who = nothing_here) FROM users",
            "nothing_here",
        ),
        (
            "SELECT COUNT(*), (SELECT COUNT(*) FROM visits WHERE who = id) FROM users",
            "must be in GROUP BY",
        ),
        (
            "SELECT u.id FROM users u LEFT JOIN visits v ON EXISTS (SELECT 1 FROM notes WHERE id = u.id)",
            "LEFT JOIN",
        ),
        (
            "SELECT id FROM users LIMIT (SELECT COUNT(*) FROM visits WHERE who = id)",
            "in this place",
        ),
        (
            "INSERT INTO visits VALUES (1, (SELECT id FROM users WHERE id = day))",
            "\"day\"",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    for (sql, expected) in [
        (
            "UPDATE users SET age = (SELECT COUNT(*) FROM visits WHERE who = id) WHERE id <> 4",
            "",
        ),
        ("SELECT id, age FROM users WHERE id < 4", "1|1, 2|0, 3|2"),
        // Each row sees what the others were before.
        (
            "UPDATE users SET age = (SELECT u.age + 1 FROM users u WHERE u.id = users.id - 1) WHERE id IN (2, 3)",
            "",
        ),
        ("SELECT id, age FROM users WHERE id < 4", "1|1, 2|2, 3|1"),
        (
            "INSERT INTO notes SELECT id + 10, (SELECT MAX(day) FROM visits WHERE who = id), name FROM users RETURNING id, day",
            "11|10, 12|NULL, 13|12, 14|NULL",
        ),
        (
            "DELETE FROM users WHERE NOT EXISTS (SELECT 1 FROM visits WHERE who = users.id)",
            "",
        ),
        ("SELECT id FROM users", "1, 3"),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
}

#[test]
fn many_outer_rows_are_found_at_once() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE a (id SERIAL PRIMARY KEY, x INT, r REAL)").unwrap();
    run(
        &db,
        "INSERT INTO a (x) VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9)",
    )
    .unwrap();
    for _ in 0..2 {
        run(
            &db,
            "INSERT INTO a (x) SELECT y.x * 10 + z.x FROM a y, a z WHERE y.x < 10 AND z.id <= 10",
        )
        .unwrap();
    }
    run(&db, "DELETE FROM a WHERE id > 200").unwrap();
    run(&db, "CREATE TABLE b (id SERIAL PRIMARY KEY, x INT, y INT)").unwrap();
    run(
        &db,
        "INSERT INTO b (x, y) SELECT p.x, q.id FROM a p JOIN a q ON q.id <= 20",
    )
    .unwrap();
    run(&db, "UPDATE b SET x = NULL WHERE y = 7").unwrap();
    // The second condition says the same, but not in a way that allows it.
    for (sql, slow) in [
        (
            "SELECT id, (SELECT COUNT(*) FROM b WHERE b.x = a.id) FROM a",
            "b.x >= a.id AND b.x <= a.id",
        ),
        (
            "SELECT id, (SELECT SUM(y) + 1 FROM b WHERE b.x = a.id) FROM a",
            "b.x >= a.id AND b.x <= a.id",
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.x = a.id)",
            "b.x >= a.id AND b.x <= a.id",
        ),
        (
            "SELECT id, 5 IN (SELECT y FROM b WHERE b.x = a.id) FROM a",
            "b.x >= a.id AND b.x <= a.id",
        ),
        (
            "SELECT id, (SELECT DISTINCT x FROM b WHERE b.x = a.id) FROM a",
            "b.x >= a.id AND b.x <= a.id",
        ),
    ] {
        let plan = rows(&db, &format!("EXPLAIN {sql}"));
        assert!(
            plan.contains("subquery 1, for one row: ")
                && plan.contains("subquery 1, or for all rows: "),
            "{plan}"
        );
        assert!(plan.ends_with("find subquery 1 for each row"), "{plan}");
        let slow = sql.replace("b.x = a.id", slow);
        assert!(
            !rows(&db, &format!("EXPLAIN {slow}")).contains("for all rows"),
            "{slow}"
        );
        assert_eq!(rows(&db, sql), rows(&db, &slow), "{sql}");
    }
    // Only b has the values that nobody asks for, so dividing by zero does not matter.
    run(&db, "INSERT INTO b (x, y) VALUES (100000, 0)").unwrap();
    let sql = "SELECT COUNT(*) FROM a WHERE (SELECT MAX(100 / y) FROM b WHERE b.x = a.id) > 0";
    assert_ne!(rows(&db, sql), "0");
    let sql = "SELECT (SELECT y FROM b WHERE b.x = a.id) FROM a";
    assert!(error(&db, sql).contains("more than one row"));
}

#[test]
fn a_transaction_notices_changes_of_what_a_query_inside_read() {
    let db = users_and_visits();
    let mut one = db.connect(MAIN_BRANCH);
    let mut other = db.connect(MAIN_BRANCH);
    wait(one.execute("BEGIN", &[])).unwrap();
    let sql = "UPDATE users SET age = 0 WHERE id = 2 AND NOT EXISTS (SELECT 1 FROM visits WHERE who = users.id)";
    assert_eq!(wait(one.execute(sql, &[])).unwrap().changes, 1);
    wait(other.execute("INSERT INTO visits VALUES (2, 20)", &[])).unwrap();
    assert!(wait(one.execute("COMMIT", &[])).is_err());
}

#[test]
fn parameters_in_queries_that_use_the_outer_row() {
    let db = users_and_visits();
    let sql = "SELECT id FROM users u WHERE (SELECT COUNT(*) FROM visits WHERE who = u.id + ? AND day > ?) = ? ORDER BY id";
    let prepared = db.prepare(sql).unwrap();
    let description = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    let (integer, count) = (Some(Type::Int32), Some(Type::Integer));
    assert_eq!(description.parameters, [integer, integer, count]);
    let parameters = [1, 11, 1].map(Value::Integer);
    let result = wait(db.run(MAIN_BRANCH, &prepared, &parameters)).unwrap();
    assert_eq!(result.rows, [[Value::Integer(2)]]);
}

#[test]
fn queries_can_be_in_from() {
    let db = users_and_visits();
    for (sql, expected) in [
        (
            "SELECT x, name FROM (SELECT id + 1 AS x, name FROM users WHERE id > 1) AS t WHERE x < 5",
            "3|bob, 4|cat",
        ),
        (
            "SELECT * FROM (SELECT name, id FROM users) WHERE id = 2",
            "bob|2",
        ),
        (
            "SELECT t.b, a FROM (SELECT id, name FROM users) AS t (a, b) WHERE a = 1",
            "ann|1",
        ),
        (
            "SELECT t.b, id FROM (SELECT name, id FROM users) t (b) WHERE id = 1",
            "ann|1",
        ),
        (
            "SELECT who, n FROM (SELECT who, COUNT(*) AS n FROM visits GROUP BY who) t WHERE n > 1",
            "3|2",
        ),
        (
            "SELECT MAX(n) FROM (SELECT COUNT(*) AS n FROM visits GROUP BY who) t",
            "2",
        ),
        (
            "SELECT COUNT(*) FROM (SELECT DISTINCT who FROM visits) t",
            "3",
        ),
        (
            "SELECT name FROM (SELECT * FROM users ORDER BY id DESC LIMIT 2) t ORDER BY name",
            "cat, dan",
        ),
        (
            "SELECT name FROM (SELECT * FROM users ORDER BY id LIMIT 3) t LIMIT 1 OFFSET 1",
            "bob",
        ),
        (
            "SELECT x FROM (SELECT x * 2 AS x FROM (SELECT id + 1 AS x FROM users) a WHERE x > 3) b WHERE x < 10",
            "8",
        ),
        (
            "SELECT a.x, b.x FROM (SELECT 1 AS x) a, (SELECT 2 AS x) b",
            "1|2",
        ),
        ("SELECT x IS NULL FROM (SELECT NULL AS x) t", "true"),
        // Joins, where the columns must be NULL without a match.
        (
            "SELECT u.name, t.n FROM users u JOIN (SELECT who, COUNT(*) AS n FROM visits GROUP BY who) t ON t.who = u.id",
            "ann|1, cat|2",
        ),
        (
            "SELECT u.id, t.day FROM users u LEFT JOIN (SELECT who, day FROM visits WHERE day > 11) t ON t.who = u.id",
            "1|NULL, 2|NULL, 3|12, 4|NULL",
        ),
        (
            "SELECT u.id, t.x FROM users u LEFT JOIN (SELECT who, 7 AS x FROM visits) t ON t.who = u.id AND t.who < 3 ORDER BY u.id",
            "1|7, 2|NULL, 3|NULL, 4|NULL",
        ),
        (
            "SELECT t.id, n.id FROM (SELECT u.id, v.day FROM users u LEFT JOIN visits v ON v.who = u.id) t JOIN users n ON n.id = t.id + 1 AND t.day IS NULL",
            "2|3",
        ),
        (
            "SELECT n.id, t.id FROM users n JOIN (SELECT u.id, v.day FROM users u LEFT JOIN visits v ON v.who = u.id) t ON n.id = t.id + 1 AND t.day IS NULL",
            "3|2",
        ),
        ("SELECT COUNT(*) FROM (users CROSS JOIN visits)", "16"),
        (
            "SELECT u.id FROM users u JOIN (visits v JOIN users w ON v.who = w.id) ON u.id = w.id + 1 ORDER BY u.id",
            "2, 4, 4",
        ),
        // With subqueries on both sides.
        (
            "SELECT x FROM (SELECT id AS x FROM users WHERE id IN (SELECT who FROM visits)) t WHERE EXISTS (SELECT 1 FROM visits WHERE who = x AND day > 10)",
            "3",
        ),
        (
            "SELECT (SELECT COUNT(*) FROM visits WHERE who = t.x) FROM (SELECT id AS x FROM users) t",
            "1, 0, 2, 0",
        ),
        (
            "SELECT x, n FROM (SELECT id AS x, (SELECT COUNT(*) FROM visits WHERE who = id) AS n FROM users) t WHERE n > 0",
            "1|1, 3|2",
        ),
        (
            "SELECT id, (SELECT SUM(d) FROM (SELECT day - 10 AS d FROM visits WHERE who = users.id) t) FROM users",
            "1|0, 2|NULL, 3|3, 4|NULL",
        ),
        (
            "SELECT n, COUNT(*) FROM (SELECT LENGTHS.n FROM (SELECT id % 2 AS n FROM users) LENGTHS) t GROUP BY n ORDER BY n",
            "0|2, 1|2",
        ),
    ] {
        let sql = sql.replace("LENGTHS", "l");
        assert_eq!(rows(&db, &sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "SELECT * FROM users u, (SELECT * FROM visits WHERE who = u.id) t",
            "u.id",
        ),
        (
            "SELECT a FROM (SELECT 1 AS a, 2 AS a) t",
            "two columns called a",
        ),
        ("SELECT id FROM (SELECT name FROM users) t", "\"id\""),
        ("SELECT * FROM (SELECT 1) t (a, b)", "names for 2"),
        (
            "SELECT t.id FROM (SELECT id FROM users) t GROUP BY t.id + 1",
            "column id must be in GROUP BY",
        ),
        (
            "SELECT * FROM (SELECT 1 AS x) t, (SELECT 2 AS y) t",
            "twice",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    let result = run(
        &db,
        "SELECT *, t.A, a + 1 FROM (SELECT id AS a, name AS Who FROM users) t",
    )
    .unwrap();
    assert_eq!(result.columns, ["a", "who", "a", "a + 1"]);

    let sql = "SELECT ?, x FROM (SELECT id + ? AS x FROM users WHERE name = ?) t WHERE x = ?";
    let prepared = db.prepare(sql).unwrap();
    let described = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    assert_eq!(
        described.parameters,
        [
            None,
            Some(Type::Int32),
            Some(Type::Text),
            Some(Type::Integer)
        ]
    );
    let parameters = [
        Value::Integer(9),
        Value::Integer(1),
        Value::Text("bob".into()),
        Value::Integer(3),
    ];
    let result = wait(db.run(MAIN_BRANCH, &prepared, &parameters)).unwrap();
    assert_eq!(result.rows, [[Value::Integer(9), Value::Integer(3)]]);
}

#[test]
fn views_are_used_like_tables() {
    let db = users_and_visits();
    for sql in [
        "CREATE VIEW Busy (who, visits) AS SELECT who, COUNT(*) FROM visits GROUP BY who;",
        "CREATE VIEW named AS\n  SELECT id, name <=> 'x' AS n FROM users",
        "CREATE VIEW small AS SELECT id, name, score FROM users WHERE id < 3 -- it's ; here",
        "CREATE VIEW smaller AS SELECT * FROM small WHERE id IN (SELECT who FROM busy) OR EXISTS (SELECT 1 FROM busy WHERE who = small.id)",
        "CREATE VIEW IF NOT EXISTS small AS SELECT 1 AS one",
    ] {
        let result = run(&db, sql);
        if sql.contains(" <=> ") {
            result.unwrap_err();
        } else {
            result.unwrap();
        }
    }
    for (sql, expected) in [
        ("SELECT * FROM busy WHERE visits = 2", "3|2"),
        ("SELECT name FROM SMALL", "ann, bob"),
        (
            "SELECT s.name, b.visits FROM small s LEFT JOIN busy b ON b.who = s.id",
            "ann|1, bob|NULL",
        ),
        (
            "SELECT a.id, b.id FROM small a JOIN small b ON a.id < b.id",
            "1|2",
        ),
        ("SELECT name FROM smaller", "ann"),
        ("SELECT (SELECT MAX(visits) FROM busy)", "2"),
        (
            "INSERT INTO visits SELECT id, 50 FROM smaller RETURNING *",
            "1|50",
        ),
        // It is always up to date.
        ("SELECT visits FROM busy WHERE who = 1", "2"),
        (
            "UPDATE users SET score = (SELECT visits FROM busy WHERE who = id) WHERE id IN (SELECT id FROM smaller)",
            "",
        ),
        ("SELECT id, score FROM small WHERE id = 1", "1|2.0"),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    // A simple one is only another way to write the same.
    let plan = rows(&db, "EXPLAIN SELECT name FROM small WHERE id = 1");
    assert_eq!(
        plan,
        rows(&db, "EXPLAIN SELECT name FROM users WHERE id = 1")
    );

    for (sql, expected) in [
        ("CREATE VIEW SMALL AS SELECT 1 AS a", "exists"),
        ("CREATE VIEW users AS SELECT 1 AS a", "exists"),
        ("CREATE TABLE small (id INT)", "exists"),
        ("CREATE VIEW x AS SELECT id, id FROM users", "two columns"),
        ("CREATE VIEW x (a, b) AS SELECT 1", "more names"),
        ("CREATE VIEW x AS SELECT nothing FROM users", "nothing"),
        ("CREATE VIEW x AS SELECT * FROM missing", "missing"),
        (
            "CREATE OR REPLACE VIEW small AS SELECT * FROM smaller",
            "uses itself",
        ),
        ("INSERT INTO small VALUES (1)", "which is a view"),
        ("DELETE FROM small", "which is a view"),
        ("UPDATE small SET id = 1", "which is a view"),
        ("DROP TABLE small", "not found"),
        ("DROP VIEW users", "not found"),
        (
            "SELECT (SELECT name FROM small WHERE id = day) FROM users",
            "day",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    let connection = db.connect(MAIN_BRANCH);
    let names = wait(connection.views())
        .unwrap()
        .into_iter()
        .map(|view| view.name);
    assert_eq!(names.collect::<Vec<_>>(), ["busy", "small", "smaller"]);
}

#[test]
fn prepared_statements_notice_changes_of_views() {
    let db = users_and_visits();
    run(&db, "CREATE VIEW v AS SELECT id FROM users WHERE id < 3").unwrap();
    let prepared = db.prepare("SELECT COUNT(*) FROM v").unwrap();
    let count =
        || wait(db.run(MAIN_BRANCH, &prepared, &[])).map(|result| result.rows[0][0].clone());
    assert_eq!(count().unwrap(), Value::Integer(2));
    assert_eq!(count().unwrap(), Value::Integer(2));
    run(
        &db,
        "CREATE OR REPLACE VIEW v AS SELECT id FROM users WHERE id < 4",
    )
    .unwrap();
    assert_eq!(count().unwrap(), Value::Integer(3));
    run(&db, "DROP VIEW v").unwrap();
    assert!(matches!(count(), Err(Error::TableNotFound(_))));
    run(&db, "DROP VIEW IF EXISTS v").unwrap();
    run(&db, "CREATE TABLE v (id INT)").unwrap();
    assert_eq!(count().unwrap(), Value::Integer(0));
    // The view stays if its table is dropped, but it cannot be used until there is another.
    run(&db, "CREATE VIEW w AS SELECT id FROM v").unwrap();
    run(&db, "DROP TABLE v").unwrap();
    assert!(error(&db, "SELECT * FROM w").contains("\"v\""));
}

#[test]
fn views_of_views_cannot_take_forever() {
    let db = users();
    run(&db, "CREATE VIEW v0 AS SELECT id FROM users WHERE id = 1").unwrap();
    let mut made = 0;
    for level in 1..20 {
        let below = level - 1;
        let sql = format!(
            "CREATE VIEW v{level} AS SELECT a.id FROM v{below} a JOIN v{below} b ON a.id = b.id"
        );
        match run(&db, &sql) {
            Ok(_) => made = level,
            Err(error) => {
                assert!(error.to_string().contains("more than"), "{error}");
                break;
            }
        }
    }
    assert!((5..12).contains(&made), "{made}");
}

#[test]
fn the_rows_of_queries_can_be_combined() {
    let db = users_and_visits();
    run(&db, "CREATE TABLE l (a INT)").unwrap();
    run(&db, "CREATE TABLE r (a INT)").unwrap();
    run(
        &db,
        "INSERT INTO l VALUES (1), (1), (1), (2), (3), (NULL), (NULL)",
    )
    .unwrap();
    run(&db, "INSERT INTO r VALUES (1), (2), (2), (4), (NULL)").unwrap();
    for (sql, expected) in [
        (
            "SELECT a FROM l UNION SELECT a FROM r ORDER BY a",
            "NULL, 1, 2, 3, 4",
        ),
        (
            "SELECT a FROM l UNION ALL SELECT a FROM r ORDER BY a DESC LIMIT 3",
            "4, 3, 2",
        ),
        ("SELECT a FROM l EXCEPT SELECT a FROM r ORDER BY 1", "3"),
        (
            "SELECT a FROM l EXCEPT ALL SELECT a FROM r ORDER BY 1",
            "NULL, 1, 1, 3",
        ),
        (
            "SELECT a FROM l INTERSECT SELECT a FROM r ORDER BY 1",
            "NULL, 1, 2",
        ),
        (
            "SELECT a FROM r INTERSECT ALL SELECT a FROM l ORDER BY 1",
            "NULL, 1, 2",
        ),
        // From left to right, but INTERSECT first.
        ("SELECT 1 UNION SELECT 2 EXCEPT SELECT 1", "2"),
        (
            "SELECT 1 EXCEPT SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1",
            "1, 1",
        ),
        ("SELECT 1 UNION ALL SELECT 1 UNION SELECT 1", "1"),
        ("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3", "1"),
        ("(SELECT 1 UNION SELECT 2) INTERSECT SELECT 2", "2"),
        ("SELECT 1 EXCEPT (SELECT 2 EXCEPT SELECT 2)", "1"),
        (
            "(SELECT a FROM l ORDER BY a DESC LIMIT 1) UNION ALL (SELECT a FROM r ORDER BY a DESC LIMIT 1) ORDER BY a",
            "3, 4",
        ),
        (
            "(SELECT a FROM l ORDER BY a DESC LIMIT 3) ORDER BY a LIMIT 1",
            "1",
        ),
        (
            "SELECT 1, 'a' UNION SELECT 2.5, NULL ORDER BY 1",
            "1.0|a, 2.5|NULL",
        ),
        ("SELECT 1 UNION SELECT 1.0", "1.0"),
        ("SELECT NULL UNION SELECT 3 ORDER BY 1", "NULL, 3"),
        // Wherever a query can be.
        (
            "SELECT COUNT(*) FROM (SELECT a FROM l UNION SELECT a FROM r) t WHERE a > 1",
            "3",
        ),
        (
            "SELECT name FROM users WHERE id IN (SELECT a FROM l WHERE a = 3 UNION SELECT who FROM visits WHERE day = 10)",
            "ann, cat",
        ),
        (
            "SELECT (SELECT 1 UNION SELECT 1), EXISTS (SELECT a FROM l EXCEPT SELECT a FROM l)",
            "1|false",
        ),
        (
            "SELECT id, (SELECT SUM(x) FROM (SELECT who AS x FROM visits WHERE who = id UNION ALL SELECT a FROM l WHERE a = id) t) FROM users",
            "1|4, 2|2, 3|9, 4|NULL",
        ),
        (
            "SELECT id FROM users WHERE NOT EXISTS (SELECT who FROM visits WHERE who = id UNION SELECT a FROM l WHERE a = id)",
            "4",
        ),
        (
            "INSERT INTO r SELECT 7 UNION SELECT 8 ORDER BY 1 RETURNING a",
            "7, 8",
        ),
        ("DELETE FROM r WHERE a IN (SELECT 7 UNION SELECT 8)", ""),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        ("SELECT 1 UNION SELECT 1, 2", "not 1 and 2"),
        (
            "SELECT 1 EXCEPT SELECT 'a'",
            "EXCEPT cannot combine INTEGER with TEXT",
        ),
        ("SELECT a FROM l UNION SELECT a FROM r ORDER BY b", "\"b\""),
        ("SELECT (SELECT 1 UNION SELECT 2)", "more than one row"),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }

    for sql in [
        "CREATE VIEW both AS (SELECT a AS x FROM l) UNION ALL (SELECT a FROM r);",
        "CREATE VIEW more AS SELECT x FROM both WHERE x > 1 UNION SELECT 9",
    ] {
        run(&db, sql).unwrap();
    }
    assert_eq!(rows(&db, "SELECT * FROM more ORDER BY x"), "2, 3, 4, 9");
    let plan = rows(&db, "EXPLAIN SELECT a FROM l EXCEPT ALL SELECT a FROM r");
    assert!(
        plan.contains("subquery 3: rows of subquery 1 EXCEPT ALL subquery 2"),
        "{plan}"
    );

    // Names come from the first one, and parameters are in the order of the text.
    let sql = "(SELECT a AS n FROM l WHERE a = ?) UNION (SELECT a + ? FROM r WHERE a = ?) ORDER BY n OFFSET ? LIMIT ?";
    let parameters = [3, 10, 4, 1, 5].map(Value::Integer);
    let result = run_with(&db, sql, &parameters).unwrap();
    assert_eq!(
        (result.columns, result.rows),
        (vec!["n".to_owned()], vec![vec![Value::Integer(14)]])
    );
    let prepared = db.prepare(sql).unwrap();
    let described = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    let (integer, count) = (Some(Type::Int32), Some(Type::Integer));
    assert_eq!(
        described.parameters,
        [integer, integer, integer, count, count]
    );
    assert_eq!(described.types, [Some(Type::Integer)]);

    let many = vec!["SELECT 1"; 900].join(" UNION ALL ");
    assert_eq!(
        rows(&db, &format!("SELECT COUNT(*) FROM ({many}) t")),
        "900"
    );
}

#[test]
fn indexes_can_be_descending() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE post (id INT PRIMARY KEY, author INT, day INT, text TEXT)",
    )
    .unwrap();
    for id in 0..2_000 {
        let day = if id % 10 == 0 {
            "NULL".into()
        } else {
            (id * 7 % 300).to_string()
        };
        let sql = format!(
            "INSERT INTO post VALUES ({id}, {}, {day}, 'text {id}')",
            id % 20
        );
        run(&db, &sql).unwrap();
    }
    let queries = [
        "SELECT id FROM post ORDER BY author, day DESC, id LIMIT 5",
        "SELECT id FROM post ORDER BY author DESC, day, id DESC LIMIT 5",
        "SELECT id FROM post WHERE author = 3 AND day < 100 ORDER BY day DESC, id LIMIT 5",
        "SELECT COUNT(*), MIN(day), MAX(day) FROM post WHERE author = 3 AND day >= 20 AND day < 100",
        "SELECT COUNT(*), MIN(day), MAX(day) FROM post WHERE author = 3 AND day > 20",
        "SELECT COUNT(*), MIN(day), MAX(day) FROM post WHERE author = 3 AND day <= 20",
        "SELECT COUNT(*) FROM post WHERE author = 10 AND day IS NULL",
        "SELECT id FROM post WHERE author IN (3, 5) ORDER BY author, day DESC, id LIMIT 3 OFFSET 99",
        "SELECT MAX(day) FROM post WHERE author = 7",
    ];
    let before = queries.map(|sql| rows(&db, sql));
    run(&db, "CREATE INDEX newest ON post (author, day DESC)").unwrap();
    for (sql, expected) in queries.iter().zip(before) {
        assert_eq!(rows(&db, sql), expected, "{sql}");
        let plan = rows(&db, &format!("EXPLAIN {sql}"));
        assert!(
            plan.contains("index newest") && !plan.contains("sort"),
            "{sql}: {plan}"
        );
    }
    // This is neither the order of the index, nor the other way around.
    let plan = rows(
        &db,
        "EXPLAIN SELECT id FROM post ORDER BY author, day, id LIMIT 5",
    );
    assert!(plan.contains("sort"), "{plan}");

    run(&db, "CREATE UNIQUE INDEX by_text ON post (text DESC)").unwrap();
    let error = error(&db, "INSERT INTO post VALUES (5000, 1, 1, 'text 77')");
    assert!(error.contains("by_text"), "{error}");
    assert_eq!(
        rows(&db, "SELECT id FROM post WHERE text = 'text 77'"),
        "77"
    );

    // Foreign keys use it in both tables.
    run(&db, "CREATE TABLE likes (id INT PRIMARY KEY, post TEXT REFERENCES post (text) ON DELETE CASCADE)").unwrap();
    run(&db, "CREATE INDEX by_post ON likes (post DESC)").unwrap();
    run(
        &db,
        "INSERT INTO likes VALUES (1, 'text 1'), (2, 'text 2'), (3, 'text 1')",
    )
    .unwrap();
    assert!(run(&db, "INSERT INTO likes VALUES (4, 'nothing')").is_err());
    run(&db, "DELETE FROM post WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM likes"), "2");
}

#[test]
fn decimal_numbers_are_exact() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE item (id INT PRIMARY KEY, price DECIMAL(10, 2) NOT NULL DEFAULT 9.99, tax NUMERIC(4, 4), r REAL, n INT)").unwrap();
    run(&db, "INSERT INTO item VALUES (1, 1.10, 0.0825, 1.1, 2), (2, 1.005, NULL, 0.5, 1), (3, -20, 0.1, 3, 3)").unwrap();
    run(&db, "INSERT INTO item (id) VALUES (4)").unwrap();
    for (sql, expected) in [
        (
            "SELECT price, tax FROM item",
            "1.10|0.0825, 1.01|NULL, -20.00|0.1000, 9.99|NULL",
        ),
        (
            "SELECT SUM(price), MIN(price), MAX(tax) FROM item",
            "-7.90|-20.00|0.1000",
        ),
        (
            "SELECT AVG(price) FROM item WHERE id < 3",
            "1.05500000000000000000",
        ),
        (
            "SELECT price * tax, price * n, price + 1, -price, ABS(price) FROM item WHERE id = 1",
            "0.090750|2.20|2.10|-1.10|1.10",
        ),
        (
            "SELECT price / 3, price / n, price % 1 FROM item WHERE id = 4",
            "3.3300000000000000|NULL|0.99",
        ),
        // Numbers in the text are exact next to a decimal number, wherever they are.
        (
            "SELECT price * 1.1, price * (1 - 0.1), n * 0.1 * price FROM item WHERE id = 1",
            "1.210|0.990|0.220",
        ),
        ("SELECT id FROM item WHERE price = 1.10", "1"),
        ("SELECT id FROM item WHERE price IN (1.1, 9.990, 5)", "1, 4"),
        (
            "SELECT id FROM item WHERE price BETWEEN 1.005 AND 9.995",
            "1, 2, 4",
        ),
        (
            "SELECT CASE id WHEN 1 THEN price ELSE 0.5 END, COALESCE(tax, 0) FROM item WHERE id < 3",
            "1.10|0.0825, 0.5|0",
        ),
        // And reals with everything else, as before.
        (
            "SELECT 0.1 + 0.2, 1.50, r * 1.5, n * 0.5 FROM item WHERE id = 1",
            "0.30000000000000004|1.5|1.6500000000000001|1.0",
        ),
        (
            "SELECT price * r, price > r, r = 1.1, price = r FROM item WHERE id = 1",
            "1.2100000000000002|false|true|true",
        ),
        (
            "SELECT CAST(price AS INT), CAST(price AS REAL), CAST(price AS TEXT) FROM item WHERE id = 4",
            "10|9.99|9.99",
        ),
        (
            "SELECT CAST(' 12.345 ' AS DECIMAL(5, 2)), CAST(2 AS DECIMAL(3, 1)), CAST(0.125 AS DECIMAL(5, 2)), CAST(2.5 AS DECIMAL(3))",
            "12.35|2.0|0.13|3",
        ),
        (
            "SELECT CAST(123456789012345.678 AS DECIMAL(18, 3))",
            "123456789012345.678",
        ),
        (
            "SELECT price FROM item UNION SELECT n FROM item ORDER BY 1 LIMIT 3",
            "NULL, -20.00, 1",
        ),
        (
            "SELECT COUNT(*), tax + 0.1 FROM item GROUP BY tax + 0.1 ORDER BY 2 DESC",
            "1|0.2000, 1|0.1825, 2|NULL",
        ),
        // Equal numbers are in one group, whatever their digits after the point are.
        (
            "SELECT COUNT(*) FROM (SELECT DISTINCT CASE id WHEN 1 THEN price ELSE 1.1 END AS x FROM item) t",
            "1",
        ),
        (
            "SELECT a.id, b.id FROM item a JOIN item b ON a.price = b.r",
            "1|1",
        ),
        (
            "SELECT a.id, b.id FROM item a JOIN item b ON a.n = b.price + 21",
            "2|3",
        ),
        (
            "SELECT a.id, b.id FROM item a JOIN item b ON a.n = b.price + 23.00",
            "3|3",
        ),
        (
            "SELECT id FROM item WHERE 1.1 IN (SELECT price FROM item WHERE id = 1)",
            "1, 2, 3, 4",
        ),
        (
            "SELECT id FROM item WHERE price > (SELECT AVG(price) FROM item) ORDER BY price DESC",
            "4, 1, 2",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    run(&db, "UPDATE item SET price = price * 1.5 WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT price FROM item WHERE id = 1"), "1.65");
    run(&db, "UPDATE item SET price = r, r = price WHERE id = 1").unwrap();
    assert_eq!(
        rows(&db, "SELECT price, r FROM item WHERE id = 1"),
        "1.10|1.65"
    );
    for (sql, expected) in [
        (
            "INSERT INTO item (id, price) VALUES (9, 100000000)",
            "column \"price\" of type DECIMAL(10, 2)",
        ),
        (
            "INSERT INTO item (id, price) VALUES (9, 99999999.995)",
            "does not fit",
        ),
        (
            "INSERT INTO item (id, price) VALUES (9, 1e30)",
            "does not fit",
        ),
        (
            "INSERT INTO item (id, price) VALUES (9, '1.5')",
            "wrong type",
        ),
        ("SELECT price / 0 FROM item", "division by zero"),
        (
            "SELECT price * 100000000000000000000000000000000001 FROM item",
            "36 digits",
        ),
        ("SELECT CAST(1000 AS DECIMAL(3, 1))", "does not fit"),
        ("SELECT CAST('x' AS DECIMAL(3, 1))", "x"),
        ("CREATE TABLE x (a DECIMAL(37, 2))", "36"),
        ("CREATE TABLE x (a DECIMAL(2, 3))", "36"),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn decimal_numbers_can_be_keys() {
    let db = Database::new(MemoryStore::new());
    let create = |order: &str| {
        run(
            &db,
            "CREATE TABLE p (price DECIMAL(8, 2) PRIMARY KEY, half DECIMAL(8, 1), id INT)",
        )
        .unwrap();
        for id in -200..200 {
            run(
                &db,
                &format!("INSERT INTO p VALUES ({id} * 0.25, {id} * 0.5, {id})"),
            )
            .unwrap();
        }
        run(&db, &format!("CREATE INDEX by_half ON p (half {order})")).unwrap();
    };
    for order in ["", "DESC"] {
        create(order);
        for column in ["price", "half", "price + 0", "half + 0"] {
            for (condition, low) in [
                ("= 10.50", 10.5),
                ("= 10.5", 10.5),
                ("= 10.501", 99.0),
                ("= 10", 10.0),
                ("IN (3, 4.5, 4.51)", 3.0),
                ("> 49.26", 49.5),
                (">= 49.251", 49.5),
            ] {
                let step = if column.starts_with("price") {
                    4.0
                } else {
                    2.0
                };
                let low = if condition.starts_with('>') && step == 2.0 {
                    49.5
                } else {
                    low
                };
                let found = rows(
                    &db,
                    &format!("SELECT MIN(id) FROM p WHERE {column} {condition}"),
                );
                let expected = match low < 99.0 {
                    true => ((low * step) as i64).to_string(),
                    false => "NULL".to_owned(),
                };
                assert_eq!(found, expected, "{column} {condition}");
            }
            for condition in ["< -49.74", "<= -49.75", "< -49.7499999"] {
                let sql =
                    format!("SELECT MAX({column}), COUNT(*) FROM p WHERE {column} {condition}");
                let expected = match column.starts_with("price") {
                    true => "-49.75|2",
                    false => "-50.0|101",
                };
                assert_eq!(rows(&db, &sql), expected, "{sql}");
            }
        }
        let plan = rows(
            &db,
            "EXPLAIN SELECT half FROM p WHERE half > 1.25 ORDER BY half",
        );
        assert!(plan.contains("by_half") && !plan.contains("sort"), "{plan}");
        assert!(plan.contains("without reading the table"), "{plan}");
        // A parameter can be any number.
        for value in [Value::Real(10.5), Value::Decimal(Decimal::new(10_500, 3))] {
            let result = run_with(&db, "SELECT id FROM p WHERE price = ?", &[value]).unwrap();
            assert_eq!(result.rows, [[Value::Integer(42)]]);
        }
        run(
            &db,
            "CREATE TABLE c (id INT PRIMARY KEY, p DECIMAL(10, 2) REFERENCES p)",
        )
        .unwrap();
        run(&db, "INSERT INTO c VALUES (1, 10.5), (2, 10.499)").unwrap();
        assert!(run(&db, "INSERT INTO c VALUES (3, 10.4)").is_err());
        assert!(run(&db, "DELETE FROM p WHERE price = 10.5").is_err());
        assert_eq!(
            rows(&db, "SELECT p.id FROM c JOIN p ON p.price = c.p"),
            "42, 42"
        );
        let error = error(
            &db,
            "CREATE TABLE d (id INT PRIMARY KEY, p DECIMAL(10, 3) REFERENCES p)",
        );
        assert!(error.contains("types"), "{error}");
        run(&db, "DROP TABLE c").unwrap();
        run(&db, "DROP TABLE p").unwrap();
    }
}

#[test]
fn values_stay_small() {
    // As with only a text, so a decimal number makes it no larger.
    assert_eq!(size_of::<Value>(), 32);
}

fn check_integrity(db: &Db) {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    let problems = wait(crate::relational::check_integrity(&snapshot)).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn columns_can_be_added() {
    let db = users();
    run(
        &db,
        "ALTER TABLE users ADD COLUMN city VARCHAR(5) DEFAULT 'pp'",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT id, city FROM users"),
        "1|pp, 2|pp, 3|pp, 4|pp"
    );
    run(
        &db,
        "INSERT INTO users (id, name, city) VALUES (5, 'eve', NULL), (6, 'fay', 'kt')",
    )
    .unwrap();
    run(&db, "INSERT INTO users (id, name) VALUES (7, 'gus')").unwrap();
    run(&db, "UPDATE users SET city = 'sr' WHERE id = 1").unwrap();
    let all = "1|ann|30|2.5|sr, 2|bob|25|NULL|pp, 3|cat|NULL|10.0|pp, 4|dan|NULL|1.5|pp, \
               5|eve|NULL|1.5|NULL, 6|fay|NULL|1.5|kt, 7|gus|NULL|1.5|pp";
    assert_eq!(rows(&db, "SELECT * FROM users"), all);

    // Old rows are found by their default.
    run(&db, "CREATE INDEX by_city ON users (city)").unwrap();
    assert_eq!(
        rows(&db, "SELECT id FROM users WHERE city = 'pp'"),
        "2, 3, 4, 7"
    );
    let plan = rows(&db, "EXPLAIN SELECT id FROM users WHERE city = 'pp'");
    assert!(plan.contains("by_city"), "{plan}");

    // Several at once, all or nothing.
    run(
        &db,
        "ALTER TABLE users ADD a INT NOT NULL DEFAULT 0, ADD b DECIMAL(4, 1) DEFAULT 2.5",
    )
    .unwrap();
    assert_eq!(rows(&db, "SELECT a, b FROM users WHERE id = 2"), "0|2.5");
    let twice = error(&db, "ALTER TABLE users ADD c INT, ADD c TEXT");
    assert_eq!(twice, "column \"c\" already exists");
    assert!(error(&db, "SELECT c FROM users").contains("not found"));
    run(&db, "ALTER TABLE users ADD COLUMN IF NOT EXISTS city INT").unwrap();
    run(&db, "ALTER TABLE users ADD IF NOT EXISTS a TEXT, ADD d INT DEFAULT (1 + 2), ADD COLUMN IF NOT EXISTS e INT").unwrap();
    assert_eq!(
        rows(&db, "SELECT city, a, d, e FROM users WHERE id = 2"),
        "pp|0|3|NULL"
    );
    // A column called "if" is not mistaken for them.
    run(&db, "ALTER TABLE users ADD \"if\" INT").unwrap();
    assert!(error(&db, "ALTER TABLE users ADD \"if\" INT").contains("already exists"));
    run(&db, "ALTER TABLE IF EXISTS nothing ADD x INT").unwrap();
    assert!(error(&db, "ALTER TABLE nothing ADD x INT").contains("not found"));
    check_integrity(&db);
}

#[test]
fn added_columns_must_fit_the_rows() {
    let db = users();
    for (sql, expected) in [
        (
            "ALTER TABLE users ADD x INT NOT NULL",
            "column \"x\" cannot be NULL",
        ),
        (
            "ALTER TABLE users ADD x VARCHAR(2) DEFAULT 'abc'",
            "more than 2 characters",
        ),
        ("ALTER TABLE users ADD x INT DEFAULT 'a'", "wrong type"),
        ("ALTER TABLE users ADD x INT PRIMARY KEY", "not supported"),
        ("ALTER TABLE users ADD x INT UNIQUE", "not supported"),
        (
            "ALTER TABLE users ADD x INT REFERENCES users (id)",
            "not supported",
        ),
        (
            "ALTER TABLE users ADD x INTEGER AUTOINCREMENT",
            "not supported",
        ),
        ("ALTER TABLE users DISABLE TRIGGER ALL", "not supported"),
        ("ALTER TABLE users ADD x INT FIRST", "FIRST"),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(expected), "{sql}: {found}");
    }
    // Without rows, nothing needs the default.
    run(&db, "CREATE TABLE empty (id INT PRIMARY KEY)").unwrap();
    run(
        &db,
        "ALTER TABLE empty ADD x INT NOT NULL, ADD t TIMESTAMP DEFAULT now()",
    )
    .unwrap();
    assert!(error(&db, "INSERT INTO empty (id) VALUES (1)").contains("cannot be NULL"));
    run(&db, "INSERT INTO empty (id, x) VALUES (1, 5)").unwrap();
    assert_eq!(rows(&db, "SELECT x, t IS NOT NULL FROM empty"), "5|true");
}

#[test]
fn constraints_can_be_added_to_tables_with_rows() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE people (name TEXT, id INT, boss INT, city TEXT)",
        "CREATE INDEX by_city ON people (city DESC)",
        "CREATE TABLE pets (id INT, owner INT, kind TEXT, tag INT)",
        "INSERT INTO pets VALUES (2, 10, 'cat', 1), (1, 30, 'dog', NULL), (1, NULL, 'cat', NULL)",
    ] {
        run(&db, sql).unwrap();
    }
    // Several batches, in another order than that of the key.
    for start in (0..3000).step_by(100) {
        let rows = (start..start + 100).map(|n| {
            let (id, boss) = (
                3000 - n,
                if n % 3 == 0 {
                    "NULL".into()
                } else {
                    (n + 1).to_string()
                },
            );
            format!("('p{id}', {id}, {boss}, 'c{}')", id % 7)
        });
        let rows = rows.collect::<Vec<_>>().join(", ");
        run(&db, &format!("INSERT INTO people VALUES {rows}")).unwrap();
    }
    run(&db, "ALTER TABLE people ADD level INT NOT NULL DEFAULT 5").unwrap();
    let all = "SELECT COUNT(*), SUM(id), SUM(boss), MIN(name), COUNT(DISTINCT city), SUM(level) FROM people";
    let before = rows(&db, all);

    run(
        &db,
        "ALTER TABLE ONLY people ADD CONSTRAINT pk_people PRIMARY KEY (id)",
    )
    .unwrap();
    assert_eq!(rows(&db, all), before);
    check_integrity(&db);
    assert_eq!(
        rows(&db, "SELECT * FROM people LIMIT 2"),
        "p1|1|3000|c1|5, p2|2|2999|c2|5"
    );
    let plan = rows(&db, "EXPLAIN SELECT name FROM people WHERE id = 7");
    assert!(plan.contains("primary key (id =)"), "{plan}");
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM people WHERE city = 'c0'"),
        "428"
    );
    run(&db, "ALTER TABLE people ADD FOREIGN KEY (boss) REFERENCES people, ADD CONSTRAINT one_name UNIQUE (name)").unwrap();
    run(&db, "ALTER TABLE pets ADD CONSTRAINT owner FOREIGN KEY (owner) REFERENCES people (id) ON DELETE CASCADE").unwrap();
    run(&db, "ALTER TABLE pets ADD PRIMARY KEY (kind, id)").unwrap();
    assert_eq!(
        rows(&db, "SELECT kind, id, owner FROM pets"),
        "cat|1|NULL, cat|2|10, dog|1|30"
    );
    check_integrity(&db);

    // They are checked from now on.
    for (sql, expected) in [
        ("INSERT INTO people (name, id) VALUES ('x', 7)", "already"),
        (
            "INSERT INTO people (name, id) VALUES ('p7', 9000)",
            "one_name",
        ),
        ("INSERT INTO people (name) VALUES ('x')", "cannot be NULL"),
        (
            "UPDATE people SET boss = 9000 WHERE id = 1",
            "people_boss_fkey",
        ),
        ("INSERT INTO pets VALUES (9, 9000, 'cat', 1)", "owner"),
        ("INSERT INTO pets VALUES (1, 10, 'cat', 1)", "already"),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(expected), "{sql}: {found}");
    }
    run(&db, "UPDATE people SET boss = NULL WHERE boss = 10").unwrap();
    run(&db, "DELETE FROM people WHERE id = 10").unwrap();
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM pets"), "2");
    check_integrity(&db);
}

#[test]
fn added_constraints_must_fit_the_rows() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE parent (id INT PRIMARY KEY, u INT UNIQUE, d DATE)",
        "INSERT INTO parent VALUES (1, 1, '2024-01-01'), (2, NULL, '2024-01-02')",
        "CREATE TABLE t (a INT, b INT, c INT, d TIMESTAMP)",
        "INSERT INTO t VALUES (1, 1, 1, NULL), (1, 2, 3, NULL), (2, 2, NULL, NULL)",
    ] {
        run(&db, sql).unwrap();
    }
    let schema = || format!("{:?}", wait(db.connect(MAIN_BRANCH).tables()).unwrap());
    let (before, content) = (schema(), rows(&db, "SELECT * FROM t"));
    for (sql, expected) in [
        ("ADD PRIMARY KEY (a)", "already"),
        ("ADD PRIMARY KEY (c)", "cannot be NULL"),
        ("ADD PRIMARY KEY (x)", "not found"),
        ("ADD PRIMARY KEY (a, a)", "used twice"),
        ("ADD UNIQUE (a)", "t_a_key"),
        (
            "ADD CONSTRAINT f FOREIGN KEY (c) REFERENCES parent",
            "\"f\"",
        ),
        ("ADD FOREIGN KEY (b) REFERENCES parent (u)", "t_b_fkey"),
        ("ADD FOREIGN KEY (a) REFERENCES parent (d)", "unique index"),
        ("ADD FOREIGN KEY (a) REFERENCES t", "no primary key"),
        ("ADD FOREIGN KEY (a) REFERENCES nothing", "not found"),
        (
            "ADD FOREIGN KEY (a) REFERENCES parent NOT VALID",
            "not supported",
        ),
        ("ADD CHECK (a > 1)", "t_a_check"),
        // The first of the two works, but must not stay.
        ("ADD PRIMARY KEY (a, b), ADD UNIQUE (b)", "t_b_key"),
        (
            "ADD PRIMARY KEY (a, b), ADD PRIMARY KEY (b, a)",
            "more than one",
        ),
    ] {
        let found = error(&db, &format!("ALTER TABLE t {sql}"));
        assert!(found.contains(expected), "{sql}: {found}");
        assert_eq!(schema(), before, "{sql}");
        assert_eq!(rows(&db, "SELECT * FROM t"), content, "{sql}");
    }
    let found = error(&db, "ALTER TABLE parent ADD PRIMARY KEY (u)");
    assert!(found.contains("more than one"), "{found}");
    run(&db, "ALTER TABLE IF EXISTS nothing ADD PRIMARY KEY (a)").unwrap();
    error(&db, "ALTER TABLE nothing ADD PRIMARY KEY (a)");
    check_integrity(&db);
}

#[test]
fn a_new_key_conflicts_with_writers_of_the_table() {
    for sql in [
        "ALTER TABLE t ADD PRIMARY KEY (a)",
        "ALTER TABLE t ADD UNIQUE (a)",
        "ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES users (id)",
    ] {
        let db = users();
        run(&db, "CREATE TABLE t (a INT)").unwrap();
        run(&db, "INSERT INTO t VALUES (1), (2)").unwrap();
        // One adds a row that the constraint does not allow, the other takes a parent away.
        for change in [
            "INSERT INTO t VALUES (1), (99)",
            "DELETE FROM users WHERE id = 1",
        ] {
            if change.starts_with("DELETE") && !sql.contains("FOREIGN") {
                continue;
            }
            let mut writer = db.connect(MAIN_BRANCH);
            wait(writer.execute("BEGIN", &[])).unwrap();
            wait(writer.execute(change, &[])).unwrap();
            let mut other = db.connect(MAIN_BRANCH);
            wait(other.execute("BEGIN", &[])).unwrap();
            wait(other.execute(sql, &[])).unwrap();
            wait(other.execute("COMMIT", &[])).unwrap();
            let result = wait(writer.execute("COMMIT", &[]));
            assert!(
                matches!(result, Err(Error::Conflict { .. })),
                "{sql}: {result:?}"
            );
            check_integrity(&db);
            if change.starts_with("INSERT") && sql.contains("FOREIGN") {
                run(&db, "DROP TABLE t").unwrap();
                run(&db, "CREATE TABLE t (a INT)").unwrap();
                run(&db, "INSERT INTO t VALUES (1), (2)").unwrap();
            }
        }
    }
}

#[test]
fn table_without_a_key_keeps_its_hidden_numbers() {
    let db = users();
    run(&db, "CREATE TABLE logs (message TEXT)").unwrap();
    run(&db, "INSERT INTO logs VALUES ('a'), ('b')").unwrap();
    run(&db, "ALTER TABLE logs ADD level INT DEFAULT 1").unwrap();
    run(&db, "INSERT INTO logs VALUES ('c', 2)").unwrap();
    run(&db, "DELETE FROM logs WHERE message = 'a'").unwrap();
    run(&db, "INSERT INTO logs (message) VALUES ('d')").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM logs"), "b|1, c|2, d|1");
    check_integrity(&db);
}

#[test]
fn adding_a_column_conflicts_with_writers_of_the_table() {
    let db = users();
    let (mut writer, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    wait(writer.execute("BEGIN", &[])).unwrap();
    wait(writer.execute("INSERT INTO users (id, name) VALUES (9, 'ivy')", &[])).unwrap();
    wait(other.execute("ALTER TABLE users ADD x INT NOT NULL DEFAULT 7", &[])).unwrap();
    // Its row was made for the table without the column.
    let result = wait(writer.execute("COMMIT", &[]));
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
    run(&db, "INSERT INTO users (id, name) VALUES (9, 'ivy')").unwrap();
    assert_eq!(rows(&db, "SELECT x FROM users WHERE id = 9"), "7");
    check_integrity(&db);
}

#[test]
fn values_can_be_left_to_their_defaults() {
    let db = users();
    run(
        &db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, a INT DEFAULT 4, \
         b TEXT NOT NULL DEFAULT 'b', c TIMESTAMP DEFAULT now(), d INT)",
    )
    .unwrap();
    run(
        &db,
        "INSERT INTO t VALUES (DEFAULT, DEFAULT, default, DEFAULT, 1)",
    )
    .unwrap();
    run(&db, "INSERT INTO t VALUES (10, 5), (DEFAULT, DEFAULT)").unwrap();
    run(&db, "INSERT INTO t VALUES (DEFAULT)").unwrap();
    run(&db, "INSERT INTO t (d, a) VALUES (DEFAULT, 6)").unwrap();
    let all = "1|4|b|true|1, 10|5|b|true|NULL, 11|4|b|true|NULL, 12|4|b|true|NULL, \
               13|6|b|true|NULL";
    assert_eq!(rows(&db, "SELECT id, a, b, c IS NOT NULL, d FROM t"), all);

    // A column called DEFAULT has to be quoted, as in PostgreSQL.
    let quoted = error(&db, "INSERT INTO t VALUES (20, \"DEFAULT\")");
    assert!(quoted.contains("not found"), "{quoted}");
    // Names of columns ask for exactly these values.
    for sql in [
        "INSERT INTO t (id, a) VALUES (20)",
        "INSERT INTO t VALUES (20, 1, 'x', now(), 1, 1)",
        "INSERT INTO t VALUES (20, 1), (21)",
    ] {
        assert!(error(&db, sql).contains("expected"), "{sql}");
    }
    let prepared = db.prepare("INSERT INTO t VALUES (?, DEFAULT, ?)").unwrap();
    let parameters = [Value::Integer(30), Value::Text("p".into())];
    wait(db.run(MAIN_BRANCH, &prepared, &parameters)).unwrap();
    assert_eq!(rows(&db, "SELECT a, b FROM t WHERE id = 30"), "4|p");

    run(
        &db,
        "CREATE TABLE n (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, a INT)",
    )
    .unwrap();
    run(&db, "INSERT INTO n VALUES (DEFAULT, 1), (DEFAULT, 2)").unwrap();
    run(&db, "INSERT INTO n (a, id) VALUES (3, DEFAULT)").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM n"), "1|1, 2|2, 3|3");
    let given = error(&db, "INSERT INTO n VALUES (DEFAULT, 1), (9, 2)");
    assert!(given.contains("always gets its number"), "{given}");
}

#[test]
fn statements_of_pg_dump_work() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE public.a (id integer NOT NULL, t text)",
        "ALTER TABLE public.a OWNER TO postgres;",
        "ALTER TABLE ONLY public.a OWNER TO \"some one\"",
        "ALTER TABLE IF EXISTS missing OWNER TO postgres",
        "ALTER TABLE ONLY public.a ADD CONSTRAINT a_pkey PRIMARY KEY (id)",
        "CREATE INDEX a_t ON public.a USING btree (t)",
        "CREATE VIEW public.v AS SELECT a.id FROM public.a",
        "ALTER VIEW public.v OWNER TO postgres",
        "INSERT INTO public.a VALUES (1, 'x'), (2, 'y')",
        "UPDATE public.a SET t = 'z' WHERE public.a.id = 2",
        "DELETE FROM public.a WHERE a.id = 1",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        rows(&db, "SELECT public.a.*, v.id FROM public.v, a"),
        "2|z|2"
    );
    run(&db, "DROP VIEW public.v").unwrap();
    run(&db, "DROP INDEX public.a_t").unwrap();
    run(&db, "DROP TABLE public.a").unwrap();

    let missing = run(&db, "ALTER TABLE public.a OWNER TO postgres");
    assert!(matches!(missing, Err(Error::TableNotFound(_))));
    for sql in [
        "CREATE TABLE other.a (id INT)",
        "ALTER TABLE other.a OWNER TO postgres",
        "CREATE INDEX i ON a USING hash (t)",
        "COPY a FROM STDIN (FORMAT binary)",
        "COPY a FROM STDIN (FREEZE)",
        "COPY a TO STDOUT",
        "COPY a FROM 'file'",
        "COPY a FROM STDIN (DELIMITER 'é')",
        "COPY a FROM STDIN (DELIMITER 'x')",
        "COPY a FROM STDIN (QUOTE '\"')",
        "COPY a FROM STDIN (FORMAT csv, QUOTE ',')",
    ] {
        let error = run(&db, sql).expect_err(sql);
        assert!(
            matches!(error, Error::Unsupported(_) | Error::Syntax(_)),
            "{sql}: {error}"
        );
    }
}

#[test]
fn times_with_a_zone_are_moments() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, at TIMESTAMP WITH TIME ZONE, local TIMESTAMP, day DATE)",
        "INSERT INTO t VALUES (1, '2024-03-01 05:00:00+07', '2024-02-29 22:00', '2024-02-29')",
        "INSERT INTO t VALUES (2, '2024-03-01', '2024-03-01 01:00', '2024-03-01')",
        "INSERT INTO t VALUES (3, TIMESTAMP '2024-03-01 09:00+05', NULL, NULL)",
        "INSERT INTO t (id, at) SELECT id + 3, day FROM t WHERE id = 2",
        "CREATE TABLE k (at TIMESTAMPTZ PRIMARY KEY, down TIMESTAMPTZ DEFAULT now())",
        "INSERT INTO k SELECT DISTINCT at, at FROM t",
        "CREATE INDEX k_down ON k (down DESC)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        rows(&db, "SELECT id, at FROM t ORDER BY at DESC, id"),
        "3|2024-03-01 09:00:00+00, 2|2024-03-01 00:00:00+00, 5|2024-03-01 00:00:00+00, \
         1|2024-02-29 22:00:00+00"
    );
    for (filter, ids) in [
        ("at = '2024-02-29 17:00-05'", "1"),
        ("at = local", "1"),
        ("at = day", "2"),
        ("at > TIMESTAMP '2024-02-29 22:00'", "2, 3, 5"),
        ("at >= DATE '2024-03-01' AND at < now()", "2, 3, 5"),
        ("at IN (SELECT local FROM t)", "1"),
        ("local IN (SELECT at FROM t)", "1"),
        ("CAST(at AS TEXT) = '2024-02-29 22:00:00+00'", "1"),
        ("CAST(at AS DATE) = '2024-02-29'", "1"),
        ("CAST(at AS TIMESTAMP) = '2024-02-29 22:00'", "1"),
    ] {
        let sql = format!("SELECT id FROM t WHERE {filter} ORDER BY id");
        assert_eq!(rows(&db, &sql), ids, "{filter}");
    }
    // Also with the key and an index, which need the value as it is stored.
    for (filter, count) in [
        ("at = '2024-03-01 07:00+07'", "1"),
        ("at = TIMESTAMP '2024-03-01'", "1"),
        ("at > DATE '2024-02-29' AND at <= DATE '2024-03-01'", "2"),
        ("down = DATE '2024-03-01'", "1"),
        ("down < TIMESTAMP '2024-03-01'", "1"),
        ("at IN (SELECT local FROM t)", "1"),
    ] {
        let sql = format!("SELECT count(*) FROM k WHERE {filter}");
        assert_eq!(rows(&db, &sql), count, "{filter}");
    }
    assert_eq!(
        rows(&db, "SELECT count(*) FROM t JOIN k ON k.at = t.local"),
        "1"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT local FROM t WHERE id = 1 UNION SELECT at FROM t WHERE id = 1"
        ),
        "2024-02-29 22:00:00+00"
    );
    let types = run(&db, "SELECT now(), LOCALTIMESTAMP, max(at) FROM t")
        .unwrap()
        .types;
    assert_eq!(
        types,
        [
            Some(Type::Instant),
            Some(Type::Timestamp),
            Some(Type::Instant)
        ]
    );
    for sql in [
        "INSERT INTO t (id, at) VALUES (9, 'soon')",
        "SELECT at = 1 FROM t",
    ] {
        run(&db, sql).expect_err(sql);
    }
}

#[test]
fn sequences_of_pg_dump_give_numbers() {
    let mut db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE public.users (id integer NOT NULL, name text)",
        "CREATE SEQUENCE public.users_id_seq AS integer START WITH 1 INCREMENT BY 1 \
         NO MINVALUE NO MAXVALUE CACHE 1;",
        "ALTER SEQUENCE public.users_id_seq OWNER TO postgres",
        "ALTER SEQUENCE public.users_id_seq OWNED BY public.users.id",
        "CREATE TABLE public.posts (id bigint NOT NULL)",
        "ALTER TABLE public.posts ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY ( \
         SEQUENCE NAME public.posts_id_seq START WITH 100 INCREMENT BY 1 NO MINVALUE \
         NO MAXVALUE CACHE 1);",
        "ALTER TABLE ONLY public.users ALTER COLUMN id \
         SET DEFAULT nextval('public.users_id_seq'::regclass)",
        "INSERT INTO users VALUES (3, 'a')",
        "COMMENT ON TABLE public.users IS 'it''s all'",
        "COMMENT ON COLUMN public.users.id IS NULL",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    // There are no numbers without the primary key, and never NULL instead of one.
    let error = run(&db, "INSERT INTO users (name) VALUES ('b')").unwrap_err();
    assert!(
        error.to_string().contains("numbers for column \"id\""),
        "{error}"
    );
    let set = run(
        &db,
        "SELECT pg_catalog.setval('public.users_id_seq', 40, true);",
    )
    .unwrap();
    assert_eq!(
        (set.columns, set.rows),
        (vec!["setval".into()], vec![vec![Value::Integer(40)]])
    );
    for sql in [
        "ALTER TABLE ONLY public.users ADD CONSTRAINT users_pkey PRIMARY KEY (id)",
        "ALTER TABLE ONLY public.posts ADD CONSTRAINT posts_pkey PRIMARY KEY (id)",
    ] {
        run(&db, sql).unwrap();
    }
    // Numbers are not forgotten when the database is opened again.
    db.forget_numbers();
    let insert = "INSERT INTO users (name) VALUES ('b') RETURNING id";
    assert_eq!(rows(&db, insert), "41");
    assert_eq!(
        rows(&db, "INSERT INTO posts (id) VALUES (DEFAULT) RETURNING id"),
        "100"
    );
    run(&db, "INSERT INTO posts VALUES (7)").unwrap_err();

    // The numbers never go back, but can skip some.
    run(&db, "SELECT setval('users_id_seq', 5)").unwrap();
    assert_eq!(rows(&db, insert), "42");
    run(&db, "SELECT setval('users_id_seq', 60, false)").unwrap();
    db.forget_numbers();
    assert_eq!(rows(&db, insert), "60");

    // Columns with numbers have a sequence with the name that PostgreSQL would choose.
    run(&db, "CREATE TABLE my_list (list_id SERIAL PRIMARY KEY)").unwrap();
    run(&db, "SELECT setval('\"my_list_list_id_seq\"'::regclass, 9)").unwrap();
    assert_eq!(
        rows(
            &db,
            "INSERT INTO my_list VALUES (DEFAULT) RETURNING list_id"
        ),
        "10"
    );

    for (sql, reason) in [
        ("CREATE SEQUENCE users_id_seq", "already exists"),
        ("CREATE SEQUENCE users", "already exists"),
        ("CREATE SEQUENCE s INCREMENT BY 2", "count by one"),
        ("CREATE SEQUENCE s MAXVALUE 5", "MAXVALUE"),
        ("CREATE SEQUENCE s SOON", "end of the statement"),
        ("DROP SEQUENCE users_id_seq", "still gives"),
        ("DROP SEQUENCE nope", "not found"),
        ("SELECT setval('nope', 1)", "not found"),
        ("SELECT setval('nope_id_seq', 1)", "not found"),
        ("SELECT setval('users_id_seq', 0)", "below 1"),
        (
            "ALTER SEQUENCE users_id_seq OWNED BY posts.id",
            "more than one column",
        ),
        (
            "ALTER TABLE users ALTER name SET DEFAULT nextval('users_id_seq')",
            "only one",
        ),
        (
            "ALTER TABLE posts ALTER id SET DEFAULT nextval('nope')",
            "only one",
        ),
        ("COMMENT ON TABLE users", "expected IS"),
    ] {
        let error = run(&db, sql).expect_err(sql).to_string();
        assert!(error.contains(reason), "{sql}: {error}");
    }
    run(&db, "CREATE SEQUENCE IF NOT EXISTS users_id_seq").unwrap();
    run(&db, "DROP SEQUENCE IF EXISTS nope").unwrap();
    // A table takes its sequences with it, so all can be made again.
    run(&db, "DROP TABLE users").unwrap();
    run(&db, "CREATE SEQUENCE users_id_seq START 5").unwrap();
    run(&db, "CREATE TABLE users (id INT PRIMARY KEY, name TEXT)").unwrap();
    run(
        &db,
        "ALTER TABLE users ALTER id SET DEFAULT nextval('users_id_seq')",
    )
    .unwrap();
    assert_eq!(rows(&db, insert), "5");
    run(&db, "CREATE SEQUENCE alone").unwrap();
    run(&db, "SELECT setval('alone', 5)").unwrap_err();
    run(&db, "DROP SEQUENCE alone").unwrap();
    assert_eq!(
        wait(async {
            let snapshot = db.read(MAIN_BRANCH).await.unwrap();
            crate::relational::check_integrity(&snapshot).await.unwrap()
        }),
        Vec::<String>::new()
    );
}

#[test]
fn integers_have_the_size_of_their_column() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id SMALLSERIAL PRIMARY KEY, s SMALLINT, i INTEGER, b BIGINT)",
        "INSERT INTO t (s, i, b) VALUES (-32768, 2147483647, 9223372036854775807), (1, 2, 3)",
        "CREATE INDEX t_i ON t (i DESC)",
        // Integers of all sizes can refer to each other.
        "CREATE TABLE child (t_id BIGINT PRIMARY KEY REFERENCES t)",
        "INSERT INTO child VALUES (2)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    for sql in [
        "INSERT INTO t (s) VALUES (32768)",
        "INSERT INTO t (i) VALUES (-2147483649)",
        "INSERT INTO t (id) VALUES (40000)",
        "UPDATE t SET i = i + 1",
        "UPDATE t SET s = b",
    ] {
        let error = run(&db, sql).expect_err(sql);
        assert!(
            matches!(error, Error::NumberTooLarge { .. }),
            "{sql}: {error}"
        );
    }
    for sql in ["SELECT CAST(b AS INT) FROM t", "SELECT '40000'::smallint"] {
        let error = run(&db, sql).expect_err(sql);
        assert!(matches!(error, Error::Calculation(_)), "{sql}: {error}");
    }
    // Values that no row can have are no mistake here.
    assert_eq!(rows(&db, "SELECT id FROM t WHERE i > 3000000000"), "");
    assert_eq!(
        rows(&db, "SELECT id FROM t WHERE i < 3000000000 ORDER BY id"),
        "1, 2"
    );
    assert_eq!(rows(&db, "SELECT id FROM t WHERE s = 100000 OR i = b"), "");
    assert_eq!(rows(&db, "SELECT i + 1 FROM t WHERE id = 1"), "2147483648");
    assert_eq!(rows(&db, "SELECT t.id FROM t JOIN child ON t_id = id"), "2");

    let (small, middle, large) = (Type::Int16, Type::Int32, Type::Integer);
    let sql = "SELECT s, i, b, max(s), sum(s), count(*), coalesce(s, i), coalesce(i, 0),
               1, 3000000000, -1, i + s, -i FROM t GROUP BY s, i, b LIMIT 1";
    let expected = [
        small, middle, large, small, large, large, middle, middle, middle, large, middle, large,
        large,
    ];
    assert_eq!(run(&db, sql).unwrap().types, expected.map(Some));

    run(&db, "SELECT setval('t_id_seq', 32767)").unwrap();
    let error = run(&db, "INSERT INTO t (s) VALUES (1)").unwrap_err();
    assert!(matches!(error, Error::NoNumbersLeft(_)), "{error}");
}

#[test]
fn uuids_are_values() {
    let db = Database::new(MemoryStore::new());
    let (a, b) = (
        "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
        "00000000-0000-0000-0000-0000000000ff",
    );
    for sql in [
        "CREATE TABLE t (id UUID PRIMARY KEY DEFAULT gen_random_uuid(), n INT, other UUID)",
        &format!(
            "INSERT INTO t VALUES ('{}', 1, '{b}'), ('{b}', 2, NULL)",
            a.to_uppercase()
        ),
        "CREATE INDEX t_other ON t (other DESC, n)",
        "CREATE TABLE child (t_id uuid REFERENCES t ON DELETE CASCADE, name TEXT)",
        &format!("INSERT INTO child VALUES ('{{{a}}}', '{a}')"),
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        rows(&db, "SELECT id FROM t ORDER BY id"),
        format!("{b}, {a}")
    );
    for (condition, expected) in [
        (format!("id = '{a}'"), "1"),
        (format!("id > '{b}'"), "1"),
        (format!("id IN ('{b}', '{a}')"), "1, 2"),
        (format!("other = '{b}'"), "1"),
        ("id = (SELECT other FROM t WHERE n = 1)".into(), "2"),
        ("id IN (SELECT t_id FROM child)".into(), "1"),
        (format!("CAST(id AS TEXT) = '{a}'"), "1"),
        ("id = (SELECT CAST(name AS UUID) FROM child)".into(), "1"),
    ] {
        let sql = format!("SELECT n FROM t WHERE {condition} ORDER BY n");
        assert_eq!(rows(&db, &sql), expected, "{condition}");
    }

    // Each row gets another one.
    run(&db, "INSERT INTO t (n) VALUES (3), (4)").unwrap();
    run(
        &db,
        "INSERT INTO t (id, n) VALUES (DEFAULT, 5), (gen_random_uuid(), 6)",
    )
    .unwrap();
    run(
        &db,
        "INSERT INTO t (n, other) SELECT n + 10, gen_random_uuid() FROM t",
    )
    .unwrap();
    let copy = db.prepare("COPY t (n) FROM STDIN").unwrap();
    wait(db.connect(MAIN_BRANCH).copy(&copy, b"20\n21\n")).unwrap();
    run(&db, "UPDATE t SET other = uuid_generate_v4()").unwrap();
    assert_eq!(
        rows(
            &db,
            "SELECT COUNT(*), COUNT(DISTINCT id), COUNT(DISTINCT other) FROM t"
        ),
        "14|14|14"
    );

    for sql in [
        "INSERT INTO t (id) VALUES ('a0eebc99')",
        "INSERT INTO t (id) VALUES (5)",
        "SELECT * FROM t WHERE id = 5",
        "SELECT id FROM t JOIN child ON name = id",
        "SELECT id + 1 FROM t",
        "SELECT gen_random_uuid(1)",
        "CREATE TABLE u (a TEXT DEFAULT gen_random_uuid())",
    ] {
        error(&db, sql);
    }
}

#[test]
fn json_can_be_stored_and_read() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, b JSONB DEFAULT '{}'::jsonb, j JSON)",
        r#"INSERT INTO t VALUES (1, '{"name":"Dara","age":30, "tags":["x","y"]}', '{"a" : 1,"a":2}')"#,
        r#"INSERT INTO t VALUES (2, '[1,null,{"k":"v"}]', '"text"'), (3, NULL, NULL)"#,
        "INSERT INTO t (id) VALUES (4)",
        "CREATE VIEW v AS SELECT id, b ->> 'name' AS name FROM t",
        "ALTER TABLE t ADD c JSONB DEFAULT '[2,1]'",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        rows(&db, "SELECT b, j, c FROM t WHERE id = 1"),
        r#"{"age": 30, "name": "Dara", "tags": ["x", "y"]}|{"a" : 1,"a":2}|[2, 1]"#
    );
    for (expression, expected) in [
        ("b -> 'name'", r#""Dara", NULL, NULL, NULL"#),
        ("b ->> 'name'", "Dara, NULL, NULL, NULL"),
        ("b -> 'tags' ->> -1", "y, NULL, NULL, NULL"),
        ("b ->> 1", "NULL, NULL, NULL, NULL"),
        ("b -> 1", "NULL, null, NULL, NULL"),
        ("b -> 2 ->> 'k'", "NULL, v, NULL, NULL"),
        ("j ->> 'a'", "2, NULL, NULL, NULL"),
        ("CAST(b ->> 'age' AS INT) + 1", "31, NULL, NULL, NULL"),
        ("CAST(j AS JSONB)", r#"{"a": 2}, "text", NULL, NULL"#),
        ("b::text = '{}'", "false, false, NULL, true"),
        ("b IS NULL", "false, false, true, false"),
        (
            "COALESCE(b, '[]')",
            r#"{"age": 30, "name": "Dara", "tags": ["x", "y"]}, [1, null, {"k": "v"}], [], {}"#,
        ),
        (
            "CASE WHEN id = 1 THEN b -> 'age' END",
            "30, NULL, NULL, NULL",
        ),
    ] {
        let sql = format!("SELECT {expression} FROM t ORDER BY id");
        assert_eq!(rows(&db, &sql), expected, "{expression}");
    }
    assert_eq!(
        rows(&db, "SELECT id FROM t WHERE b ->> 'name' = 'Dara'"),
        "1"
    );
    assert_eq!(rows(&db, "SELECT id FROM v WHERE name IS NOT NULL"), "1");
    let sql = "SELECT b ->> 'name', COUNT(b) FROM t GROUP BY b ->> 'name' ORDER BY 1";
    assert_eq!(rows(&db, sql), "NULL|2, Dara|1");
    assert_eq!(
        rows(
            &db,
            "SELECT x ->> 0 FROM (SELECT c AS x FROM t UNION ALL SELECT b FROM t) AS u WHERE x ->> 0 = '1'"
        ),
        "1"
    );
    run(
        &db,
        r#"UPDATE t SET b = '{"z":1,"z":2}', j = b::json WHERE id = 1"#,
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT b, j ->> 'age' FROM t WHERE id = 1"),
        r#"{"z": 2}|30"#
    );

    let prepared = db.prepare("SELECT b -> $1, b ->> $2 FROM t WHERE id = $3 AND b ->> 'z' = $4");
    let found = wait(db.connect(MAIN_BRANCH).describe(&prepared.unwrap(), &[])).unwrap();
    let text = Some(Type::Text);
    assert_eq!(found.parameters, [text, text, Some(Type::Int32), text]);
    assert_eq!(found.types, [Some(Type::Jsonb), text]);
    let prepared = db.prepare("INSERT INTO t (id, b) VALUES ($1, $2)").unwrap();
    let found = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    assert_eq!(found.parameters, [Some(Type::Int32), Some(Type::Jsonb)]);

    for sql in [
        "INSERT INTO t (id, b) VALUES (9, '{a: 1}')",
        "INSERT INTO t (id, j) VALUES (9, '')",
        "INSERT INTO t (id, b) VALUES (9, 5)",
        "INSERT INTO t (id, b) SELECT 9, j ->> 'a' FROM t",
        "SELECT id -> 'a' FROM t",
        "SELECT b -> 1.5 FROM t",
        "SELECT b + 1 FROM t",
        // PostgreSQL can do these with JSONB, but not with JSON.
        "SELECT * FROM t WHERE b = '{}'",
        "SELECT * FROM t WHERE b IN ('{}', '[]')",
        "SELECT * FROM t WHERE b IN (SELECT b FROM t)",
        "SELECT * FROM t x JOIN t y ON x.b = y.b",
        "SELECT b FROM t ORDER BY b",
        "SELECT b FROM t ORDER BY 1",
        "SELECT id FROM t ORDER BY b -> 'a'",
        "SELECT DISTINCT b FROM t",
        "SELECT COUNT(DISTINCT b) FROM t",
        "SELECT MAX(j) FROM t",
        "SELECT b FROM t GROUP BY b",
        "SELECT b FROM t UNION SELECT b FROM t",
        "SELECT b FROM t EXCEPT ALL SELECT b FROM t",
        "CREATE TABLE u (b JSONB PRIMARY KEY)",
        "CREATE TABLE u (id INT PRIMARY KEY, b JSON UNIQUE)",
        "CREATE INDEX t_b ON t (id, b)",
    ] {
        error(&db, sql);
    }
    let long = format!("INSERT INTO t (id, b) VALUES (9, '{}')", "x".repeat(5000));
    assert!(error(&db, &long).len() < 200);
}

#[test]
fn numbers_without_a_limit_keep_their_digits() {
    let db = Database::new(MemoryStore::new());
    let large = "123456789012345678901234567890.123456";
    let small = "-0.000000000000000000000000000000000001";
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, n NUMERIC DEFAULT 1.50, w NUMERIC(36, 18), s DECIMAL(5, 1))",
        &format!("INSERT INTO t VALUES (1, {large}, 1.5, 1), (2, '{small}'::numeric, -1, 2.5)"),
        "INSERT INTO t (id) VALUES (3)",
        "INSERT INTO t VALUES (4, 100, 123456789012345678.000000000000000001, -2)",
        "INSERT INTO t VALUES (5, 1.5, 0, 0), (6, 1.500, NULL, NULL), (7, NULL, NULL, NULL)",
        "ALTER TABLE t ADD later NUMERIC DEFAULT 0.10",
        "CREATE INDEX t_n ON t (n)",
        "CREATE INDEX t_w ON t (w DESC)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let shown = format!("{large}, {small}, 1.50, 100, 1.5, 1.500, NULL");
    assert_eq!(rows(&db, "SELECT n FROM t ORDER BY id"), shown);
    for (sql, expected) in [
        ("SELECT id FROM t ORDER BY n, id", "7, 2, 3, 5, 6, 4, 1"),
        ("SELECT id FROM t WHERE n = 1.5 ORDER BY id", "3, 5, 6"),
        (
            "SELECT n FROM t WHERE n = 1.5 ORDER BY id",
            "1.50, 1.5, 1.500",
        ),
        ("SELECT id FROM t WHERE n = 100", "4"),
        ("SELECT id FROM t WHERE n > 1.5 ORDER BY id", "1, 4"),
        ("SELECT id FROM t WHERE n < 1e-30", "2"),
        (
            "SELECT w FROM t WHERE w >= 1 ORDER BY w",
            "1.500000000000000000, 123456789012345678.000000000000000001",
        ),
        ("SELECT DISTINCT n FROM t WHERE id IN (3, 5, 6)", "1.50"),
        ("SELECT SUM(n) FROM t WHERE id > 2", "104.500"),
        ("SELECT AVG(n) FROM t WHERE id > 2", "26.1250000000000000"),
        ("SELECT later, later * n FROM t WHERE id = 3", "0.10|0.1500"),
        ("SELECT id FROM t WHERE CAST(n AS TEXT) = '1.500'", "6"),
        (
            "SELECT a.id FROM t a JOIN t b ON a.n = b.w ORDER BY a.id",
            "3, 5, 6",
        ),
        (
            "SELECT CAST('1.250' AS NUMERIC), CAST(0.1 AS NUMERIC)",
            "1.250|0.1",
        ),
        (
            "SELECT id FROM t WHERE w = 123456789012345678.000000000000000001",
            "4",
        ),
        (
            "SELECT id FROM t WHERE s < 123456789012345678901234567890 ORDER BY id",
            "1, 2, 4, 5",
        ),
        (
            "SELECT id FROM t WHERE s > -123456789012345678901234567890 ORDER BY id",
            "1, 2, 4, 5",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "INSERT INTO t (id, n) VALUES (9, CAST('1234567890123456789012345678901234567' AS NUMERIC))",
            "36 digits",
        ),
        (
            "INSERT INTO t (id, n) VALUES (9, CAST('0.0000000000000000000000000000000000001' AS NUMERIC))",
            "36 digits",
        ),
        (
            "INSERT INTO t (id, n) VALUES (9, CAST('1x' AS NUMERIC))",
            "not a valid",
        ),
        ("INSERT INTO t (id, n) VALUES (9, 1e40)", "fit"),
        (
            "INSERT INTO t (id, w) VALUES (9, 1000000000000000000)",
            "DECIMAL(36, 18)",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }

    // A primary key keeps the number, but not zeros at its end, unless all have the same.
    run(&db, "CREATE TABLE p (n NUMERIC PRIMARY KEY, x INT)").unwrap();
    let insert = "INSERT INTO p VALUES (1.50, 1), (-3, 2), (0.00, 3), (20, 4) RETURNING n";
    assert_eq!(rows(&db, insert), "1.5, -3, 0, 20");
    assert_eq!(rows(&db, "SELECT n FROM p"), "-3, 0, 1.5, 20");
    assert!(run(&db, "INSERT INTO p VALUES (1.500, 5)").is_err());
    run(
        &db,
        "CREATE TABLE c (n NUMERIC REFERENCES p ON DELETE CASCADE)",
    )
    .unwrap();
    run(&db, "INSERT INTO c VALUES (1.500), (20.0)").unwrap();
    assert!(run(&db, "INSERT INTO c VALUES (1.51)").is_err());
    run(&db, "DELETE FROM p WHERE n = 1.5").unwrap();
    assert_eq!(rows(&db, "SELECT n FROM c"), "20.0");
    run(&db, "CREATE TABLE q (n NUMERIC(30, 4) PRIMARY KEY)").unwrap();
    run(&db, "INSERT INTO q VALUES (1.5), (-7)").unwrap();
    assert_eq!(rows(&db, "SELECT n FROM q"), "-7.0000, 1.5000");
    // Their keys are not the same.
    for column in ["NUMERIC(10, 4)", "NUMERIC", "NUMERIC(30, 3)"] {
        error(&db, &format!("CREATE TABLE d (n {column} REFERENCES q)"));
    }
}

#[test]
fn indexes_find_the_same_numbers_as_reading_all() {
    let mut random = crate::test_util::Random(11);
    let number = |random: &mut crate::test_util::Random| {
        let digits = random.below(1_000_000_000_000) >> random.below(40);
        let sign = ["", "-"][random.below(2)];
        match random.below(5) {
            0 => format!("{sign}{}", digits % 5),
            1 => format!(
                "{sign}{}.{}",
                digits % 3,
                ["5", "50", "500", "05", "49"][random.below(5)]
            ),
            2 => format!("{sign}{digits}{:013}.5", random.below(3)),
            3 => format!("{sign}0.{:018}{digits}", 0),
            _ => format!("{sign}{digits}.{digits}"),
        }
    };
    for columns in [
        "a NUMERIC, b NUMERIC(36, 10)",
        "a DECIMAL(18, 2), b NUMERIC(19, 2)",
    ] {
        for order in ["", "DESC"] {
            let db = Database::new(MemoryStore::new());
            run(
                &db,
                &format!("CREATE TABLE t (id SERIAL PRIMARY KEY, {columns})"),
            )
            .unwrap();
            for (name, on) in [("i", "a"), ("j", "b"), ("k", "b, a")] {
                run(&db, &format!("CREATE INDEX {name} ON t ({on} {order})")).unwrap();
            }
            let mut count = 0;
            for _ in 0..300 {
                let (a, b) = (number(&mut random), number(&mut random));
                // Some are too large for the smaller columns.
                count +=
                    u32::from(run(&db, &format!("INSERT INTO t (a, b) VALUES ({a}, {b})")).is_ok());
            }
            assert!(count > 150, "{count}");
            let mut found = 0;
            for _ in 0..400 {
                let column = ["a", "b"][random.below(2)];
                let operator = ["=", "<", "<=", ">", ">="][random.below(5)];
                let mut value = number(&mut random);
                if random.below(3) == 0 {
                    // As a real.
                    value = format!("CAST({value} AS REAL)");
                }
                let output = ["id", "id, a, b"][random.below(2)];
                let query = |column: &str| {
                    let sql = format!(
                        "SELECT {output} FROM t WHERE {column} {operator} {value} ORDER BY id"
                    );
                    rows(&db, &sql)
                };
                let all = query(&format!("COALESCE({column}, NULL)"));
                assert_eq!(query(column), all, "{columns} {column} {operator} {value}");
                found += usize::from(!all.is_empty());
            }
            assert!(found > 100, "{found}");
            for column in ["a", "b"] {
                let sorted = rows(&db, &format!("SELECT {column} FROM t ORDER BY {column}"));
                let all = rows(
                    &db,
                    &format!("SELECT {column} FROM t ORDER BY COALESCE({column}, NULL)"),
                );
                let shortest = |rows: String| {
                    let rows = rows.split(", ").map(|row| {
                        let number = row.parse::<f64>().unwrap();
                        format!("{number:e}")
                    });
                    rows.collect::<Vec<_>>()
                };
                assert_eq!(shortest(sorted), shortest(all));
            }
            run(&db, "DELETE FROM t WHERE a > 0").unwrap();
            check_integrity(&db);
        }
    }
}

#[test]
fn checks_refuse_rows_for_which_they_are_false() {
    let db = Db::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "INSERT INTO p VALUES (1), (2)",
        "CREATE TABLE t (
             id INT PRIMARY KEY, a INT CHECK (a > 0), b DECIMAL(4, 1) CONSTRAINT small CHECK (b < 10),
             c CHAR(3) DEFAULT 'x' CHECK (c = ANY ((ARRAY['x'::varchar, 'y]'::character varying])::text[]) AND c <> 'q  '::bpchar),
             p INT REFERENCES p ON DELETE SET NULL,
             CHECK (a <> b), CONSTRAINT has_one CHECK (p IS NOT NULL OR a = 1))",
        "INSERT INTO t VALUES (1, 1, 2, 'x', 1), (2, 2, NULL, DEFAULT, 2), (3, 1, 0, NULL, NULL)",
    ] {
        run(&db, sql).unwrap();
    }
    let before = rows(&db, "SELECT * FROM t");
    for (sql, check) in [
        ("INSERT INTO t VALUES (4, 0, 1, 'x', 1)", "t_a_check"),
        (
            "INSERT INTO t VALUES (4, 1, 2, 'x', 1), (5, -1, 1, 'x', 1)",
            "t_a_check",
        ),
        // The value counts as the column stores it, so 9.96 is 10.0.
        ("INSERT INTO t VALUES (4, 1, 9.96, 'x', 1)", "small"),
        ("INSERT INTO t VALUES (4, 1, 1.04, 'x', 1)", "t_check"),
        ("INSERT INTO t VALUES (4, 1, 2, 'z', 1)", "t_c_check"),
        ("INSERT INTO t VALUES (4, 1, 2, 'q', 1)", "t_c_check"),
        ("INSERT INTO t (id, a) SELECT id + 5, 5 FROM t", "has_one"),
        ("UPDATE t SET a = a - 1", "t_a_check"),
        ("UPDATE t SET b = 9.96 WHERE id = 1", "small"),
        // The other column of the check stays the same.
        ("UPDATE t SET b = 1 WHERE id = 1", "t_check"),
        ("UPDATE t SET p = NULL WHERE id = 2", "has_one"),
        ("DELETE FROM p WHERE id = 2", "has_one"),
    ] {
        assert_eq!(
            error(&db, sql),
            format!("a row of table \"t\" breaks its check {check:?}"),
            "{sql}"
        );
        assert_eq!(rows(&db, "SELECT * FROM t"), before, "{sql}");
    }
    run(&db, "DELETE FROM p WHERE id = 1").unwrap();
    run(&db, "UPDATE t SET b = NULL, c = 'y]' WHERE id = 1").unwrap();
    assert_eq!(
        rows(&db, "SELECT id FROM t WHERE p IS NULL AND c = 'y]'"),
        "1"
    );
}

#[test]
fn checks_can_be_added_later() {
    let db = Db::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (a INT, b INT)").unwrap();
    run(&db, "INSERT INTO t VALUES (1, 1), (2, NULL)").unwrap();
    let broken = "a row of table \"t\" breaks its check";
    let add = |check: &str| format!("ALTER TABLE t ADD {check}");
    let refused = error(&db, &add("CONSTRAINT x CHECK (a < 2)"));
    assert_eq!(refused, format!("{broken} \"x\""));
    run(&db, "INSERT INTO t VALUES (3, 3)").unwrap();
    for check in [
        "CHECK (b < 4)",
        "CHECK ((b > 0))",
        "CONSTRAINT x CHECK (a + b < 7)",
    ] {
        run(&db, &add(check)).unwrap();
    }
    for (values, name) in [("0, 4", "t_b_check"), ("0, 0", "t_b_check1"), ("6, 1", "x")] {
        let refused = error(&db, &format!("INSERT INTO t VALUES ({values})"));
        assert_eq!(refused, format!("{broken} {name:?}"));
    }
    let refused = error(&db, &add("COLUMN c INT DEFAULT 5 CHECK (c < 5)"));
    assert_eq!(refused, format!("{broken} \"t_c_check\""));
    run(&db, &add("COLUMN c INT DEFAULT 5 CHECK (c > b)")).unwrap();
    // The other checks still find their columns.
    run(&db, &add("PRIMARY KEY (a)")).unwrap();
    let refused = error(&db, "INSERT INTO t VALUES (4, 3, 3)");
    assert_eq!(refused, format!("{broken} \"t_check\""));

    for wrong in [
        "CHECK (d > 1)",
        "CHECK (a)",
        "CHECK (sum(a) > 1)",
        "CONSTRAINT x CHECK (a > 0)",
        "CHECK (other.a > 1)",
    ] {
        let message = error(&db, &add(wrong));
        assert!(!message.starts_with(broken), "{wrong}: {message}");
    }
}

#[test]
fn partial_indexes_are_used_if_they_have_all_rows() {
    let db = Db::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE users (id INT PRIMARY KEY)",
        "CREATE TABLE t (
             id INT PRIMARY KEY, ok BOOLEAN NOT NULL, status VARCHAR(10), owner INT REFERENCES users,
             price DECIMAL(8, 2), note TEXT)",
        "INSERT INTO users VALUES (1), (2), (3)",
        "CREATE INDEX i_ok ON t (id DESC) WHERE ok",
        "CREATE INDEX i_status ON t (status, id) WHERE ((status)::text = ANY (ARRAY['new'::text, 'paid'::text]))",
        "CREATE INDEX i_price ON t (price) WHERE price > 10",
        "CREATE INDEX i_note ON t (note) WHERE note IS NOT NULL",
    ] {
        run(&db, sql).unwrap();
    }
    for id in 0..300 {
        let status = match id % 40 {
            0 => "new",
            1 => "paid",
            _ => "done",
        };
        let sql = format!(
            "INSERT INTO t VALUES ({id}, {}, '{status}', {}, {id}.5, {})",
            id % 50 == 0,
            id % 3 + 1,
            if id % 7 == 0 { "'n'" } else { "NULL" },
        );
        run(&db, &sql).unwrap();
    }
    let index = |filter: &str| {
        let plan = rows(&db, &format!("EXPLAIN SELECT note FROM t WHERE {filter}"));
        let (_, name) = plan.split_once(" index ")?;
        Some(name.split([' ', ',']).next()?.to_owned())
    };
    for (filter, expected) in [
        ("ok ORDER BY id DESC LIMIT 5", Some("i_ok")),
        ("ok = true", Some("i_ok")),
        ("NOT ok", None),
        ("status = 'new'", Some("i_status")),
        ("status::text = 'paid'::text", Some("i_status")),
        ("status = 'new' OR status = 'paid'", Some("i_status")),
        ("status = 'done'", None),
        ("status IN ('new', 'done')", None),
        ("price > 290", Some("i_price")),
        ("price >= 290 AND price < 295", Some("i_price")),
        ("price = 200.5", Some("i_price")),
        ("price > 9", None),
        ("price < 11", None),
        ("note = 'n'", Some("i_note")),
        ("note IS NOT NULL", Some("i_note")),
        ("note IS NULL", None),
    ] {
        assert_eq!(index(filter).as_deref(), expected, "{filter}");
    }
    // A foreign key needs an index with all rows.
    run(&db, "DROP INDEX t_owner_fkey").unwrap_err();
    run(&db, "CREATE INDEX i_owner ON t (owner) WHERE id < 5").unwrap();
    run(&db, "DELETE FROM users WHERE id = 1").unwrap_err();
    run(&db, "DELETE FROM t WHERE owner = 1").unwrap();
    run(&db, "DELETE FROM users WHERE id = 1").unwrap();
    // Neither side of a join has NULL.
    run(&db, "CREATE TABLE n (note TEXT)").unwrap();
    run(&db, "INSERT INTO n VALUES ('n'), (NULL)").unwrap();
    let join = "SELECT count(t.id), count(*) FROM n LEFT JOIN t ON t.note = n.note";
    assert!(rows(&db, &format!("EXPLAIN {join}")).contains("by index i_note"));
    assert_eq!(rows(&db, join), "28|29");
    check_integrity(&db);
}

#[test]
fn partial_unique_indexes_only_compare_their_rows() {
    let db = Db::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, gone BOOLEAN DEFAULT false)",
        "CREATE UNIQUE INDEX names ON t (name) WHERE NOT gone",
        "INSERT INTO t VALUES (1, 'a', true), (2, 'a', true), (3, 'a', false), (4, 'b', false)",
        "INSERT INTO t VALUES (5, 'a', NULL)",
    ] {
        run(&db, sql).unwrap();
    }
    let twice = "another row has the same value in unique index \"names\"";
    for sql in [
        "INSERT INTO t VALUES (9, 'a')",
        "UPDATE t SET gone = false WHERE id = 1",
        "UPDATE t SET name = 'a' WHERE id = 4",
    ] {
        assert_eq!(error(&db, sql), twice, "{sql}");
    }
    // They change places.
    run(&db, "UPDATE t SET gone = NOT gone WHERE id IN (1, 3)").unwrap();
    assert_eq!(
        rows(&db, "SELECT id FROM t WHERE name = 'a' AND NOT gone"),
        "1"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM t WHERE name = 'a'"), "4");
    run(&db, "ALTER TABLE t ADD c INT").unwrap();
    assert_eq!(error(&db, "INSERT INTO t VALUES (9, 'a')"), twice);
    run(&db, "DELETE FROM t WHERE id = 1").unwrap();
    run(&db, "INSERT INTO t VALUES (9, 'a')").unwrap();
    check_integrity(&db);

    let refused = error(&db, "CREATE TABLE c (n TEXT REFERENCES t (name))");
    assert!(refused.contains("unique index"), "{refused}");
    for (condition, expected) in [
        ("x > 1", "not found"),
        ("id", "a condition"),
        ("count(*) > 1", "COUNT"),
        ("now() > '2020-01-01'", "the time"),
        ("gen_random_uuid() IS NOT NULL", "random"),
    ] {
        let refused = error(&db, &format!("CREATE INDEX i ON t (id) WHERE {condition}"));
        assert!(refused.contains(expected), "{condition}: {refused}");
    }
    let refused = error(&db, "CREATE UNIQUE INDEX i ON t (name) WHERE id > 0");
    assert_eq!(
        refused,
        "another row has the same value in unique index \"i\""
    );
}

#[test]
fn like_compares_with_patterns() {
    let db = Db::new(MemoryStore::new());
    for (condition, expected) in [
        ("'abc' LIKE 'a%'", "true"),
        ("'abc' LIKE 'A%'", "false"),
        ("'abc' ILIKE 'A_C'", "true"),
        ("'ÉA' ILIKE 'éa'", "true"),
        ("'abc' NOT LIKE '%b%'", "false"),
        ("'a%' LIKE 'a\\%'", "true"),
        ("'ab' LIKE 'a!b' ESCAPE '!'", "true"),
        ("'a%' LIKE 'a!%' ESCAPE '!'", "true"),
        ("'a\\' LIKE 'a\\' ESCAPE ''", "true"),
        ("'a%' ~~ like_escape('a!%'::text, '!'::text)", "true"),
        ("'abc' ~~ 'a%' AND 'abc' !~~ 'b%'", "true"),
        ("'abc' ~~* 'A%' AND 'abc' !~~* 'B%'", "true"),
        ("NULL LIKE 'a'", "NULL"),
        ("'a' NOT LIKE NULL", "NULL"),
        ("'abc' LIKE ANY (ARRAY['x', '%c'])", "true"),
        (
            "'abc' ~~* ANY ((ARRAY['x'::varchar, '%C'])::text[])",
            "true",
        ),
        ("'abc' !~~ ALL (ARRAY['x%'::text, 'y%'::text])", "true"),
        ("'abc' NOT LIKE 'a%' OR 1 = 1", "true"),
        ("CAST('a ' AS CHAR(3)) LIKE 'a'", "true"),
    ] {
        assert_eq!(
            rows(&db, &format!("SELECT {condition}")),
            expected,
            "{condition}"
        );
    }
    for (condition, expected) in [
        ("1 LIKE 'a'", "LIKE needs texts, not INTEGER"),
        ("'a' LIKE 2", "LIKE needs texts, not INTEGER"),
        ("'ab' LIKE 'a\\'", "must not end with the escape"),
        ("'a' LIKE 'a' ESCAPE 'xy'", "one character"),
    ] {
        let found = error(&db, &format!("SELECT {condition}"));
        assert!(found.contains(expected), "{condition}: {found}");
    }
}

#[test]
fn like_finds_the_start_of_a_text_in_an_index() {
    let db = Db::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT CHECK (name NOT LIKE '%!%'))",
        "CREATE INDEX by_name ON t (name)",
        "CREATE INDEX emails ON t (id) WHERE name LIKE '%@%'",
    ] {
        run(&db, sql).unwrap();
    }
    for id in 0..300 {
        let end = if id % 100 == 7 { "@x" } else { "" };
        run(&db, &format!("INSERT INTO t VALUES ({id}, 'n{id}{end}')")).unwrap();
    }
    assert!(error(&db, "INSERT INTO t VALUES (999, 'a!')").contains("t_name_check"));
    let explain = |sql: &str| rows(&db, &format!("EXPLAIN {sql}"));
    for (condition, how, count) in [
        ("name LIKE 'n12%'", "index by_name (name in a range)", "11"),
        ("name LIKE 'n12_'", "index by_name (name in a range)", "10"),
        ("name LIKE 'n12'", "index by_name (name =)", "1"),
        ("name LIKE '%@%'", "index emails", "3"),
        ("name LIKE '%12'", "read all of t", "3"),
        ("name ILIKE 'N12%'", "read all of t", "11"),
        ("name LIKE NULL", "never true", "0"),
    ] {
        let plan = explain(&format!("SELECT * FROM t WHERE {condition}"));
        assert!(plan.contains(how), "{condition}: {plan}");
        let sql = format!("SELECT count(*) FROM t WHERE {condition}");
        assert_eq!(rows(&db, &sql), count, "{condition}");
    }
    let found = run_with(
        &db,
        "SELECT id FROM t WHERE name LIKE ?",
        &[Value::Text("n299%".into())],
    );
    assert_eq!(found.unwrap().rows, [[Value::Integer(299)]]);
}

#[test]
fn texts_can_be_changed() {
    let db = Db::new(MemoryStore::new());
    for (expression, expected) in [
        ("'a' || 'b' || 1 + 2 || 'c'", "ab3c"),
        ("2 * 3 || 'x' = '6x' AND true", "true"),
        ("'a' || NULL", "NULL"),
        (
            "'a' || 1.50 || true || CAST('2024-01-02' AS DATE)",
            "a1.50true2024-01-02",
        ),
        ("concat('a', NULL, 1, true)", "a1t"),
        ("concat_ws(', ', 'a', NULL, 'b')", "a, b"),
        ("concat_ws(NULL, 'a')", "NULL"),
        ("lower('ÀB') || upper('éß')", "àbÉß"),
        ("length('សួ') + char_length('ab') + octet_length('é')", "6"),
        ("length(x'000102')", "3"),
        ("substr('hello', 2)", "ello"),
        ("substring('hello' FROM 2 FOR 3)", "ell"),
        ("substring('hello' FOR 2)", "he"),
        ("substring('hello', -1, 4)", "he"),
        ("substr('hello', -9223372036854775807, 3)", ""),
        ("trim('  a ') || '|'", "a|"),
        ("trim(BOTH 'xy' FROM 'xyaxy')", "a"),
        ("trim(LEADING 'x' FROM 'xax')", "ax"),
        ("ltrim('xax', 'x') || rtrim('xax', 'x')", "axxa"),
        ("replace('a-b-c', '-', '+')", "a+b+c"),
        ("replace('abc', '', 'x')", "abc"),
        ("left('hello', 2) || right('hello', 2)", "helo"),
        ("left('hello', -2) || right('hello', -2)", "helllo"),
        ("position('l' in 'hello') + strpos('hello', 'z')", "3"),
        ("starts_with('hello', 'he')", "true"),
        ("\"left\"('abc', 1)", "a"),
    ] {
        assert_eq!(
            rows(&db, &format!("SELECT {expression}")),
            expected,
            "{expression}"
        );
    }
    for (expression, expected) in [
        ("1 || 2", "needs a text"),
        ("lower(1)", "needs a text, not INTEGER"),
        ("left('a', 'b')", "needs an integer"),
        ("substr('a', 1, -1)", "negative substring length"),
        ("replace('a', 'b')", "wrong number of arguments"),
        ("'a' <=> 'b'", "operator <=>"),
    ] {
        let found = error(&db, &format!("SELECT {expression}"));
        assert!(found.contains(expected), "{expression}: {found}");
    }
    // Each one makes it 100 times longer.
    let long = (0..8).fold("'a'".to_owned(), |inner, _| {
        format!("replace({inner}, 'a', '{}')", "a".repeat(100))
    });
    let found = error(&db, &format!("SELECT length({long})"));
    assert!(found.contains("256 MB"), "{found}");

    run(&db, "CREATE TABLE u (id INT PRIMARY KEY, mail TEXT CHECK (mail = lower(mail) AND length(mail) < 9))").unwrap();
    run(&db, "CREATE INDEX i ON u (id) WHERE starts_with(mail, 'a')").unwrap();
    run_with(
        &db,
        "INSERT INTO u VALUES (1, lower(?) || ?)",
        &["AB", "@c"].map(|text| Value::Text(text.into())),
    )
    .unwrap();
    assert!(error(&db, "INSERT INTO u VALUES (2, 'A')").contains("u_mail_check"));
    assert_eq!(
        rows(&db, "SELECT mail FROM u WHERE starts_with(mail, 'a')"),
        "ab@c"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT upper(mail), count(*) FROM u GROUP BY upper(mail)"
        ),
        "AB@C|1"
    );
    let described = db.prepare("SELECT left(?, ?) || ?").unwrap();
    let described = wait(db.connect(MAIN_BRANCH).describe(&described, &[])).unwrap();
    let expected = [Some(Type::Text), Some(Type::Int32), Some(Type::Text)];
    assert_eq!(described.parameters, expected);
}

#[test]
fn insert_can_update_or_skip_rows_that_are_there() {
    let db = Db::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE t (id INT PRIMARY KEY, a TEXT, n INT NOT NULL DEFAULT 1 CHECK (n < 100))",
    )
    .unwrap();
    run(&db, "CREATE UNIQUE INDEX ta ON t (a)").unwrap();
    run(&db, "CREATE UNIQUE INDEX positive ON t (n) WHERE a IS NULL").unwrap();
    run(&db, "INSERT INTO t VALUES (1, 'a', 1), (2, 'b', 2)").unwrap();

    let changes = |sql: &str| run(&db, sql).unwrap().changes;
    // Any unique index counts, and also a row of the same statement.
    let sql = "INSERT INTO t VALUES (1, 'x', 5), (3, 'b', 5), (4, 'd', 5), (4, 'e', 5) ON CONFLICT DO NOTHING";
    assert_eq!(changes(sql), 1);
    assert_eq!(rows(&db, "SELECT * FROM t"), "1|a|1, 2|b|2, 4|d|5");

    let sql = "INSERT INTO t (id, a) VALUES (1, 'new'), (5, 'e') ON CONFLICT (id)
               DO UPDATE SET n = t.n + excluded.n * 10, a = excluded.a || t.a RETURNING *";
    assert_eq!(rows(&db, sql), "1|newa|11, 5|e|1");
    // The key can change too, and DEFAULT is a value like others.
    let sql = "INSERT INTO t VALUES (9, 'b', DEFAULT) ON CONFLICT ON CONSTRAINT ta DO UPDATE SET id = excluded.id, n = 50 WHERE t.n < 3 RETURNING id, n";
    assert_eq!(rows(&db, sql), "9|50");
    assert_eq!(rows(&db, sql), ""); // Is 50 now.
    assert_eq!(rows(&db, "SELECT id FROM t WHERE a = 'b'"), "9");
    assert_eq!(rows(&db, "SELECT count(*) FROM t WHERE id = 2"), "0");

    // A partial index needs the condition, and only has some rows.
    run(&db, "INSERT INTO t VALUES (20, NULL, 60)").unwrap();
    let sql = "INSERT INTO t VALUES (21, NULL, 60), (22, 'z', 60) ON CONFLICT (n) WHERE a IS NULL DO UPDATE SET n = 61";
    assert_eq!(changes(sql), 2);
    assert_eq!(
        rows(&db, "SELECT id, n FROM t WHERE n >= 60"),
        "20|61, 22|60"
    );

    for (rest, expected) in [
        (
            "(1, 'q'), (1, 'q') ON CONFLICT (id) DO UPDATE SET a = 'q'",
            "same row twice",
        ),
        (
            "(70, 'q'), (70, 'q') ON CONFLICT (id) DO UPDATE SET a = 'q'",
            "same row twice",
        ),
        ("(1, 'q') ON CONFLICT (n) DO NOTHING", "no unique index"),
        (
            "(1, 'q') ON CONFLICT ON CONSTRAINT positive DO NOTHING",
            "no unique index",
        ),
        ("(1, 'q') ON CONFLICT (id, a) DO NOTHING", "no unique index"),
        ("(1, 'q') ON CONFLICT (nope) DO NOTHING", "nope"),
        (
            "(1, 'q') ON CONFLICT DO UPDATE SET a = 'q'",
            "needs the columns",
        ),
        (
            "(1, 'q') ON CONFLICT (id) DO UPDATE SET n = n + 1",
            "more than one table",
        ),
        ("(1, 'q') ON CONFLICT (id) DO UPDATE SET a = 'e'", "\"ta\""),
        (
            "(1, 'e') ON CONFLICT (id) DO NOTHING; SELECT 1",
            "one statement",
        ),
        (
            "(1, 'q') ON CONFLICT (id) DO UPDATE SET n = 100",
            "t_n_check",
        ),
        ("(1, 'q') ON CONFLICT (id) DO UPDATE SET n = NULL", "NULL"),
        ("(8, 'e') ON CONFLICT (id) DO NOTHING", "\"ta\""),
        (
            "(1, 'q') ON CONFLICT (id) DO UPDATE SET a = (SELECT excluded.a)",
            "excluded.a",
        ),
    ] {
        let before = rows(&db, "SELECT * FROM t");
        let found = error(&db, &format!("INSERT INTO t (id, a) VALUES {rest}"));
        assert!(found.contains(expected), "{rest}: {found}");
        assert_eq!(rows(&db, "SELECT * FROM t"), before);
    }
    // ON does not belong to the query.
    run(&db, "CREATE TABLE copy (id INT PRIMARY KEY, a TEXT)").unwrap();
    for from in [
        "t",
        "t x",
        "t x, t y",
        "t x JOIN t y ON x.id = y.id",
        "t UNION SELECT 1, 'a' FROM t x, t y",
    ] {
        let column = if from.contains(" y ON") || from == "t x, t y" {
            "x.id"
        } else {
            "id"
        };
        let sql = format!(
            "INSERT INTO copy (id, a) SELECT {column}, 'a' FROM {from} ON CONFLICT DO NOTHING"
        );
        run(&db, &sql).unwrap();
        let count = "SELECT (SELECT count(*) FROM copy) >= (SELECT count(*) FROM t)";
        assert_eq!(rows(&db, count), "true", "{sql}");
        run(&db, "DELETE FROM copy").unwrap();
    }
    // The new row must be valid even if it is left out.
    let found = error(
        &db,
        "INSERT INTO t VALUES (1, 'q', 100) ON CONFLICT DO NOTHING",
    );
    assert!(found.contains("t_n_check"), "{found}");

    let sql = "INSERT INTO t (id, a) SELECT id, 'q' FROM t WHERE id = 1 ON CONFLICT (id) DO UPDATE SET n = (SELECT max(id) FROM t), a = $1 WHERE t.n < $2 RETURNING n + $3";
    let prepared = db.prepare(sql).unwrap();
    let described = wait(db.connect(MAIN_BRANCH).describe(&prepared, &[])).unwrap();
    assert_eq!(
        described.parameters,
        [Some(Type::Text), Some(Type::Int32), Some(Type::Int32)]
    );
    let values = [
        Value::Text("p".into()),
        Value::Integer(90),
        Value::Integer(1),
    ];
    assert_eq!(
        run_with(&db, sql, &values).unwrap().rows,
        [[Value::Integer(23)]]
    );
}

#[test]
fn a_conflict_target_cannot_have_a_query() {
    let db = users();
    for target in ["(id + (SELECT 1))", "(id + $1)"] {
        let sql = format!("INSERT INTO users (id) VALUES (9) ON CONFLICT ({target}) DO NOTHING");
        let result = run_with(
            &db,
            &sql,
            &vec![Value::Integer(1); sql.matches('$').count()],
        );
        assert!(result.is_err(), "{sql}");
    }
}

#[test]
fn upsert_checks_foreign_keys() {
    let db = Db::new(MemoryStore::new());
    run(&db, "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE)").unwrap();
    run(
        &db,
        "CREATE TABLE c (id SERIAL PRIMARY KEY, code INT UNIQUE REFERENCES p (code))",
    )
    .unwrap();
    run(&db, "INSERT INTO p VALUES (1, 10), (2, 20)").unwrap();
    run(&db, "INSERT INTO c (code) VALUES (10)").unwrap();
    let to = |id, code| {
        format!("INSERT INTO p VALUES ({id}, 0) ON CONFLICT (id) DO UPDATE SET code = {code}")
    };
    error(&db, &to(1, 11)); // The child needs 10.
    run(&db, &to(2, 21)).unwrap();
    // Another row takes over what the child needs.
    run(
        &db,
        "INSERT INTO p VALUES (1, 11), (3, 10) ON CONFLICT (id) DO UPDATE SET code = excluded.code",
    )
    .unwrap();
    error(
        &db,
        "INSERT INTO c (code) VALUES (10) ON CONFLICT (code) DO UPDATE SET code = 99",
    );
    let sql = "INSERT INTO c (code) VALUES (10), (11) ON CONFLICT (code) DO UPDATE SET code = 21 RETURNING code";
    assert_eq!(rows(&db, sql), "21, 11");
}

#[test]
fn indexes_can_have_expressions() {
    let db = Db::new(MemoryStore::new());
    let explain = |sql: &str| rows(&db, &format!("EXPLAIN {sql}"));
    run(
        &db,
        "CREATE TABLE u (id INT PRIMARY KEY, mail VARCHAR(20), n INT, data JSONB)",
    )
    .unwrap();
    run(
        &db,
        "INSERT INTO u VALUES (1, 'Ann@x', 1, '{\"k\": \"a\"}'), (2, NULL, 2, NULL)",
    )
    .unwrap();
    run(&db, "CREATE UNIQUE INDEX ON u (lower(mail))").unwrap();
    run(&db, "CREATE INDEX ON public.u USING btree (lower((mail)::text), n DESC, ((data ->> 'k'::text)) /* c */, (n + 1)) WHERE (n > 0)").unwrap();
    run(&db, "CREATE INDEX ON u ((data ->> 'k'))").unwrap();
    run(&db, "CREATE INDEX ON u ((data ->> 'k'), ((n)))").unwrap();
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    let table = wait(find_table(&snapshot, "u")).unwrap();
    let names: Vec<_> = table.indexes.iter().map(|index| &index.name[..]).collect();
    assert_eq!(
        names,
        [
            "u_lower_idx",
            "u_lower_n_expr_expr1_idx",
            "u_expr_idx",
            "u_expr_n_idx"
        ]
    );
    assert_eq!(table.computed.len(), 3); // Equal ones are shared.

    let found = error(&db, "INSERT INTO u VALUES (3, 'ANN@X')");
    assert!(found.contains("u_lower_idx"), "{found}");
    run(&db, "INSERT INTO u VALUES (4, NULL)").unwrap();
    let sql = "SELECT id FROM u WHERE lower(mail) = 'ann@x'";
    assert_eq!(rows(&db, sql), "1");
    assert_eq!(
        explain(sql),
        "search u by index u_lower_idx (lower(mail) =), about 1 rows"
    );
    let sql = "SELECT id FROM u WHERE data ->> 'k' = 'a' AND n = 1";
    assert_eq!(rows(&db, sql), "1");

    // As `pg_dump` writes them.
    run(&db, "CREATE TABLE d (id INT PRIMARY KEY, m NUMERIC(6,2), f DOUBLE PRECISION, t TIMESTAMP, n INT)").unwrap();
    for id in 0..200 {
        run(
            &db,
            &format!("INSERT INTO d VALUES ({id}, {id}, {id}, '2024-01-01 10:00', {id})"),
        )
        .unwrap();
    }
    run(&db, "CREATE INDEX dm ON d (((m * (2)::numeric)))").unwrap();
    run(&db, "CREATE INDEX df ON d (((f / (2)::double precision)))").unwrap();
    run(&db, "CREATE INDEX dt ON d (((t)::date))").unwrap();
    run(
        &db,
        "CREATE INDEX dn ON d (((n > 190)), (((n)::text || 'x'::text)))",
    )
    .unwrap();
    for (condition, index, count) in [
        ("m * 2 = 10", "dm", "1"),
        ("m * 2 IN (10, 20.00) OR m * 2 = 7", "dm", "2"),
        ("f / 2 > 98", "df", "3"),
        ("t::date = '2024-01-02'", "dt", "0"),
        ("n > 190 AND n::text || 'x' = '195x'", "dn", "1"),
    ] {
        let sql = format!("SELECT count(*) FROM d WHERE {condition}");
        assert!(
            explain(&sql).contains(&format!("index {index} ")),
            "{}",
            explain(&sql)
        );
        assert_eq!(rows(&db, &sql), count, "{condition}");
    }
    let sorted = explain("SELECT id FROM d ORDER BY m * 2 LIMIT 3");
    assert!(sorted.contains("in the order of index dm"), "{sorted}");
    let largest = explain("SELECT max(f / 2) FROM d");
    assert!(largest.contains("in the order of index df"), "{largest}");

    // The positions of the columns change.
    run(&db, "ALTER TABLE u ADD COLUMN more INT DEFAULT 5").unwrap();
    run(&db, "CREATE INDEX more ON u ((more + n))").unwrap();
    run(&db, "UPDATE u SET mail = 'Bob@x' WHERE id = 1").unwrap();
    assert_eq!(rows(&db, sql), "1");
    assert_eq!(
        rows(&db, "SELECT id FROM u WHERE lower(mail) = 'ann@x'"),
        ""
    );
    assert_eq!(
        rows(&db, "SELECT id FROM u WHERE lower(mail) = 'bob@x'"),
        "1"
    );
    assert_eq!(rows(&db, "SELECT id FROM u WHERE more + n = 7"), "2");

    let insert = "INSERT INTO u (id, mail, n) VALUES (9, 'BOB@X', 7)";
    let sql =
        format!("{insert} ON CONFLICT (lower(mail)) DO UPDATE SET n = excluded.n RETURNING id, n");
    assert_eq!(rows(&db, &sql), "1|7");
    assert!(
        error(
            &db,
            &format!("{insert} ON CONFLICT (upper(mail)) DO NOTHING")
        )
        .contains("no unique index")
    );
    assert_eq!(
        run(
            &db,
            &format!("{insert} ON CONFLICT ( (lower( mail )) ) DO NOTHING")
        )
        .unwrap()
        .changes,
        0
    );

    // A table without a key has a hidden column at the end.
    run(&db, "CREATE TABLE h (a INT, b TEXT)").unwrap();
    run(&db, "CREATE UNIQUE INDEX hl ON h (lower(b), a)").unwrap();
    run(&db, "CREATE UNIQUE INDEX one ON h ((true)) WHERE a > 100").unwrap();
    run(&db, "INSERT INTO h VALUES (1, 'X'), (2, 'Y'), (101, 'Z')").unwrap();
    assert!(error(&db, "INSERT INTO h VALUES (102, 'Z')").contains("\"one\""));
    run(&db, "ALTER TABLE h ADD COLUMN c INT").unwrap();
    assert_eq!(rows(&db, "SELECT a FROM h WHERE lower(b) = 'y'"), "2");
    run(&db, "ALTER TABLE h ADD PRIMARY KEY (a)").unwrap();
    assert_eq!(rows(&db, "SELECT a FROM h WHERE lower(b) = 'y'"), "2");
    assert!(error(&db, "INSERT INTO h VALUES (103, 'Z')").contains("\"one\""));
    run(&db, "DELETE FROM h WHERE lower(b) = 'x'").unwrap();
    run(&db, "DROP INDEX hl").unwrap();
    check_integrity(&db);

    // A value that cannot be calculated is an error, also for the rows that are there.
    run(&db, "CREATE INDEX part ON h ((100 / (a - 5)))").unwrap();
    assert!(error(&db, "INSERT INTO h VALUES (5, 'five')").contains("division by zero"));
    for (parts, expected) in [
        ("(now())", "cannot depend on the time"),
        ("(gen_random_uuid())", "random"),
        ("((SELECT 1))", "a query or a parameter"),
        ("(lower(nope))", "nope"),
        ("(lower(a))", "needs a text"),
        ("((NULL))", "no type"),
        ("(lower(mail), lower(mail))", "used twice"),
        ("((data -> 'k'))", "JSONB"),
        ("(count(id))", "cannot be used here"),
    ] {
        let table = if expected == "needs a text" { "h" } else { "u" };
        let found = error(&db, &format!("CREATE INDEX bad ON {table} {parts}"));
        assert!(found.contains(expected), "{parts}: {found}");
    }
}

#[test]
fn sizes_are_found_from_the_tree() {
    let db = Database::new(MemoryStore::new());
    run(
        &db,
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT, body TEXT)",
    )
    .unwrap();
    run(&db, "CREATE INDEX items_name ON items (name)").unwrap();
    run(&db, "CREATE TABLE docs (id INT PRIMARY KEY, body TEXT)").unwrap();
    for id in 0..2_000 {
        let row = [
            Value::Integer(id),
            Value::Text(format!("item {id}")),
            Value::Text("x".repeat(200)),
        ];
        run_with(&db, "INSERT INTO items VALUES (?, ?, ?)", &row).unwrap();
    }
    // Each body is in 13 overflow pages.
    for id in 0..10 {
        let row = [Value::Integer(id), Value::Text("y".repeat(50_000))];
        run_with(&db, "INSERT INTO docs VALUES (?, ?)", &row).unwrap();
    }
    let size = |sql: &str| match &run(&db, sql).unwrap().rows[..] {
        [row] => match row[..] {
            [Value::Integer(size)] => size,
            _ => panic!("{sql}: {row:?}"),
        },
        rows => panic!("{sql}: {rows:?}"),
    };

    // 2000 rows of about 230 bytes, and an index with 2000 short names.
    let table = size("SELECT pg_table_size('items')");
    assert!((450_000..650_000).contains(&table), "{table}");
    let indexes = size("SELECT pg_indexes_size('items')");
    assert!((40_000..120_000).contains(&indexes), "{indexes}");
    assert_eq!(size("SELECT pg_relation_size('items')"), table);
    assert_eq!(size("SELECT pg_relation_size('items_name')"), indexes);
    assert_eq!(
        size("SELECT pg_total_relation_size('items')"),
        table + indexes
    );
    let docs = size("SELECT pg_table_size('docs')");
    assert!((10 * 13 * 4096..11 * 14 * 4096).contains(&docs), "{docs}");
    assert_eq!(size("SELECT pg_indexes_size('docs')"), 0);

    // The database is the whole tree, which also has the catalog.
    let database = size("SELECT pg_database_size('visaldb')");
    assert_eq!(database % 4096, 0);
    assert!(database >= table + indexes + docs, "{database}");
    assert!(database < table + indexes + docs + 20 * 4096, "{database}");

    // As PostgreSQL and `pg_dump` write the names.
    for sql in [
        "SELECT pg_catalog.pg_table_size('items'::regclass)",
        "SELECT pg_table_size('public.items')",
        "SELECT pg_table_size('ITEMS')",
        "SELECT (SELECT pg_table_size('items')) WHERE pg_table_size('items') > 0",
    ] {
        assert_eq!(size(sql), table, "{sql}");
    }
    let found = run_with(
        &db,
        "SELECT pg_table_size(?)",
        &[Value::Text("items".into())],
    );
    assert_eq!(found.unwrap().rows, [[Value::Integer(table)]]);
    assert_eq!(rows(&db, "SELECT pg_table_size(NULL)"), "NULL");
    assert_eq!(
        error(&db, "SELECT pg_table_size('nope')"),
        "table \"nope\" not found"
    );
    assert!(error(&db, "SELECT pg_table_size(name) FROM items").contains("not given"));
    // An OID, as tools pass for each row of the catalog. Those sizes are not known.
    assert_eq!(rows(&db, "SELECT pg_table_size(1)"), "NULL");
    assert!(error(&db, "SELECT pg_table_size(true)").contains("must be text"));
    assert!(error(&db, "SELECT pg_table_size()").contains("wrong number"));

    // Smaller after deleting, at once and without GC.
    run(&db, "DELETE FROM items WHERE id >= 1000").unwrap();
    let after = size("SELECT pg_table_size('items')");
    assert!(after < table * 6 / 10, "{after} of {table}");
}

/// Tables like those that tools for PostgreSQL show, with what their catalog queries ask about.
fn parents_and_children() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE parents (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL)",
        "CREATE TABLE children (
             id SERIAL PRIMARY KEY,
             parent_id INT REFERENCES parents (id) ON DELETE CASCADE,
             note TEXT DEFAULT 'x' CHECK (length(note) > 0),
             price NUMERIC(10, 2)
         )",
        "CREATE INDEX children_by_note ON children (note DESC)",
        "CREATE VIEW cheap AS SELECT id, price FROM children WHERE price < 10",
        "CREATE TABLE lonely (a INT)",
    ] {
        run(&db, sql).unwrap();
    }
    db
}

#[test]
fn the_catalog_describes_the_tables() {
    let db = parents_and_children();
    assert_eq!(
        rows(
            &db,
            "SELECT relname, relkind, relhastriggers FROM pg_catalog.pg_class
                   WHERE relnamespace = 2200 AND relkind IN ('r', 'v') ORDER BY relname"
        ),
        // In PostgreSQL, a foreign key is kept by triggers on both tables.
        "cheap|v|false, children|r|true, lonely|r|false, parents|r|true"
    );
    assert_eq!(
        rows(&db, "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attidentity,
                          pg_get_expr(d.adbin, d.adrelid)
                   FROM pg_catalog.pg_attribute a
                   LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                   WHERE a.attrelid = 'children'::regclass ORDER BY a.attnum"),
        "id|integer|true||nextval('children_id_seq'::regclass), parent_id|integer|false||NULL, note|text|false||'x', \
         price|numeric(10,2)|false||NULL"
    );
    // The columns of a view are those of its query.
    assert_eq!(
        rows(
            &db,
            "SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute
                   WHERE attrelid = 'cheap'::regclass ORDER BY attnum"
        ),
        "id|integer, price|numeric"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint
                   WHERE conrelid = 'children'::regclass ORDER BY conname"
        ),
        "children_note_check|c|CHECK ((length(note) > 0)), \
         children_parent_id_fkey|f|FOREIGN KEY (parent_id) REFERENCES parents(id) ON DELETE CASCADE, \
         children_pkey|p|PRIMARY KEY (id)"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT pg_get_indexdef(i.indexrelid), i.indkey, i.indoption FROM pg_index i
                   JOIN pg_class c ON c.oid = i.indexrelid WHERE c.relname = 'children_by_note'"
        ),
        "CREATE INDEX children_by_note ON public.children USING btree (note DESC)|3|3"
    );
    // A name and an OID, both ways. Tools write the OID in quotes.
    let oid = rows(&db, "SELECT 'parents'::regclass");
    assert_eq!(
        rows(
            &db,
            &format!("SELECT relname, oid::regclass FROM pg_class WHERE oid = '{oid}'")
        ),
        "parents|parents"
    );
    assert!(error(&db, "SELECT 'nothing'::regclass").contains("does not exist"));
    assert_eq!(
        rows(
            &db,
            "SELECT current_database(), session_user, current_schema(), \
                   quote_ident('Parents'), quote_ident('select'), quote_ident('_x1')"
        ),
        "visaldb|visaldb|public|\"Parents\"|\"select\"|_x1"
    );
    // Tables of the catalog that this has no rows for.
    assert_eq!(rows(&db, "SELECT count(*) FROM pg_catalog.pg_policy"), "0");
    assert_eq!(
        rows(&db, "SELECT tableoid FROM pg_catalog.pg_class LIMIT 1"),
        "1259"
    );
}

#[test]
fn the_sql_that_catalog_queries_use_works() {
    let db = users();
    for (sql, expected) in [
        // string_agg, in the order of the rows, without NULL.
        (
            "SELECT string_agg(name, ',') FROM (SELECT name FROM users ORDER BY id) AS s",
            "ann,bob,cat,dan",
        ),
        (
            "SELECT string_agg(CAST(age AS TEXT), '+') FROM users",
            "30+25",
        ),
        (
            "SELECT string_agg(name, ',') FROM users WHERE id > 9",
            "NULL",
        ),
        // Regular expressions.
        (
            "SELECT 'Abc' ~ 'b', 'Abc' ~ '^a', 'Abc' ~* '^a', 'Abc' !~ '^a', 'Abc' !~* '^a'",
            "true|false|true|true|false",
        ),
        // A text in quotes is of the type that it is compared with.
        ("SELECT name FROM users WHERE id = '2'", "bob"),
        ("SELECT count(*) FROM users WHERE (age > 26) = 't'", "1"),
        // Arrays are texts, as PostgreSQL writes them. Vectors count from 0.
        (
            "SELECT ('10 20 30'::int2vector)[0], ('10 20 30'::int2vector)[2], ('{4,5}'::int[])[1]",
            "10|30|4",
        ),
        (
            "SELECT array_upper('10 20'::int2vector, 1), array_upper('{4,5}'::int[], 1)",
            "1|2",
        ),
        (
            "SELECT array(SELECT name FROM users ORDER BY 1), array(SELECT 1 WHERE false)",
            "{ann,bob,cat,dan}|{}",
        ),
        (
            "SELECT name FROM users WHERE id = ANY ('{1,3}'::int[]) ORDER BY 1",
            "ann, cat",
        ),
        // Functions that return rows.
        ("SELECT * FROM generate_series(1, 3)", "1, 2, 3"),
        (
            "SELECT s, s * 2 FROM generate_series(10, 1, -4) s",
            "10|20, 6|12, 2|4",
        ),
        (
            "SELECT t.x, t.n FROM generate_series(5, 6) WITH ORDINALITY AS t(x, n)",
            "5|1, 6|2",
        ),
        (
            "SELECT u.name, s FROM users u, generate_series(1, 2) s WHERE u.id = 1",
            "ann|1, ann|2",
        ),
        (
            "SELECT (SELECT string_agg(CAST(s AS TEXT), ',') FROM generate_series(1, u.id) s) FROM users u ORDER BY u.id",
            "1, 1,2, 1,2,3, 1,2,3,4",
        ),
        ("SELECT x FROM unnest('{a,b}') x", "a, b"),
        (
            "SELECT t.x, t.n FROM unnest('{a,b}'::text[]) WITH ORDINALITY AS t(x, n)",
            "a|1, b|2",
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT 1 UNION ALL VALUES (3)) ORDER BY 1",
            "1, 3",
        ),
        // As PostgreSQL writes them.
        (
            "SELECT pg_size_pretty(0), pg_size_pretty(10239), pg_size_pretty(10240), pg_size_pretty(1000000), \
             pg_size_pretty(20971519), pg_size_pretty(-10240), pg_size_pretty(9223372036854775807)",
            "0 bytes|10239 bytes|10 kB|977 kB|20 MB|-10 kB|8192 PB",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "SELECT * FROM generate_series(1, 2000000)",
            "more than 1000000",
        ),
        // Bounds that are only known while the query runs read a table of 0 to 1600.
        (
            "SELECT (SELECT count(*) FROM generate_series(1, u.id * 1000) s) FROM users u",
            "not from 0 to 1600",
        ),
        ("SELECT string_agg(name, name) FROM users", "text in quotes"),
        ("VALUES (1), (2)", "VALUES as a query of its own"),
        ("SELECT 'a' ~ '('", "invalid regular expression"),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(expected), "{sql}: {found}");
    }
}

#[test]
fn select_without_columns_returns_empty_rows() {
    let db = users();
    let result = run(&db, "SELECT").unwrap();
    assert!(result.columns.is_empty());
    assert_eq!(result.rows, vec![Vec::<Value>::new()]);
    let result = run(&db, "SELECT FROM users").unwrap();
    assert!(result.columns.is_empty());
    assert_eq!(result.rows.len(), 4);
    assert!(result.rows.iter().all(Vec::is_empty));
}

#[test]
fn options_that_the_parser_forgets_are_refused() {
    let db = users();
    for sql in [
        "CREATE TABLE t (a INT PRIMARY KEY DESC)",
        "CREATE TABLE t (a INT ASC PRIMARY KEY)",
        "CREATE TABLE t (a INT IDENTITY PRIMARY KEY)",
        "CREATE TABLE t (a INT SRID 4326 PRIMARY KEY)",
        "ALTER TABLE users ADD b INT IDENTITY",
        "ALTER TABLE users ADD COLUMN b INT DESC",
        "ALTER TABLE users ADD IF NOT EXISTS CONSTRAINT c CHECK (id > 0)",
    ] {
        let error = error(&db, sql);
        let is_rejected = ["not supported", "invalid SQL"]
            .iter()
            .any(|start| error.starts_with(start));
        assert!(is_rejected, "{sql}: {error}");
    }
    // The same words as names, and IDENTITY where PostgreSQL has it.
    run(
        &db,
        "CREATE TABLE t (identity INT PRIMARY KEY, srid INT, \"desc\" INT)",
    )
    .unwrap();
    run(
        &db,
        "ALTER TABLE t ADD COLUMN asc_order INT, RENAME COLUMN srid TO identity2",
    )
    .unwrap();
    run(
        &db,
        "CREATE TABLE u (id INT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, b INT)",
    )
    .unwrap();
    run(&db, "INSERT INTO u (b) VALUES (5), (6)").unwrap();
    assert_eq!(rows(&db, "SELECT id, b FROM u ORDER BY id"), "1|5, 2|6");
}

#[test]
fn question_marks_in_operators_are_parameters() {
    let db = users();
    let text = |value: &str| Value::Text(value.into());
    for (sql, expected) in [
        ("SELECT ?||'b'", "ab"),
        ("SELECT 'b'||?", "ba"),
        ("SELECT ?1||?1", "aa"),
    ] {
        let result = run_with(&db, sql, &[text("a")]).unwrap();
        assert_eq!(result.rows, vec![vec![text(expected)]], "{sql}");
    }
    for (sql, expected) in [("SELECT -?", -4), ("SELECT ?-1", 3), ("SELECT 10-?", 6)] {
        let result = run_with(&db, sql, &[Value::Integer(4)]).unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(expected)]], "{sql}");
    }
}

#[test]
fn escapes_in_e_strings_are_read() {
    let db = users();
    assert_eq!(
        rows(&db, r"SELECT length(E'a\nb'), strpos(E'a\nb', 'b')"),
        "3|3"
    );
    assert_eq!(
        rows(&db, r"SELECT E'\x41' = 'A', E'\\' = '\', length(E'\t')"),
        "true|true|1"
    );
    assert_eq!(rows(&db, r"SELECT e'it\'s'"), "it's");
}

#[test]
fn array_types_can_be_written_both_ways() {
    let db = users();
    assert_eq!(
        rows(
            &db,
            "SELECT ('{4,5}'::int[])[2], (CAST('{4,5}' AS INT ARRAY))[1]"
        ),
        "5|4"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT 2 = ANY ('{1,2}'::int[]), 3 = ANY (CAST('{1,2}' AS INT ARRAY))"
        ),
        "true|false"
    );
}

#[test]
fn a_mistake_in_the_syntax_is_said_in_our_words() {
    let db = users();
    for (sql, expected) in [
        (
            "SELEC 1",
            "invalid SQL: expected an SQL statement, not SELEC, at line 1, column 1. Did you mean \
             SELECT?",
        ),
        (
            "SELECT *\n  FORM Users",
            "invalid SQL: expected end of statement, not FORM, at line 2, column 3. Did you mean \
             FROM?",
        ),
        (
            "SELECT 1 +",
            "invalid SQL: expected an expression, not the end of the statement",
        ),
        (
            "INSERT INTO users VALUES (1, 'a'",
            "invalid SQL: expected ), not the end of the statement",
        ),
        (
            "SELECT 'abc",
            "invalid SQL: the text that starts here has no closing quote, at line 1, column 8",
        ),
    ] {
        assert_eq!(error(&db, sql), expected, "{sql}");
    }
}
