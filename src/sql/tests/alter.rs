//! ALTER TABLE, besides ADD.

use super::*;
use std::time::SystemTime;

use crate::relational::{Timestamp, check_integrity};

/// Fails if an index does not have exactly the rows of its table.
fn assert_intact(db: &Db) {
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(wait(check_integrity(&snapshot)).unwrap(), [""; 0]);
}

fn with(statements: &[&str]) -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in statements {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

#[test]
fn a_dropped_column_is_gone_from_every_row() {
    let db = users();
    run(&db, "CREATE INDEX by_age ON users (age)").unwrap();
    run(
        &db,
        "CREATE INDEX by_name ON users (lower(name)) WHERE score > 1",
    )
    .unwrap();
    run(&db, "ALTER TABLE users DROP COLUMN age").unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM users ORDER BY id"),
        "1|ann|2.5, 2|bob|NULL, 3|cat|10.0, 4|dan|1.5"
    );
    // Its index went with it, and the other one still works.
    assert!(error(&db, "DROP INDEX by_age").contains("not found"));
    assert_eq!(
        rows(
            &db,
            "SELECT id FROM users WHERE lower(name) = 'cat' AND score > 1"
        ),
        "3"
    );
    run(&db, "INSERT INTO users VALUES (5, 'eve', 3)").unwrap();
    assert_eq!(
        rows(&db, "SELECT name, score FROM users WHERE id = 5"),
        "eve|3.0"
    );
    assert_intact(&db);

    run(&db, "ALTER TABLE users DROP COLUMN IF EXISTS age").unwrap();
    assert!(error(&db, "ALTER TABLE users DROP COLUMN age").contains("not found"));
    assert!(error(&db, "ALTER TABLE users DROP COLUMN id").contains("primary key"));
}

#[test]
fn a_dropped_column_takes_its_checks_and_foreign_keys() {
    let db = with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, code TEXT UNIQUE, name TEXT)",
        "CREATE TABLE people (
             id INT PRIMARY KEY, team INT REFERENCES teams, team_code TEXT REFERENCES teams (code),
             age INT CHECK (age > 0), CHECK (age < 200 AND id > 0)
         )",
        "INSERT INTO teams VALUES (1, 'a', 'one')",
        "INSERT INTO people VALUES (1, 1, 'a', 20)",
    ]);
    // Another table needs it.
    let found = error(&db, "ALTER TABLE teams DROP COLUMN code");
    assert!(found.contains("people_team_code_fkey"), "{found}");
    run(&db, "ALTER TABLE teams DROP COLUMN code CASCADE").unwrap();
    run(&db, "INSERT INTO people VALUES (2, 1, 'no such code', 30)").unwrap();

    run(&db, "ALTER TABLE people DROP COLUMN age").unwrap();
    run(&db, "INSERT INTO people VALUES (3, 1, 'x')").unwrap();
    run(&db, "ALTER TABLE people DROP COLUMN team").unwrap();
    run(&db, "INSERT INTO people VALUES (4, 'y')").unwrap();
    // The foreign keys were the last ones, so this one can be dropped now.
    run(&db, "DROP TABLE teams").unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM people ORDER BY id"),
        "1|a, 2|no such code, 3|x, 4|y"
    );
    assert_intact(&db);
}

#[test]
fn a_column_to_the_same_table_shifts_with_the_others() {
    let db = with(&[
        "CREATE TABLE nodes (a INT, id INT PRIMARY KEY, parent INT REFERENCES nodes)",
        "INSERT INTO nodes VALUES (0, 1, NULL), (0, 2, 1)",
        "ALTER TABLE nodes DROP COLUMN a",
    ]);
    let found = error(&db, "INSERT INTO nodes VALUES (3, 9)");
    assert!(found.contains("nodes_parent_fkey"), "{found}");
    run(&db, "DELETE FROM nodes WHERE id = 2").unwrap();
    run(&db, "ALTER TABLE nodes DROP COLUMN parent").unwrap();
    run(&db, "DROP TABLE nodes").unwrap();
}

#[test]
fn a_renamed_column_is_renamed_in_checks_and_indexes() {
    let db = with(&[
        "CREATE TABLE items (id INT PRIMARY KEY, price INT CHECK (price >= 0), name TEXT)",
        "CREATE INDEX cheap ON items (lower(name)) WHERE price < 10",
        "INSERT INTO items VALUES (1, 5, 'Pen'), (2, 50, 'Bag')",
        "ALTER TABLE items RENAME COLUMN price TO cost",
        "ALTER TABLE items RENAME name TO \"Title\"",
    ]);
    assert_eq!(
        rows(&db, "SELECT id, cost FROM items WHERE cost < 10"),
        "1|5"
    );
    assert!(error(&db, "INSERT INTO items VALUES (3, -1, 'x')").contains("check"));
    run(&db, "INSERT INTO items VALUES (3, 1, 'Cup')").unwrap();
    assert_eq!(
        rows(
            &db,
            "SELECT id FROM items WHERE lower(\"Title\") = 'cup' AND cost < 10"
        ),
        "3"
    );
    assert!(error(&db, "SELECT price FROM items").contains("price"));
    let found = error(&db, "ALTER TABLE items RENAME COLUMN cost TO id");
    assert!(found.contains("already exists"), "{found}");
    assert_intact(&db);
}

#[test]
fn a_renamed_table_keeps_its_rows_and_foreign_keys() {
    let db = with(&[
        "CREATE TABLE teams (id SERIAL PRIMARY KEY, name TEXT)",
        "CREATE TABLE people (id INT PRIMARY KEY, team INT REFERENCES teams ON DELETE CASCADE)",
        "INSERT INTO teams (name) VALUES ('a'), ('b')",
        "INSERT INTO people VALUES (1, 1), (2, 2)",
        "ALTER TABLE teams RENAME TO groups",
    ]);
    assert!(error(&db, "SELECT * FROM teams").contains("not found"));
    run(&db, "INSERT INTO groups (name) VALUES ('c')").unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM groups ORDER BY id"),
        "1|a, 2|b, 3|c"
    );
    run(&db, "DELETE FROM groups WHERE id = 1").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM people"), "2");
    assert!(error(&db, "INSERT INTO people VALUES (3, 9)").contains("people_team_fkey"));

    run(&db, "ALTER TABLE people RENAME TO members").unwrap();
    let found = error(&db, "DROP TABLE groups");
    assert!(found.contains("people_team_fkey"), "{found}");
    run(&db, "DROP TABLE members").unwrap();
    run(&db, "DROP TABLE groups").unwrap();

    let db = users();
    run(&db, "CREATE TABLE other (id INT PRIMARY KEY)").unwrap();
    assert!(error(&db, "ALTER TABLE users RENAME TO other").contains("already exists"));
    run(&db, "ALTER TABLE IF EXISTS nothing RENAME TO more").unwrap();
}

#[test]
fn not_null_and_defaults_change() {
    let db = users();
    let found = error(&db, "ALTER TABLE users ALTER COLUMN age SET NOT NULL");
    assert!(found.contains("age"), "{found}");
    run(&db, "UPDATE users SET age = 0 WHERE age IS NULL").unwrap();
    run(&db, "ALTER TABLE users ALTER COLUMN age SET NOT NULL").unwrap();
    assert!(error(&db, "INSERT INTO users (id, name) VALUES (9, 'x')").contains("age"));
    run(&db, "ALTER TABLE users ALTER age SET DEFAULT 18").unwrap();
    run(&db, "INSERT INTO users (id, name) VALUES (9, 'x')").unwrap();
    assert_eq!(
        rows(&db, "SELECT age, score FROM users WHERE id = 9"),
        "18|1.5"
    );

    run(
        &db,
        "ALTER TABLE users ALTER COLUMN age DROP NOT NULL, ALTER COLUMN age DROP DEFAULT",
    )
    .unwrap();
    run(&db, "ALTER TABLE users ALTER COLUMN score SET DEFAULT 7").unwrap();
    run(&db, "INSERT INTO users (id, name) VALUES (10, 'y')").unwrap();
    assert_eq!(
        rows(&db, "SELECT age, score FROM users WHERE id = 10"),
        "NULL|7.0"
    );
    assert!(error(&db, "ALTER TABLE users ALTER COLUMN id DROP NOT NULL").contains("primary"));
    assert!(error(&db, "ALTER TABLE users ALTER COLUMN age SET DEFAULT 'x'").contains("type"));

    let db = with(&[
        "CREATE TABLE t (id SERIAL PRIMARY KEY, at TIMESTAMP)",
        "ALTER TABLE t ALTER COLUMN at SET DEFAULT now()",
        "INSERT INTO t (at) VALUES (DEFAULT)",
        "ALTER TABLE t ALTER COLUMN id DROP DEFAULT",
    ]);
    assert_eq!(rows(&db, "SELECT id, at IS NOT NULL FROM t"), "1|true");
    let found = error(&db, "INSERT INTO t (at) VALUES (now())");
    assert!(found.contains("id"), "{found}");
}

#[test]
fn a_column_gets_another_type() {
    let db = with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, n TEXT, code VARCHAR(10) UNIQUE, price INT DEFAULT 2)",
        "CREATE INDEX by_n ON t (n)",
        "INSERT INTO t VALUES (1, '10', 'abc', 5), (2, '9', 'de', NULL), (3, NULL, NULL, 7)",
        "ALTER TABLE t ALTER COLUMN n TYPE INT USING n::int",
        "ALTER TABLE t ALTER COLUMN price SET DATA TYPE DECIMAL(10, 2)",
    ]);
    // Numbers now, also in the index. NULL is the smallest value.
    assert_eq!(rows(&db, "SELECT id FROM t ORDER BY n"), "3, 2, 1");
    assert_eq!(rows(&db, "SELECT id FROM t WHERE n = 9"), "2");
    assert_eq!(
        rows(&db, "SELECT price FROM t ORDER BY id"),
        "5.00, NULL, 7.00"
    );
    run(&db, "INSERT INTO t (id) VALUES (4)").unwrap();
    assert_eq!(rows(&db, "SELECT price FROM t WHERE id = 4"), "2.00");
    assert_intact(&db);

    let found = error(&db, "ALTER TABLE t ALTER COLUMN code TYPE VARCHAR(2)");
    assert!(found.contains("code"), "{found}");
    run(&db, "ALTER TABLE t ALTER COLUMN code TYPE VARCHAR(3)").unwrap();
    assert!(error(&db, "INSERT INTO t VALUES (5, 1, 'abc', 1)").contains("t_code_key"));
    run(&db, "ALTER TABLE t ALTER COLUMN id TYPE TEXT").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM t WHERE id = '3'"), "3");
    run(
        &db,
        "ALTER TABLE t ALTER COLUMN id TYPE BIGINT USING id::bigint",
    )
    .unwrap();
    assert_eq!(rows(&db, "SELECT id FROM t WHERE id = 3"), "3");
    assert_intact(&db);
}

#[test]
fn another_type_keeps_checks_and_foreign_keys_of_integers() {
    let db = with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY)",
        "CREATE TABLE people (id INT PRIMARY KEY, team INT REFERENCES teams, age INT CHECK (age > 0))",
        "INSERT INTO teams VALUES (1)",
        "INSERT INTO people VALUES (1, 1, 30)",
        "ALTER TABLE teams ALTER COLUMN id TYPE BIGINT",
        "ALTER TABLE people ALTER COLUMN team TYPE BIGINT",
    ]);
    assert!(error(&db, "INSERT INTO people VALUES (2, 9, 1)").contains("people_team_fkey"));
    let found = error(&db, "ALTER TABLE people ALTER COLUMN team TYPE TEXT");
    assert!(found.contains("foreign key"), "{found}");
    let found = error(
        &db,
        "ALTER TABLE people ALTER COLUMN age TYPE INT USING age - 30",
    );
    assert!(found.contains("people_age_check"), "{found}");
    assert_eq!(rows(&db, "SELECT age FROM people"), "30");
}

#[test]
fn constraints_are_dropped_and_renamed() {
    let db = with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, code TEXT CONSTRAINT one_code UNIQUE)",
        "CREATE TABLE people (id INT PRIMARY KEY, team TEXT REFERENCES teams (code),
             age INT CONSTRAINT adult CHECK (age >= 18))",
        "INSERT INTO teams VALUES (1, 'a')",
    ]);
    let found = error(&db, "ALTER TABLE teams DROP CONSTRAINT one_code");
    assert!(found.contains("people_team_fkey"), "{found}");
    run(&db, "ALTER TABLE people RENAME CONSTRAINT adult TO grown").unwrap();
    assert!(error(&db, "INSERT INTO people VALUES (1, 'a', 3)").contains("grown"));
    run(&db, "ALTER TABLE people DROP CONSTRAINT grown").unwrap();
    run(&db, "INSERT INTO people VALUES (1, 'a', 3)").unwrap();

    run(&db, "ALTER TABLE people DROP CONSTRAINT people_team_fkey").unwrap();
    run(&db, "INSERT INTO people VALUES (2, 'zzz', 3)").unwrap();
    run(
        &db,
        "ALTER TABLE teams RENAME CONSTRAINT one_code TO the_code",
    )
    .unwrap();
    run(&db, "ALTER TABLE teams DROP CONSTRAINT the_code").unwrap();
    run(&db, "INSERT INTO teams VALUES (2, 'a')").unwrap();
    // No foreign key is left, so nothing needs the other table.
    run(&db, "DROP TABLE teams").unwrap();

    assert!(error(&db, "ALTER TABLE people DROP CONSTRAINT nothing").contains("not found"));
    run(&db, "ALTER TABLE people DROP CONSTRAINT IF EXISTS nothing").unwrap();
    assert!(error(&db, "ALTER TABLE people DROP CONSTRAINT people_pkey").contains("primary key"));
    assert_intact(&db);
}

#[test]
fn a_view_that_would_break_stops_the_change() {
    let db = users();
    run(
        &db,
        "CREATE VIEW adults AS SELECT name FROM users WHERE age >= 18",
    )
    .unwrap();
    let found = error(&db, "ALTER TABLE users RENAME COLUMN age TO years");
    assert!(found.contains("adults"), "{found}");
    assert!(error(&db, "ALTER TABLE users DROP COLUMN name").contains("adults"));
    assert!(error(&db, "ALTER TABLE users RENAME TO people").contains("adults"));
    // It does not use this one.
    run(&db, "ALTER TABLE users DROP COLUMN score").unwrap();
    assert_eq!(rows(&db, "SELECT * FROM adults ORDER BY name"), "ann, bob");
}

#[test]
fn changes_of_a_failed_statement_are_undone() {
    let db = users();
    let found = error(
        &db,
        "ALTER TABLE users DROP COLUMN age, ALTER COLUMN name TYPE INT",
    );
    assert!(!found.is_empty());
    assert_eq!(rows(&db, "SELECT age FROM users WHERE id = 1"), "30");
}

/// What Django and Prisma send when they create and change tables.
#[test]
fn what_frameworks_send_is_accepted() {
    let db = with(&[
        "CREATE SCHEMA IF NOT EXISTS \"public\"",
        "CREATE TABLE teams (id INT PRIMARY KEY, name VARCHAR(80))",
        "CREATE TABLE people (id INT PRIMARY KEY, team INT)",
        "ALTER TABLE people ADD CONSTRAINT people_team_fk FOREIGN KEY (team) REFERENCES teams (id) \
         DEFERRABLE INITIALLY DEFERRED",
        "CREATE INDEX teams_name_like ON teams (name varchar_pattern_ops)",
        "INSERT INTO teams VALUES (1, 'abc')",
    ]);
    // Checked at the end of the statement, and not only at COMMIT.
    assert!(error(&db, "INSERT INTO people VALUES (1, 9)").contains("people_team_fk"));
    assert_eq!(rows(&db, "SELECT id FROM teams WHERE name LIKE 'ab%'"), "1");
    assert!(error(&db, "CREATE SCHEMA other").contains("not supported"));
    let found = error(&db, "CREATE INDEX x ON teams (name int4_ops)");
    assert!(found.contains("not supported"), "{found}");

    assert_eq!(
        rows(
            &db,
            "SELECT current_setting('server_version_num')::integer > 170000"
        ),
        "true"
    );
    assert_eq!(rows(&db, "SELECT current_setting('nothing', true)"), "NULL");
    assert!(error(&db, "SELECT current_setting('nothing')").contains("nothing"));

    let parameter = [Value::Text("{public,other}".into())];
    let found = run_with(
        &db,
        "SELECT nspname FROM pg_namespace WHERE nspname = ANY ($1)",
        &parameter,
    );
    assert_eq!(found.unwrap().rows, [[Value::Text("public".into())]]);
}

/// A table with 600 rows, enough for an index to be read.
fn many() -> Db {
    let db = with(&["CREATE TABLE t (id INT PRIMARY KEY, n INT)"]);
    let values: Vec<_> = (1..=600).map(|id| format!("({id}, {id})")).collect();
    run(&db, &format!("INSERT INTO t VALUES {}", values.join(", "))).unwrap();
    db
}

#[test]
fn a_new_column_gives_the_rows_that_are_there_the_time_of_the_statement() {
    let db = many();
    let before = Timestamp::from(SystemTime::now());
    let sql = "ALTER TABLE t ADD made TIMESTAMPTZ NOT NULL DEFAULT now(), \
               ADD day DATE DEFAULT CURRENT_DATE, ADD short TIMESTAMP(0) DEFAULT now()";
    run(&db, sql).unwrap();
    let after = Timestamp::from(SystemTime::now());

    // One time for all of them, which is that of the statement, and the same at every read.
    let sql = "SELECT COUNT(*), COUNT(DISTINCT made), COUNT(day), MIN(made) FROM t";
    let result = run(&db, sql).unwrap();
    let Value::Instant(made) = result.rows[0][3] else {
        panic!("{:?}", result.rows[0]);
    };
    assert!(before <= made && made <= after, "{made:?}");
    assert_eq!(result.rows[0][..3], [600, 1, 600].map(Value::Integer));
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(run(&db, sql).unwrap().rows, result.rows);
    let whole = "SELECT COUNT(*) FROM t WHERE short = date_trunc('second', short)";
    assert_eq!(rows(&db, whole), "600");

    // A new row gets its own time, and an index has both.
    run(&db, "INSERT INTO t (id) VALUES (601)").unwrap();
    run(&db, "CREATE INDEX by_made ON t (made)").unwrap();
    let later = "SELECT id FROM t WHERE made > (SELECT MIN(made) FROM t)";
    assert_eq!(rows(&db, later), "601");
    assert_intact(&db);

    // Another default is only for new rows.
    run(
        &db,
        "ALTER TABLE t ALTER made SET DEFAULT '2000-01-01 00:00:00+00'",
    )
    .unwrap();
    run(&db, "ALTER TABLE t ALTER day DROP DEFAULT").unwrap();
    run(&db, "INSERT INTO t (id) VALUES (602)").unwrap();
    let first = run(&db, "SELECT made FROM t WHERE id = 1").unwrap();
    assert_eq!(first.rows[0][0], Value::Instant(made));
    let counts = "SELECT COUNT(day), COUNT(DISTINCT made) FROM t";
    assert_eq!(rows(&db, counts), "601|3");
    assert_intact(&db);
}

#[test]
fn a_new_default_does_not_change_the_rows_from_before_the_column() {
    let db = many();
    run(
        &db,
        "ALTER TABLE t ADD x INT DEFAULT 5, ADD d DECIMAL(6,2) DEFAULT 1.5",
    )
    .unwrap();
    run(&db, "CREATE INDEX by_x ON t (x)").unwrap();
    run(&db, "ALTER TABLE t ALTER x SET DEFAULT 7").unwrap();
    run(&db, "ALTER TABLE t ALTER d DROP DEFAULT").unwrap();
    run(&db, "INSERT INTO t (id) VALUES (601)").unwrap();
    let sql = "SELECT x, d, COUNT(*) FROM t GROUP BY x, d ORDER BY x";
    assert_eq!(rows(&db, sql), "5|1.50|600, 7|NULL|1");
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t WHERE x = 5"), "600");
    assert_eq!(rows(&db, "SELECT id FROM t WHERE x = 7"), "601");
    assert_intact(&db);
    // Also after the rows are written again, and after another type.
    run(&db, "UPDATE t SET n = n + 1 WHERE id <= 300").unwrap();
    run(&db, "ALTER TABLE t ALTER x TYPE BIGINT").unwrap();
    assert_eq!(rows(&db, sql), "5|1.50|600, 7|NULL|1");
    assert_intact(&db);
}

#[test]
fn a_new_column_with_a_random_uuid_gives_each_row_its_own() {
    for create in [
        "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
        "CREATE TABLE t (id INT, n INT)",
    ] {
        let db = with(&[create, "CREATE INDEX by_n ON t (n)"]);
        let values: Vec<_> = (1..=600).map(|id| format!("({id}, {id})")).collect();
        run(&db, &format!("INSERT INTO t VALUES {}", values.join(", "))).unwrap();
        let sql = "ALTER TABLE t ADD code UUID NOT NULL DEFAULT gen_random_uuid(), ADD x INT";
        run(&db, sql).unwrap();
        run(&db, "CREATE UNIQUE INDEX by_code ON t (code)").unwrap();
        run(&db, "INSERT INTO t (id, n) VALUES (601, 601)").unwrap();
        let sql = "SELECT COUNT(*), COUNT(DISTINCT code), COUNT(x), SUM(n) FROM t";
        assert_eq!(rows(&db, sql), "601|601|0|180901", "{create}");
        assert_eq!(rows(&db, "SELECT id FROM t WHERE n = 77"), "77");
        // The same at every read.
        let one = "SELECT code FROM t WHERE id = 5";
        assert_eq!(rows(&db, one), rows(&db, one));
        assert_intact(&db);
    }
}

#[test]
fn a_time_series_with_rows_gets_the_time_and_no_random_uuid() {
    let db = with(&[
        "CREATE TIMESERIES TABLE readings (device BIGINT, time TIMESTAMPTZ, temp REAL, \
         SERIES (device, time))",
        "INSERT INTO readings VALUES (1, '2026-01-01 00:00:00+00', 1.5), \
         (1, '2026-01-01 00:01:00+00', 2.5), (2, '2026-01-01 00:00:00+00', 3.5)",
    ]);
    run(
        &db,
        "ALTER TABLE readings ADD seen TIMESTAMPTZ DEFAULT now()",
    )
    .unwrap();
    let sql = "SELECT COUNT(*), COUNT(DISTINCT seen), COUNT(seen) FROM readings";
    assert_eq!(rows(&db, sql), "3|1|3");
    let sql = "ALTER TABLE readings ADD code UUID DEFAULT gen_random_uuid()";
    assert!(
        error(&db, sql).contains("not supported"),
        "{}",
        error(&db, sql)
    );
}
