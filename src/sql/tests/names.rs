//! Tables, views, indexes and sequences share their names, as in PostgreSQL. And a name
//! without quotes is stored in lower case.

use super::*;

fn refused(db: &Db, sql: &str) -> String {
    match run(db, sql) {
        Ok(_) => panic!("{sql} should be refused"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_table_a_view_an_index_and_a_sequence_share_their_names() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE a_table (a INT PRIMARY KEY, b INT, words TEXT)",
        "CREATE VIEW a_view AS SELECT a FROM a_table",
        "CREATE INDEX an_index ON a_table (b)",
        "CREATE INDEX a_search ON a_table USING gin (to_tsvector('simple', words))",
        "CREATE SEQUENCE a_sequence",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let taken = [
        ("a_table", "table \"a_table\" already exists"),
        ("A_View", "table \"a_view\" already exists"),
        ("an_index", "index \"an_index\" already exists"),
        ("a_search", "index \"a_search\" already exists"),
        ("A_SEQUENCE", "sequence \"a_sequence\" already exists"),
    ];
    for (name, error) in taken {
        for sql in [
            format!("CREATE TABLE {name} (x INT)"),
            format!("CREATE VIEW {name} AS SELECT 1"),
            format!("CREATE OR REPLACE VIEW {name} AS SELECT a FROM a_table"),
            format!("CREATE INDEX {name} ON a_table (a, b)"),
            format!("CREATE UNIQUE INDEX {name} ON a_table (a, b)"),
            format!("CREATE INDEX {name} ON a_table USING gin (to_tsvector('simple', words))"),
            format!("CREATE SEQUENCE {name}"),
            format!("ALTER TABLE a_table ADD CONSTRAINT {name} UNIQUE (b, a)"),
        ] {
            // A view can be replaced, and nothing else.
            if name == "A_View" && sql.starts_with("CREATE OR REPLACE") {
                continue;
            }
            assert_eq!(refused(&db, &sql), error, "{sql}");
        }
    }
    run(&db, "CREATE TABLE other (x INT)").unwrap();
    run(&db, "ALTER TABLE a_table ADD CONSTRAINT one_b UNIQUE (b)").unwrap();
    for (name, error) in taken {
        if name != "a_table" {
            let sql = format!("ALTER TABLE other RENAME TO {name}");
            assert_eq!(refused(&db, &sql), error, "{sql}");
        }
        let sql = format!("ALTER TABLE a_table RENAME CONSTRAINT one_b TO {name}");
        assert_eq!(refused(&db, &sql), error, "{sql}");
    }
    // Only another case of its own name is no other name.
    run(&db, "ALTER TABLE other RENAME TO OTHER").unwrap();
    run(&db, "ALTER TABLE a_table RENAME CONSTRAINT one_b TO ONE_B").unwrap();
}

#[test]
fn a_name_that_is_chosen_for_an_index_avoids_all_of_them() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (a INT PRIMARY KEY, b INT)").unwrap();
    run(&db, "CREATE TABLE t_b_idx (x INT)").unwrap();
    run(&db, "CREATE SEQUENCE t_b_idx1").unwrap();
    run(&db, "CREATE INDEX ON t (b)").unwrap();
    let sql = "SELECT indexname FROM pg_indexes WHERE tablename = 't' ORDER BY indexname";
    assert_eq!(rows(&db, sql), "t_b_idx2, t_pkey");
}

#[test]
fn a_dropped_name_is_free_again() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (a INT PRIMARY KEY, b INT)").unwrap();
    run(&db, "CREATE SEQUENCE s").unwrap();
    run(&db, "DROP SEQUENCE s").unwrap();
    run(&db, "CREATE INDEX s ON t (b)").unwrap();
    run(&db, "DROP INDEX s").unwrap();
    run(&db, "CREATE VIEW s AS SELECT a FROM t").unwrap();
    run(&db, "DROP VIEW s").unwrap();
    run(&db, "CREATE TABLE s (x INT)").unwrap();
}

#[test]
fn a_name_without_quotes_is_stored_in_lower_case() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE Users (ID INT PRIMARY KEY, \"createdAt\" INT, FullName TEXT)",
        "CREATE INDEX Users_Created ON Users (\"createdAt\")",
        "CREATE VIEW Recent AS SELECT ID, \"createdAt\", FullName AS Who FROM Users",
        "CREATE SEQUENCE Numbers",
        "INSERT INTO USERS VALUES (1, 5, 'Ada')",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    // What is sent is what is stored, as clients find a column by that.
    let columns = |sql: &str| run(&db, sql).unwrap().columns;
    assert_eq!(
        columns("SELECT * FROM users"),
        ["id", "createdAt", "fullname"]
    );
    assert_eq!(columns("SELECT * FROM RECENT"), ["id", "createdAt", "who"]);
    let sql = "SELECT ID, CREATEDAT, \"CREATEDAT\", U.FullName, 1 AS Total, 2 AS \"Total\" \
               FROM \"USERS\" U";
    let names = ["id", "createdAt", "createdAt", "fullname", "total", "Total"];
    assert_eq!(columns(sql), names);
    assert_eq!(rows(&db, sql), "1|5|5|Ada|1|2");

    let sql = "SELECT relname FROM pg_class WHERE relname NOT LIKE 'pg_%' ORDER BY relname";
    assert_eq!(
        rows(&db, sql),
        "numbers, recent, users, users_created, users_pkey"
    );
    let sql = "SELECT indexdef FROM pg_indexes WHERE indexname = 'users_created'";
    let index = "CREATE INDEX users_created ON public.users USING btree (\"createdAt\")";
    assert_eq!(rows(&db, sql), index);

    // Quotes keep capitals, for a table too, and it is still found in any writing.
    run(&db, "CREATE TABLE \"OrderItems\" (a INT)").unwrap();
    run(&db, "INSERT INTO orderitems VALUES (1)").unwrap();
    let sql = "SELECT relname FROM pg_class WHERE relname ILIKE 'orderitems'";
    assert_eq!(rows(&db, sql), "OrderItems");
    assert!(refused(&db, "CREATE TABLE ORDERITEMS (a INT)").contains("already exists"));
}
