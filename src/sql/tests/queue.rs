//! Tables that are queues: `CREATE QUEUE TABLE` and `TAKE`.

use std::{
    collections::HashSet,
    future::poll_fn,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use super::*;
use crate::test_util::block_on;

const JOBS: &str = "CREATE QUEUE TABLE jobs (kind TEXT, body TEXT)";

fn jobs() -> Db {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            JOBS,
            "INSERT INTO jobs VALUES ('email', 'a')",
            "INSERT INTO jobs (kind, body) VALUES ('email', 'b')",
            "INSERT INTO jobs (body) VALUES ('c')",
        ],
    );
    db
}

fn all(db: &Db, statements: &[&str]) {
    for sql in statements {
        run(db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

/// Returns the values of one column of a result, as texts.
fn column(result: &QueryResult, name: &str) -> Vec<String> {
    let position = result.columns.iter().position(|each| each == name);
    let position = position.unwrap_or_else(|| panic!("no column {name}: {:?}", result.columns));
    result.rows.iter().map(|row| show(&row[position])).collect()
}

/// Takes messages, and returns their bodies and their receipts.
fn take(db: &Db, sql: &str) -> (Vec<String>, Vec<String>) {
    let result = run(db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (column(&result, "body"), column(&result, "receipt"))
}

/// Makes every message that is held now one that can be taken, as if its lease were over.
fn end_leases(db: &Db) {
    let sql = "UPDATE jobs SET visible_at = now() - interval '1 second'
               WHERE visible_at < '9000-01-01'";
    run(db, sql).unwrap();
}

#[test]
fn a_queue_is_a_table_with_columns_of_its_own() {
    let db = jobs();
    assert_eq!(
        rows(&db, "SELECT id, attempts, kind, body FROM jobs ORDER BY id"),
        "1|0|email|a, 2|0|email|b, 3|0|NULL|c"
    );
    let result = run(&db, "SELECT * FROM jobs").unwrap();
    assert_eq!(
        result.columns,
        ["id", "visible_at", "attempts", "kind", "body"]
    );
    assert_eq!(
        rows(&db, "SELECT count(*) FROM jobs WHERE visible_at <= now()"),
        "3"
    );
    // The receipt is the key of a message as a text, and no column.
    let result = run(&db, "SELECT id, visible_at, receipt FROM jobs WHERE id = 2").unwrap();
    let Value::Instant(time) = &result.rows[0][1] else {
        panic!("{result:?}");
    };
    assert_eq!(column(&result, "receipt"), [format!("2:{}", time.micros())]);
    assert_eq!(
        rows(&db, "SELECT j.receipt = receipt FROM jobs j"),
        "true, true, true"
    );
    check_integrity(&db);
}

#[test]
fn take_returns_the_messages_that_wait_longest() {
    let db = jobs();
    let result = run(&db, "TAKE 2 FROM jobs").unwrap();
    assert_eq!(
        result.columns,
        ["id", "visible_at", "attempts", "kind", "body", "receipt"]
    );
    assert_eq!(result.changes, 2);
    assert_eq!(column(&result, "body"), ["a", "b"]);
    assert_eq!(column(&result, "attempts"), ["1", "1"]);
    // They are held now, and all of them are still there.
    assert_eq!(take(&db, "TAKE 5 FROM jobs").0, ["c"]);
    assert!(take(&db, "TAKE FROM jobs").0.is_empty());
    assert_eq!(
        rows(
            &db,
            "SELECT body, attempts, visible_at > now() FROM jobs ORDER BY id"
        ),
        "a|1|true, b|1|true, c|1|true"
    );
    // Without a number it is one.
    end_leases(&db);
    assert_eq!(take(&db, "TAKE FROM jobs").0, ["a"]);
    assert_eq!(take(&db, "TAKE 0 FROM jobs").0, [""; 0]);
    check_integrity(&db);
}

#[test]
fn a_message_that_is_not_deleted_comes_back() {
    let db = jobs();
    let (bodies, first) = take(&db, "TAKE 1 FROM jobs FOR 1 SECOND");
    assert_eq!(bodies, ["a"]);
    assert_eq!(take(&db, "TAKE 3 FROM jobs FOR 10 MINUTES").0, ["b", "c"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let result = run(&db, "TAKE 3 FROM jobs").unwrap();
    assert_eq!(column(&result, "body"), ["a"]);
    assert_eq!(column(&result, "attempts"), ["2"]);
    // The receipt of the first time finds nothing anymore, so who is too late deletes nothing.
    let delete = format!("DELETE FROM jobs WHERE receipt = '{}'", first[0]);
    assert_eq!(change(&db, &delete), 0);
    let delete = "DELETE FROM jobs WHERE receipt = $1";
    let receipt = Value::Text(column(&result, "receipt").remove(0));
    assert_eq!(run_with(&db, delete, &[receipt]).unwrap().changes, 1);
    assert_eq!(rows(&db, "SELECT body FROM jobs ORDER BY id"), "b, c");
}

#[test]
fn a_receipt_finds_its_message_by_the_key() {
    let db = Database::new(MemoryStore::new());
    run(&db, JOBS).unwrap();
    let values = (0..2_000).map(|i| format!("('k', '{i}')"));
    let values = values.collect::<Vec<_>>().join(", ");
    run(&db, &format!("INSERT INTO jobs VALUES {values}")).unwrap();
    let (_, receipts) = take(&db, "TAKE 5 FROM jobs");
    let read = |sql: &str| {
        let before = crate::rows_read();
        let result = run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        (result, crate::rows_read() - before)
    };
    let (result, read_rows) = read(&format!(
        "SELECT body FROM jobs WHERE receipt = '{}'",
        receipts[3]
    ));
    assert_eq!(
        (column(&result, "body"), read_rows),
        (vec!["3".to_owned()], 1)
    );
    let list = receipts[..3].join("', '");
    let (result, read_rows) = read(&format!(
        "UPDATE jobs SET visible_at = now() + interval '1 hour'
         WHERE receipt IN ('{list}') RETURNING body, receipt"
    ));
    assert_eq!(column(&result, "body"), ["0", "1", "2"]);
    // Those that were taken together have the same time, and are read for each receipt.
    assert!(read_rows <= 25, "{read_rows}");
    // The receipt changes with the time, so the old one finds nothing.
    assert_ne!(column(&result, "receipt")[0], receipts[0]);
    for wrong in [
        "",
        "x",
        "1",
        "1:",
        ":1",
        "1:x",
        "01:5",
        "1:2:3",
        "99999999999999999999:1",
    ] {
        let sql = format!("DELETE FROM jobs WHERE receipt = '{wrong}'");
        assert_eq!(read(&sql), (QueryResult::default(), 0), "{wrong}");
    }
    assert_eq!(read("DELETE FROM jobs WHERE receipt = NULL").1, 0);
    let (result, read_rows) = read(&format!(
        "DELETE FROM jobs WHERE receipt = '{}' OR receipt = '{}'",
        receipts[3], receipts[4]
    ));
    assert_eq!(result.changes, 2);
    assert!(read_rows <= 25, "{read_rows}");
    assert_eq!(rows(&db, "SELECT count(*) FROM jobs"), "1998");
    check_integrity(&db);
}

#[test]
fn a_message_can_wait_before_it_is_taken() {
    let db = jobs();
    all(
        &db,
        &[
            "INSERT INTO jobs (body, visible_at) VALUES ('later', now() + interval '1 hour')",
            "INSERT INTO jobs (body, visible_at) VALUES ('first', now() - interval '1 hour')",
        ],
    );
    assert_eq!(take(&db, "TAKE 10 FROM jobs").0, ["first", "a", "b", "c"]);
    // Whoever needs more time moves its message, and gets the new receipt.
    let (_, receipts) = take(&db, "TAKE 0 FROM jobs");
    assert!(receipts.is_empty());
    let sql = "UPDATE jobs SET visible_at = now() WHERE body = 'later' RETURNING receipt";
    let receipt = column(&run(&db, sql).unwrap(), "receipt").remove(0);
    let (bodies, receipts) = take(&db, "TAKE 10 FROM jobs");
    assert_eq!(bodies, ["later"]);
    assert_ne!(receipts[0], receipt);
}

#[test]
fn a_message_that_was_taken_too_often_is_dead() {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            "CREATE QUEUE TABLE jobs (body TEXT) LEASE 5 MINUTES RETRY 2",
            "INSERT INTO jobs VALUES ('bad'), ('good')",
        ],
    );
    for attempt in 1..=2 {
        let result = run(&db, "TAKE 1 FROM jobs").unwrap();
        assert_eq!(column(&result, "body"), ["bad"]);
        assert_eq!(column(&result, "attempts"), [attempt.to_string()]);
        end_leases(&db);
    }
    // The third one moves it out of the way, and returns the next.
    assert_eq!(take(&db, "TAKE 1 FROM jobs").0, ["good"]);
    assert_eq!(
        rows(
            &db,
            "SELECT body, attempts, visible_at FROM jobs WHERE attempts >= 2"
        ),
        "bad|2|9999-12-31 23:59:59.999999+00"
    );
    end_leases(&db);
    assert_eq!(take(&db, "TAKE 5 FROM jobs").0, ["good"]);
    // It stays until someone deletes it, or lets it be tried again.
    let again = "UPDATE jobs SET attempts = 0, visible_at = now() WHERE body = 'bad'";
    assert_eq!(change(&db, again), 1);
    assert_eq!(take(&db, "TAKE 5 FROM jobs").0, ["bad"]);
    // Without a limit, and with a limit that is raised, it is taken again.
    end_leases(&db);
    all(
        &db,
        &[
            "UPDATE jobs SET attempts = 2 WHERE body = 'bad'",
            "ALTER TABLE jobs RETRY 3",
        ],
    );
    assert_eq!(take(&db, "TAKE 1 FROM jobs").0, ["bad"]);
    end_leases(&db);
    assert_eq!(take(&db, "TAKE 1 FROM jobs").0, ["good"]);
    all(
        &db,
        &[
            "ALTER TABLE jobs RETRY FOREVER",
            "UPDATE jobs SET visible_at = now() WHERE body = 'bad'",
        ],
    );
    let result = run(&db, "TAKE 1 FROM jobs").unwrap();
    assert_eq!(column(&result, "attempts"), ["4"]);
    check_integrity(&db);
}

#[test]
fn the_lease_is_as_the_table_or_the_statement_says() {
    let db = Database::new(MemoryStore::new());
    all(
        &db,
        &[
            "CREATE QUEUE TABLE jobs (body TEXT) RETRY 9 LEASE 2 HOURS",
            "INSERT INTO jobs VALUES ('a'), ('b'), ('c'), ('d')",
        ],
    );
    let held = |sql: &str, least: &str, most: &str| {
        let taken = take(&db, sql);
        assert_eq!(taken.0.len(), 1, "{sql}");
        let sql = format!(
            "SELECT count(*) FROM jobs WHERE receipt = '{}'
             AND visible_at > now() + interval '{least}'
             AND visible_at <= now() + interval '{most}'",
            taken.1[0]
        );
        assert_eq!(rows(&db, &sql), "1", "{sql}");
    };
    held("TAKE FROM jobs", "119 minutes", "2 hours");
    held("TAKE 1 FROM jobs FOR 10 SECONDS", "9 seconds", "10 seconds");
    run(&db, "ALTER TABLE jobs LEASE 3 DAYS").unwrap();
    held("TAKE 1 FROM jobs", "71 hours", "72 hours");
    // A normal table has neither, and one that is no queue gives nothing.
    run(&db, "CREATE TABLE t (a INT)").unwrap();
    for sql in ["ALTER TABLE t LEASE 1 MINUTE", "ALTER TABLE t RETRY 2"] {
        assert!(error(&db, sql).contains("t is no queue"), "{sql}");
    }
    assert!(error(&db, "TAKE 1 FROM t").contains("t is no queue"));
    assert!(error(&db, "TAKE 1 FROM missing").contains("missing"));
}

#[test]
fn what_a_queue_does_not_do_says_so() {
    let db = jobs();
    run(&db, "CREATE TABLE users (id INT PRIMARY KEY)").unwrap();
    let cases = [
        (
            "CREATE INDEX ON jobs (kind)",
            "is a queue, which cannot have an index",
        ),
        (
            "CREATE UNIQUE INDEX ON jobs (kind)",
            "is a queue, which cannot have an index",
        ),
        (
            "ALTER TABLE jobs ADD UNIQUE (kind)",
            "is a queue, which cannot have",
        ),
        (
            "ALTER TABLE jobs ADD PRIMARY KEY (kind)",
            "cannot have a primary key",
        ),
        (
            "ALTER TABLE jobs ADD FOREIGN KEY (kind) REFERENCES users (id)",
            "cannot have a foreign key",
        ),
        (
            "CREATE TABLE child (at TIMESTAMPTZ, id BIGINT,
             FOREIGN KEY (at, id) REFERENCES jobs (visible_at, id))",
            "cannot be the parent of a foreign key",
        ),
        ("ALTER TABLE jobs DROP COLUMN kind", "cannot drop a column"),
        (
            "ALTER TABLE jobs DROP COLUMN attempts",
            "cannot drop a column",
        ),
        (
            "ALTER TABLE jobs ALTER COLUMN kind TYPE INT",
            "cannot change the type",
        ),
        (
            "ALTER TABLE jobs ALTER COLUMN kind SET NOT NULL",
            "cannot change whether",
        ),
        (
            "ALTER TABLE jobs RENAME COLUMN id TO number",
            "needs its column \"id\"",
        ),
        (
            "ALTER TABLE jobs RENAME COLUMN kind TO receipt",
            "a column \"receipt\" of its own",
        ),
        (
            "ALTER TABLE jobs ADD COLUMN receipt TEXT",
            "a column \"receipt\" of its own",
        ),
        ("ALTER TABLE jobs ADD COLUMN id INT", "id"),
        (
            "ALTER TABLE jobs ALTER COLUMN attempts SET DEFAULT 5",
            "needs its column",
        ),
        (
            "UPDATE jobs SET body = 'x'",
            "only changes its visible_at and its attempts",
        ),
        (
            "UPDATE jobs SET id = 9",
            "only changes its visible_at and its attempts",
        ),
        (
            "INSERT INTO jobs (id, body) VALUES (9, 'x')",
            "the queue gives a message its id",
        ),
        (
            "INSERT INTO jobs (attempts) VALUES (9)",
            "gives a message its attempts",
        ),
        (
            "INSERT INTO jobs (body, visible_at) VALUES ('x', NULL)",
            "visible_at",
        ),
        (
            "INSERT INTO jobs (body) VALUES ('x') ON CONFLICT DO NOTHING",
            "cannot have ON CONFLICT",
        ),
        (
            "CREATE QUEUE TABLE q (id INT)",
            "a column \"id\" of its own",
        ),
        (
            "CREATE QUEUE TABLE q (a INT, Receipt TEXT)",
            "a column \"receipt\" of its own",
        ),
        (
            "CREATE QUEUE TABLE q (a INT PRIMARY KEY)",
            "a queue cannot have a primary key",
        ),
        (
            "CREATE QUEUE TABLE q (a INT UNIQUE)",
            "a queue cannot have anything unique",
        ),
        (
            "CREATE QUEUE TABLE q (a INT REFERENCES users)",
            "a queue cannot have a foreign key",
        ),
        (
            "CREATE QUEUE TABLE q (a INT) LEASE 0 SECONDS",
            "a lease takes",
        ),
        (
            "CREATE QUEUE TABLE q (a INT) LEASE 31 DAYS",
            "a lease takes",
        ),
        ("CREATE QUEUE TABLE q (a INT) LEASE 5", "a lease takes"),
        (
            "CREATE QUEUE TABLE q (a INT) LEASE 5 WEEKS",
            "a lease takes",
        ),
        ("CREATE QUEUE TABLE q (a INT) RETRY 0", "RETRY takes"),
        ("CREATE QUEUE TABLE q (a INT) RETRY", "RETRY takes"),
        (
            "CREATE QUEUE TABLE q (a INT) RETRY 2 RETRY 3",
            "RETRY is there twice",
        ),
        (
            "CREATE QUEUE TABLE q (a INT) LEASE 1 DAY LEASE 2 DAYS",
            "LEASE is there twice",
        ),
        ("CREATE TABLE q (a INT) LEASE 1 DAY", "LEASE"),
        ("TAKE jobs", "TAKE takes a number of messages"),
        ("TAKE 1 FROM jobs FOR 5", "TAKE takes a number of messages"),
        ("TAKE -1 FROM jobs", "TAKE takes a number of messages"),
        ("TAKE 1 FROM jobs WHERE kind = 'email'", "WHERE"),
        ("SELECT receipt FROM users", "receipt"),
    ];
    for (sql, expected) in cases {
        let found = error(&db, sql);
        assert!(found.contains(expected), "{sql}: {found}");
    }
    let function = "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS
                    $$ BEGIN RETURN NEW; END $$";
    run(&db, function).unwrap();
    let trigger = "CREATE TRIGGER t AFTER INSERT ON jobs FOR EACH ROW EXECUTE FUNCTION f()";
    assert!(error(&db, trigger).contains("is a queue, which cannot have a trigger"));
    // What a queue can do like any table.
    all(
        &db,
        &[
            "ALTER TABLE jobs ADD COLUMN priority INT DEFAULT 0",
            "ALTER TABLE jobs RENAME COLUMN kind TO type",
            "ALTER TABLE jobs ALTER COLUMN body SET DEFAULT '-'",
            "ALTER TABLE jobs ADD CHECK (priority >= 0)",
            "INSERT INTO jobs (type) VALUES ('new')",
            "ALTER TABLE jobs RENAME TO work",
        ],
    );
    // A statement that failed has used its number.
    assert_eq!(
        rows(
            &db,
            "SELECT id > 3, attempts, type, body, priority FROM work WHERE id > 3"
        ),
        "true|0|new|-|0"
    );
    let result = run(&db, "TAKE 9 FROM work").unwrap();
    assert_eq!(column(&result, "priority"), ["0"; 4]);
    assert_eq!(result.columns.last().unwrap(), "receipt");
    assert!(error(&db, "INSERT INTO work (priority) VALUES (-1)").contains("check"));
    run(&db, "DROP TABLE work").unwrap();
    run(&db, "CREATE QUEUE TABLE work (a INT)").unwrap();
    run(&db, "INSERT INTO work VALUES (5)").unwrap();
    assert_eq!(rows(&db, "SELECT id, a FROM work"), "1|5");
    check_integrity(&db);
}

#[test]
fn transactions_at_the_same_time_take_other_messages() {
    let db = jobs();
    let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    let body = |result: Result<QueryResult>| column(&result.unwrap(), "body");
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(other.execute("BEGIN", &[])).unwrap();
    assert_eq!(body(wait(one.execute("TAKE 1 FROM jobs", &[]))), ["a"]);
    assert_eq!(body(wait(other.execute("TAKE 1 FROM jobs", &[]))), ["b"]);
    // A new message is no conflict either, though it is at the start of the queue.
    run(
        &db,
        "INSERT INTO jobs (body, visible_at) VALUES ('z', '2000-01-01')",
    )
    .unwrap();
    assert_eq!(body(wait(one.execute("TAKE 1 FROM jobs", &[]))), ["c"]);
    assert_eq!(body(wait(other.execute("TAKE 5 FROM jobs", &[]))), [""; 0]);
    wait(other.execute("COMMIT", &[])).unwrap();
    wait(one.execute("COMMIT", &[])).unwrap();
    assert_eq!(
        rows(&db, "SELECT body, attempts FROM jobs ORDER BY id"),
        "a|1, b|1, c|1, z|0"
    );
    assert!(db.held.is_empty());
    check_integrity(&db);
}

#[test]
fn a_transaction_that_ends_lets_go_of_what_it_took() {
    let db = jobs();
    let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    let body = |result: Result<QueryResult>| column(&result.unwrap(), "body");
    wait(one.execute("BEGIN", &[])).unwrap();
    assert_eq!(body(wait(one.execute("TAKE 2 FROM jobs", &[]))), ["a", "b"]);
    // Taking and deleting in one transaction is one change, and undone together.
    wait(one.execute("DELETE FROM jobs WHERE body = 'a'", &[])).unwrap();
    assert_eq!(body(wait(other.execute("TAKE 5 FROM jobs", &[]))), ["c"]);
    wait(one.execute("ROLLBACK", &[])).unwrap();
    assert!(db.held.is_empty());
    assert_eq!(
        body(wait(other.execute("TAKE 5 FROM jobs", &[]))),
        ["a", "b"]
    );
    // After a savepoint they are not taken, but still held until the end.
    end_leases(&db);
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(one.execute("SAVEPOINT s", &[])).unwrap();
    assert_eq!(body(wait(one.execute("TAKE 1 FROM jobs", &[]))), ["a"]);
    wait(one.execute("ROLLBACK TO s", &[])).unwrap();
    assert_eq!(body(wait(other.execute("TAKE 1 FROM jobs", &[]))), ["b"]);
    wait(one.execute("COMMIT", &[])).unwrap();
    assert_eq!(body(wait(other.execute("TAKE 1 FROM jobs", &[]))), ["a"]);
    assert!(db.held.is_empty());
}

#[test]
fn a_transaction_leaves_what_was_taken_since_it_began() {
    let db = jobs();
    let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    let body = |result: Result<QueryResult>| column(&result.unwrap(), "body");
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(one.execute("SELECT 1", &[])).unwrap();
    // It still sees all three at the start of the queue.
    assert_eq!(body(wait(other.execute("TAKE 1 FROM jobs", &[]))), ["a"]);
    let taken = wait(other.execute("TAKE 1 FROM jobs", &[])).unwrap();
    let delete = format!(
        "DELETE FROM jobs WHERE receipt = '{}'",
        column(&taken, "receipt")[0]
    );
    assert_eq!(wait(other.execute(&delete, &[])).unwrap().changes, 1);
    assert_eq!(body(wait(one.execute("TAKE 5 FROM jobs", &[]))), ["c"]);
    wait(one.execute("COMMIT", &[])).unwrap();
    assert_eq!(
        rows(&db, "SELECT body, attempts FROM jobs ORDER BY id"),
        "a|1, c|1"
    );
}

#[test]
fn a_message_that_two_took_is_a_conflict_for_the_second() {
    // Without the database, nobody says what others hold, so only the commit finds it.
    let store = MemoryStore::new();
    let db = Database::new(store);
    all(&db, &[JOBS, "INSERT INTO jobs VALUES ('k', 'a')"]);
    let table = wait(async {
        let snapshot = db.read(MAIN_BRANCH).await?;
        find_table(&snapshot, "jobs").await
    })
    .unwrap();
    let mut first = wait(db.write(MAIN_BRANCH)).unwrap();
    let mut second = wait(db.write(MAIN_BRANCH)).unwrap();
    // The second one does not ask who holds it.
    drop(second.take_holding());
    let taken = wait(crate::relational::queue::take(&mut first, &table, 1, None)).unwrap();
    assert_eq!(taken.len(), 1);
    let taken = wait(crate::relational::queue::take(&mut second, &table, 1, None)).unwrap();
    assert_eq!(taken.len(), 1);
    wait(first.commit()).unwrap();
    let result = wait(second.commit());
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
    assert_eq!(rows(&db, "SELECT count(*), max(attempts) FROM jobs"), "1|1");
}

#[test]
fn a_select_of_a_queue_is_a_read_like_any_other() {
    let db = jobs();
    let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(one.execute("SELECT count(*) FROM jobs", &[])).unwrap();
    wait(one.execute("INSERT INTO jobs (body) VALUES ('d')", &[])).unwrap();
    wait(other.execute("TAKE 1 FROM jobs", &[])).unwrap();
    let result = wait(one.execute("COMMIT", &[]));
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
}

#[test]
fn every_message_gets_another_id() {
    let mut db = jobs();
    all(
        &db,
        &["DELETE FROM jobs", "INSERT INTO jobs (body) VALUES ('d')"],
    );
    assert_eq!(rows(&db, "SELECT id FROM jobs"), "4");
    // As after a restart: the numbers that were set aside are left out.
    run(&db, "DELETE FROM jobs").unwrap();
    db.forget_numbers();
    run(&db, "INSERT INTO jobs (body) VALUES ('e'), ('f')").unwrap();
    assert_eq!(rows(&db, "SELECT id FROM jobs ORDER BY id"), "1025, 1026");
    db.forget_numbers();
    run(&db, "INSERT INTO jobs (body) VALUES ('g')").unwrap();
    assert_eq!(rows(&db, "SELECT max(id) FROM jobs"), "2049");
    // Many at once, over more than one step.
    let values = (0..3_000).map(|i| format!("('{i}')"));
    let insert = format!(
        "INSERT INTO jobs (body) VALUES {}",
        values.collect::<Vec<_>>().join(", ")
    );
    run(&db, &insert).unwrap();
    db.forget_numbers();
    run(&db, "INSERT INTO jobs (body) VALUES ('last')").unwrap();
    assert_eq!(
        rows(&db, "SELECT count(*), count(DISTINCT id) FROM jobs"),
        "3004|3004"
    );
    let highest = rows(&db, "SELECT max(id) FROM jobs WHERE body <> 'last'");
    let last = rows(&db, "SELECT id FROM jobs WHERE body = 'last'");
    assert!(last.parse::<i64>().unwrap() > highest.parse().unwrap());
    // A branch has the numbers of its own.
    wait(db.execute(MAIN_BRANCH, "CREATE BRANCH other", &[])).unwrap();
    let insert = "INSERT INTO jobs (body) VALUES ('here') RETURNING id";
    let here = wait(db.execute("other", insert, &[])).unwrap();
    assert!(show(&here.rows[0][0]).parse::<i64>().unwrap() > last.parse().unwrap());
}

#[test]
fn a_trigger_of_another_table_adds_messages() {
    let db = jobs();
    all(
        &db,
        &[
            "DELETE FROM jobs",
            "CREATE TABLE users (id INT PRIMARY KEY, email TEXT)",
            "CREATE FUNCTION welcome() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               INSERT INTO jobs (kind, body) VALUES ('welcome', NEW.email);
               RETURN NEW;
             END $$",
            "CREATE TRIGGER users_welcome AFTER INSERT ON users
             FOR EACH ROW EXECUTE FUNCTION welcome()",
            "INSERT INTO users VALUES (1, 'a@x'), (2, 'b@x')",
        ],
    );
    assert!(error(&db, "INSERT INTO users VALUES (3, 'c@x'), (1, 'again')").contains("users"));
    assert_eq!(take(&db, "TAKE 5 FROM jobs").0, ["a@x", "b@x"]);
}

#[test]
fn threads_take_every_message_once() {
    const MESSAGES: usize = 400;
    let db = Database::new(MemoryStore::new());
    run(&db, JOBS).unwrap();
    let taken = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for thread in 0..2 {
            let db = &db;
            scope.spawn(move || {
                for i in 0..MESSAGES / 2 {
                    let sql = format!("INSERT INTO jobs VALUES ('k', '{thread}-{i}')");
                    block_on(db.execute(MAIN_BRANCH, &sql, &[])).unwrap();
                }
            });
        }
        for thread in 0..4 {
            let (db, taken) = (&db, &taken);
            scope.spawn(move || {
                let mut empty = 0;
                while empty < 200 {
                    let sql = format!("TAKE {} FROM jobs", 1 + thread);
                    let result = block_on(db.execute(MAIN_BRANCH, &sql, &[])).unwrap();
                    if result.rows.is_empty() {
                        empty += 1;
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    for (body, receipt) in column(&result, "body")
                        .into_iter()
                        .zip(column(&result, "receipt"))
                    {
                        let delete = "DELETE FROM jobs WHERE receipt = $1";
                        let receipt = [Value::Text(receipt)];
                        let deleted = block_on(db.execute(MAIN_BRANCH, delete, &receipt));
                        assert_eq!(deleted.unwrap().changes, 1, "{body}");
                        taken.lock().unwrap().push(body);
                    }
                }
            });
        }
    });
    let taken = taken.into_inner().unwrap();
    assert_eq!(taken.len(), MESSAGES);
    assert_eq!(taken.iter().collect::<HashSet<_>>().len(), MESSAGES);
    assert_eq!(rows(&db, "SELECT count(*) FROM jobs"), "0");
    assert!(db.held.is_empty());
    check_integrity(&db);
}

#[test]
fn a_take_is_described_before_it_runs() {
    let db = jobs();
    let mut connection = db.connect(MAIN_BRANCH);
    let prepared = connection.prepare("TAKE 2 FROM jobs").unwrap();
    assert_eq!(prepared.command(), "TAKE");
    let described = wait(connection.describe(&prepared, &[])).unwrap();
    assert_eq!(
        described.columns,
        ["id", "visible_at", "attempts", "kind", "body", "receipt"]
    );
    assert_eq!(described.types[0], Some(Type::Integer));
    assert_eq!(described.types[5], Some(Type::Text));
    let result = wait(connection.run(&prepared, &[])).unwrap();
    assert_eq!(result.columns, described.columns);
    assert_eq!(result.types, described.types);
    let prepared = connection
        .prepare("DELETE FROM jobs WHERE receipt = $1 RETURNING receipt, body")
        .unwrap();
    let described = wait(connection.describe(&prepared, &[])).unwrap();
    assert_eq!(described.parameters, [Some(Type::Text)]);
    assert_eq!(described.columns, ["receipt", "body"]);
}

/// A timer for the tests: a thread that sleeps.
async fn sleep(time: Duration) {
    let state = Arc::new((AtomicBool::new(false), Mutex::new(None::<Waker>)));
    let timer = state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(time);
        timer.0.store(true, Ordering::SeqCst);
        if let Some(waker) = timer.1.lock().unwrap().take() {
            waker.wake();
        }
    });
    poll_fn(|context| {
        *state.1.lock().unwrap() = Some(context.waker().clone());
        match state.0.load(Ordering::SeqCst) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
}

/// Takes with a timer, and returns the bodies, the result and how long it took.
fn take_waiting(db: &Db, sql: &str) -> (Vec<String>, QueryResult, Duration) {
    let start = Instant::now();
    let mut connection = db.connect(MAIN_BRANCH);
    let prepared = connection.prepare(sql).unwrap();
    let result = block_on(connection.run_with_timer(&prepared, &[], sleep));
    let result = result.unwrap_or_else(|error| panic!("{sql}: {error}"));
    (column(&result, "body"), result, start.elapsed())
}

const SOON: Duration = Duration::from_millis(100);
/// Much less than any of the waits below, and enough for a slow computer.
const QUICKLY: Duration = Duration::from_secs(5);
const LONG: &str = "TAKE 1 FROM jobs WAIT 60 SECONDS";

#[test]
fn a_take_that_waits_returns_at_once_if_there_is_a_message() {
    let db = jobs();
    let (bodies, result, time) = take_waiting(&db, "TAKE 2 FROM jobs FOR 1 MINUTES WAIT 1 HOURS");
    assert_eq!(bodies, ["a", "b"]);
    assert_eq!(result.columns.last().unwrap(), "receipt");
    assert!(time < QUICKLY, "{time:?}");
    // What has no WAIT runs as always.
    assert_eq!(take_waiting(&db, "TAKE 5 FROM jobs").0, ["c"]);
    assert_eq!(
        take_waiting(&db, "SELECT count(*) AS body FROM jobs").0,
        ["3"]
    );
    assert!(db.waiting.is_empty());
}

#[test]
fn a_take_that_waits_returns_nothing_when_the_time_is_over() {
    let db = jobs();
    run(&db, "DELETE FROM jobs").unwrap();
    let (bodies, result, time) = take_waiting(&db, "TAKE 1 FROM jobs WAIT 1 SECONDS");
    assert!(bodies.is_empty());
    assert_eq!(result.columns.len(), 6);
    assert!(time >= Duration::from_secs(1) && time < QUICKLY, "{time:?}");
    assert!(db.waiting.is_empty());
}

#[test]
fn a_new_message_ends_the_wait() {
    let db = jobs();
    run(&db, "DELETE FROM jobs").unwrap();
    // Also one that a trigger adds, and one of several in a transaction.
    all(
        &db,
        &[
            "CREATE TABLE orders (id INT PRIMARY KEY)",
            "CREATE FUNCTION tell() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO jobs (body) VALUES ('order ' || NEW.id); RETURN NEW; END $$",
            "CREATE TRIGGER told AFTER INSERT ON orders FOR EACH ROW EXECUTE FUNCTION tell()",
        ],
    );
    for add in [
        "INSERT INTO jobs (body) VALUES ('new')",
        "INSERT INTO orders VALUES (1)",
    ] {
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| take_waiting(&db, LONG));
            std::thread::sleep(SOON);
            run(&db, add).unwrap();
            let (bodies, _, time) = waiter.join().unwrap();
            assert_eq!(bodies.len(), 1, "{add}");
            // Not that it took `SOON`: the waiter counts from when its thread began, which can
            // be after this one went to sleep. The one message says that it did wait.
            assert!(time < QUICKLY, "{add}: {time:?}");
        });
    }
    assert_eq!(
        rows(&db, "SELECT count(*) FROM jobs WHERE attempts = 1"),
        "2"
    );
    assert!(db.waiting.is_empty());
}

#[test]
fn as_many_waiters_get_a_message_as_there_are() {
    let db = jobs();
    run(&db, "DELETE FROM jobs").unwrap();
    std::thread::scope(|scope| {
        let short = "TAKE 1 FROM jobs WAIT 2 SECONDS";
        let waiters: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| take_waiting(&db, short)))
            .collect();
        std::thread::sleep(SOON);
        let mut connection = db.connect(MAIN_BRANCH);
        wait(connection.execute("BEGIN", &[])).unwrap();
        wait(connection.execute("INSERT INTO jobs (body) VALUES ('x'), ('y')", &[])).unwrap();
        wait(connection.execute("INSERT INTO jobs (body) VALUES ('z')", &[])).unwrap();
        wait(connection.execute("COMMIT", &[])).unwrap();
        let results = waiters.into_iter().map(|waiter| waiter.join().unwrap());
        let mut bodies: Vec<_> = results.flat_map(|(bodies, ..)| bodies).collect();
        bodies.sort();
        // One of the four waited to the end, for nothing.
        assert_eq!(bodies, ["x", "y", "z"]);
    });
    assert!(db.waiting.is_empty() && db.held.is_empty());
}

#[test]
fn a_message_whose_time_comes_ends_the_wait() {
    let db = jobs();
    run(&db, "DELETE FROM jobs").unwrap();
    // One that was added for later. Nothing is committed when its time comes.
    run(
        &db,
        "INSERT INTO jobs (body, visible_at) VALUES ('later', now() + interval '1 second')",
    )
    .unwrap();
    let (bodies, _, time) = take_waiting(&db, LONG);
    assert_eq!(bodies, ["later"]);
    assert!(
        time >= Duration::from_millis(900) && time < QUICKLY,
        "{time:?}"
    );
    // One whose lease ends, which someone took without a transaction.
    end_leases(&db);
    assert_eq!(take(&db, "TAKE 1 FROM jobs FOR 1 SECONDS").0, ["later"]);
    let (bodies, result, time) = take_waiting(&db, LONG);
    assert_eq!(
        (bodies, column(&result, "attempts")),
        (vec!["later".to_owned()], vec!["3".to_owned()])
    );
    assert!(
        time >= Duration::from_millis(900) && time < QUICKLY,
        "{time:?}"
    );
    // One that was taken too often dies when its lease ends, and is not returned.
    run(&db, "ALTER TABLE jobs RETRY 4").unwrap();
    end_leases(&db);
    assert_eq!(take(&db, "TAKE 1 FROM jobs FOR 1 SECONDS").0, ["later"]);
    let (bodies, _, time) = take_waiting(&db, "TAKE 1 FROM jobs WAIT 3 SECONDS");
    assert!(bodies.is_empty(), "{bodies:?}");
    assert!(
        time >= Duration::from_secs(3) && time < QUICKLY * 2,
        "{time:?}"
    );
    assert_eq!(
        rows(&db, "SELECT attempts, visible_at > '9999-01-01' FROM jobs"),
        "4|true"
    );
}

#[test]
fn a_message_that_is_let_go_ends_the_wait() {
    let db = jobs();
    run(&db, "DELETE FROM jobs WHERE body <> 'a'").unwrap();
    for end in ["ROLLBACK", "COMMIT"] {
        let mut holder = db.connect(MAIN_BRANCH);
        wait(holder.execute("BEGIN", &[])).unwrap();
        let taken = wait(holder.execute("TAKE 1 FROM jobs FOR 1 SECONDS", &[])).unwrap();
        assert_eq!(column(&taken, "body"), ["a"]);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| take_waiting(&db, LONG));
            std::thread::sleep(SOON);
            wait(holder.execute(end, &[])).unwrap();
            let (bodies, result, time) = waiter.join().unwrap();
            assert_eq!(bodies, ["a"], "{end}");
            match end {
                // It is there again at once.
                "ROLLBACK" => assert!(time < Duration::from_millis(900), "{time:?}"),
                // It was taken, and comes back when the lease is over.
                _ => assert!(
                    time >= Duration::from_millis(900) && time < QUICKLY,
                    "{time:?}"
                ),
            }
            let attempts = column(&result, "attempts");
            assert_eq!(attempts, [if end == "ROLLBACK" { "1" } else { "2" }]);
        });
        end_leases(&db);
        run(&db, "UPDATE jobs SET attempts = 0").unwrap();
    }
    assert!(db.waiting.is_empty() && db.held.is_empty());
}

#[test]
fn a_message_that_can_be_taken_earlier_ends_the_wait() {
    let db = jobs();
    run(&db, "DELETE FROM jobs").unwrap();
    run(
        &db,
        "INSERT INTO jobs (body, visible_at) VALUES ('later', now() + interval '1 hour')",
    )
    .unwrap();
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| take_waiting(&db, LONG));
        std::thread::sleep(SOON);
        run(&db, "UPDATE jobs SET visible_at = now()").unwrap();
        let (bodies, _, time) = waiter.join().unwrap();
        assert_eq!(bodies, ["later"]);
        assert!(time < QUICKLY, "{time:?}");
    });
}

#[test]
fn a_take_that_waits_is_a_statement_of_its_own() {
    let db = jobs();
    let mut connection = db.connect(MAIN_BRANCH);
    let prepared = connection.prepare(LONG).unwrap();
    assert_eq!(prepared.command(), "TAKE");
    let described = wait(connection.describe(&prepared, &[])).unwrap();
    assert_eq!(described.columns.len(), 6);
    // Without a timer nobody can wait.
    let error = wait(connection.run(&prepared, &[])).unwrap_err();
    assert!(error.to_string().contains("needs a timer"), "{error}");
    let error = run(&db, LONG).unwrap_err();
    assert!(
        error.to_string().contains("statement of its own"),
        "{error}"
    );
    // A transaction sees the queue as it was when it began.
    wait(connection.execute("BEGIN", &[])).unwrap();
    let error = block_on(connection.run_with_timer(&prepared, &[], sleep)).unwrap_err();
    assert!(
        error.to_string().contains("Not in a transaction"),
        "{error}"
    );
    assert!(connection.has_failed());
    wait(connection.execute("ROLLBACK", &[])).unwrap();
    // A table that is no queue, and one that is not there.
    run(&db, "CREATE TABLE plain (id INT PRIMARY KEY)").unwrap();
    for (sql, reason) in [
        ("TAKE 1 FROM plain WAIT 5 SECONDS", "is no queue"),
        ("TAKE 1 FROM nothing WAIT 5 SECONDS", "nothing"),
    ] {
        let prepared = connection.prepare(sql).unwrap();
        let start = Instant::now();
        let error = block_on(connection.run_with_timer(&prepared, &[], sleep)).unwrap_err();
        assert!(error.to_string().contains(reason), "{sql}: {error}");
        assert!(start.elapsed() < Duration::from_secs(4), "{sql}");
    }
    for sql in [
        "TAKE 1 FROM jobs WAIT",
        "TAKE 1 FROM jobs WAIT 5",
        "TAKE 1 FROM jobs WAIT 0 SECONDS",
        "TAKE 1 FROM jobs WAIT 2 HOURS",
        "TAKE 1 FROM jobs WAIT 1 DAYS",
        "TAKE 1 FROM jobs WAIT 5 SECONDS FOR 1 MINUTES",
    ] {
        let error = connection.prepare(sql).err().map(|error| error.to_string());
        assert!(error.is_some(), "{sql}");
    }
    assert!(db.waiting.is_empty());
    assert_eq!(
        rows(&db, "SELECT count(*) FROM jobs WHERE attempts = 0"),
        "3"
    );
}

#[test]
fn the_catalog_says_what_kind_a_table_is() {
    let db = jobs();
    all(
        &db,
        &[
            "CREATE TABLE plain (id INTEGER PRIMARY KEY)",
            "CREATE TIMESERIES TABLE readings (time TIMESTAMPTZ, temp REAL, SERIES (time))",
        ],
    );
    let sql = "SELECT c.relname, c.relkind, a.amname FROM pg_class c
               JOIN pg_am a ON a.oid = c.relam WHERE c.relkind = 'r' ORDER BY c.relname";
    assert_eq!(
        rows(&db, sql),
        "jobs|r|queue, plain|r|heap, readings|r|timeseries"
    );
}
