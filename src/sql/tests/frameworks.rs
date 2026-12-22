//! What frameworks such as Django send to read the catalog, and to insert many rows.

use super::*;

#[test]
fn array_agg_takes_the_values_in_the_order_asked_for() {
    let db = users();
    for (sql, expected) in [
        (
            "SELECT array_agg(name ORDER BY id) FROM users",
            "{ann,bob,cat,dan}",
        ),
        (
            "SELECT array_agg(name ORDER BY id DESC) FROM users",
            "{dan,cat,bob,ann}",
        ),
        // NULL is kept, and sorted as ORDER BY says: first, as everywhere in visaldb, unless
        // it says otherwise.
        (
            "SELECT array_agg(age ORDER BY age) FROM users",
            "{NULL,NULL,25,30}",
        ),
        (
            "SELECT array_agg(age ORDER BY age DESC NULLS LAST, id) FROM users",
            "{30,25,NULL,NULL}",
        ),
        // Elements that need them have quotes.
        (
            "SELECT array_agg(x ORDER BY x) FROM (SELECT 'a b' AS x UNION ALL SELECT 'NULL' \
             UNION ALL SELECT '' UNION ALL SELECT 'q\"') AS t",
            "{\"\",\"NULL\",\"a b\",\"q\\\"\"}",
        ),
        ("SELECT array_agg(name) FROM users WHERE id > 9", "NULL"),
        (
            "SELECT age IS NULL, array_agg(id ORDER BY id) FROM users GROUP BY age IS NULL \
             ORDER BY 1",
            "false|{1,2}, true|{3,4}",
        ),
        // Other aggregates take ORDER BY too, which changes nothing for them.
        (
            "SELECT string_agg(name, ',' ORDER BY name DESC) FROM users",
            "dan,cat,bob,ann",
        ),
        ("SELECT max(id ORDER BY name) FROM users", "4"),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
}

#[test]
fn bitwise_operators_are_for_integers() {
    let db = users();
    assert_eq!(
        rows(&db, "SELECT 6 & 3, 6 | 3, id & 1 FROM users WHERE id = 3"),
        "2|7|1"
    );
    assert_eq!(
        rows(&db, "SELECT CASE (3 & 1) WHEN 1 THEN 'DESC' ELSE 'ASC' END"),
        "DESC"
    );
    assert_eq!(rows(&db, "SELECT NULL & 1"), "NULL");
    assert!(error(&db, "SELECT 1.5 & 1").contains("integers"));
    let found = error(&db, "SELECT name | 1 FROM users");
    assert!(found.contains("TEXT"), "{found}");
}

#[test]
fn a_function_in_from_can_use_the_tables_before_it() {
    let db = users();
    run(
        &db,
        "CREATE UNIQUE INDEX by_name_age ON users (name, age DESC)",
    )
    .unwrap();
    // As Django reads the columns of the indexes.
    let sql = "SELECT c.relname, k.key, k.option, k.arridx \
               FROM pg_index i, unnest(i.indkey, i.indoption) WITH ORDINALITY k(key, option, arridx) \
               JOIN pg_class c ON c.oid = i.indexrelid \
               WHERE c.relname = 'by_name_age' ORDER BY k.arridx";
    assert_eq!(rows(&db, sql), "by_name_age|2|0|1, by_name_age|3|3|2");
    let sql = "SELECT indexname, array_agg(attname ORDER BY arridx), \
                      array_agg(CASE (option & 1) WHEN 1 THEN 'DESC' ELSE 'ASC' END ORDER BY arridx) \
               FROM (SELECT c2.relname AS indexname, idx.*, attr.attname \
                     FROM (SELECT * FROM pg_index i, \
                           unnest(i.indkey, i.indoption) WITH ORDINALITY koi(key, option, arridx)) idx \
                     LEFT JOIN pg_class c ON idx.indrelid = c.oid \
                     LEFT JOIN pg_class c2 ON idx.indexrelid = c2.oid \
                     LEFT JOIN pg_attribute attr ON attr.attrelid = c.oid AND attr.attnum = idx.key \
                     WHERE c.relname = 'users') s2 \
               GROUP BY indexname ORDER BY indexname";
    assert_eq!(
        rows(&db, sql),
        "by_name_age|{name,age}|{ASC,DESC}, users_pkey|{id}|{ASC}"
    );
    // The arrays of the catalog are counted from 1, also after a name of a table.
    let sql = "SELECT c.conname, c.conkey[1], conkey[1] FROM pg_constraint c \
               WHERE c.conname = 'users_pkey'";
    assert_eq!(rows(&db, sql), "users_pkey|1|1");
    // A shorter array has NULL after its end.
    assert_eq!(
        rows(
            &db,
            "SELECT a, b, n FROM unnest('{1,2}'::int[], '{x,NULL,z}'::text[]) WITH ORDINALITY t(a, b, n)"
        ),
        "1|x|1, 2|NULL|2, NULL|z|3"
    );
}

#[test]
fn many_rows_are_inserted_from_arrays() {
    // As Django inserts many rows at once. The server reads arrays as texts.
    let db = users();
    let text = |text: &str| Value::Text(text.into());
    let sql = "INSERT INTO users (id, name, age) \
               SELECT * FROM unnest($1::integer[], $2::varchar(20)[], $3::integer[]) RETURNING id";
    let parameters = [text("{10,11}"), text("{eve,\"a, b\"}"), text("{40,NULL}")];
    let result = run_with(&db, sql, &parameters).unwrap();
    assert_eq!(result.rows, [[Value::Integer(10)], [Value::Integer(11)]]);
    assert_eq!(
        rows(
            &db,
            "SELECT id, name, age FROM users WHERE id >= 10 ORDER BY id"
        ),
        "10|eve|40, 11|a, b|NULL"
    );
    let found = run_with(&db, sql, &[text("{12}"), text("{x}"), text("{forty}")]);
    assert!(found.is_err(), "{found:?}");
}

#[test]
fn a_changed_key_changes_the_rows_that_need_it() {
    let db = alter_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, code TEXT UNIQUE)",
        "CREATE TABLE people (id INT PRIMARY KEY, team INT REFERENCES teams ON UPDATE CASCADE ON DELETE CASCADE)",
        "CREATE TABLE badges (id INT PRIMARY KEY, person INT REFERENCES people ON UPDATE CASCADE)",
        "CREATE TABLE notes (id INT PRIMARY KEY, team_code TEXT REFERENCES teams (code) ON UPDATE SET NULL)",
        "CREATE TABLE strict (id INT PRIMARY KEY, team INT REFERENCES teams)",
        "INSERT INTO teams VALUES (1, 'a'), (2, 'b')",
        "INSERT INTO people VALUES (10, 1), (11, 1), (12, 2)",
        "INSERT INTO badges VALUES (100, 10), (101, 12)",
        "INSERT INTO notes VALUES (1, 'a'), (2, 'b')",
    ]);
    run(
        &db,
        "UPDATE teams SET id = id + 5, code = code || '!' WHERE id = 1",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM people ORDER BY id"),
        "10|6, 11|6, 12|2"
    );
    assert_eq!(rows(&db, "SELECT * FROM notes ORDER BY id"), "1|NULL, 2|b");
    // Further on too.
    run(&db, "UPDATE people SET id = 20 WHERE id = 10").unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM badges ORDER BY id"),
        "100|20, 101|12"
    );
    // Without an action, it is still an error.
    run(&db, "INSERT INTO strict VALUES (1, 2)").unwrap();
    assert!(error(&db, "UPDATE teams SET id = 3 WHERE id = 2").contains("strict"));
    assert_eq!(rows(&db, "SELECT id FROM teams ORDER BY id"), "2, 6");
    // The catalog shows them as PostgreSQL does.
    assert_eq!(
        rows(
            &db,
            "SELECT confupdtype, confdeltype, pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conname = 'people_team_fkey'"
        ),
        "c|c|FOREIGN KEY (team) REFERENCES teams(id) ON UPDATE CASCADE ON DELETE CASCADE"
    );
}

fn alter_with(statements: &[&str]) -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in statements {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

#[test]
fn a_time_keeps_the_digits_that_its_type_says() {
    let db = alter_with(&[
        "CREATE TABLE events (id INT PRIMARY KEY, at TIMESTAMP(3), zoned TIMESTAMPTZ(0), exact TIMESTAMP(6))",
        "INSERT INTO events VALUES (1, '2024-01-02 03:04:05.123456', '2024-01-02 03:04:05.5+00', \
         '2024-01-02 03:04:05.123456')",
        // A half is rounded away from 2000, as in PostgreSQL.
        "INSERT INTO events VALUES (2, '1960-01-01 00:00:00.0005', NULL, NULL)",
        "INSERT INTO events VALUES (3, '1990-01-01 00:00:00.0005', NULL, NULL)",
    ]);
    assert_eq!(
        rows(&db, "SELECT at, zoned, exact FROM events ORDER BY id"),
        "2024-01-02 03:04:05.123|2024-01-02 03:04:06+00|2024-01-02 03:04:05.123456, \
         1960-01-01 00:00:00|NULL|NULL, 1990-01-01 00:00:00|NULL|NULL"
    );
    assert_eq!(
        rows(&db, "SELECT CAST('2024-01-02 03:04:05.16' AS TIMESTAMP(1))"),
        "2024-01-02 03:04:05.2"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT format_type(atttypid, atttypmod) FROM pg_attribute \
             WHERE attrelid = 'events'::regclass AND attnum > 1 ORDER BY attnum"
        ),
        "timestamp(3) without time zone, timestamp(0) with time zone, timestamp without time zone"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT column_name, data_type, datetime_precision FROM information_schema.columns \
             WHERE table_name = 'events' ORDER BY ordinal_position"
        ),
        "id|integer|NULL, at|timestamp without time zone|3, \
         zoned|timestamp with time zone|0, exact|timestamp without time zone|6"
    );
}

#[test]
fn with_names_queries_for_the_rest_of_the_statement() {
    let db = users();
    for (sql, expected) in [
        (
            "WITH old AS (SELECT id, name FROM users WHERE age > 26) SELECT name FROM old",
            "ann",
        ),
        (
            "WITH a AS (SELECT id FROM users WHERE id < 3), b (n) AS (SELECT id * 10 FROM a) \
             SELECT a.id, b.n FROM a JOIN b ON b.n = a.id * 10 ORDER BY 1",
            "1|10, 2|20",
        ),
        // A name used twice, and inside a subquery.
        (
            "WITH a AS (SELECT id FROM users) SELECT count(*) FROM a x JOIN a y ON x.id < y.id \
             WHERE x.id IN (SELECT id FROM a WHERE id > 1)",
            "3",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    assert!(error(&db, "WITH RECURSIVE a AS (SELECT 1) SELECT * FROM a").contains("RECURSIVE"));
}

#[test]
fn set_functions_in_select_are_next_to_each_other() {
    let db = users();
    run(
        &db,
        "CREATE TABLE kids (id INT PRIMARY KEY, parent INT REFERENCES users)",
    )
    .unwrap();
    for (sql, expected) in [
        (
            "SELECT unnest('{a,b,c}'::text[]) AS x, generate_subscripts('{x,y}'::text[], 1)",
            "a|1, b|2, c|NULL",
        ),
        // As Prisma reads foreign keys.
        (
            "SELECT conname, unnest(conkey) AS parent, unnest(confkey) AS child, \
             generate_subscripts(conkey, 1) AS colidx FROM pg_constraint WHERE contype = 'f'",
            "kids_parent_fkey|2|1|1",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
}

#[test]
fn information_schema_has_the_columns() {
    let db = alter_with(&[
        "CREATE TABLE t (id SERIAL PRIMARY KEY, name VARCHAR(20) NOT NULL, price DECIMAL(8, 2) DEFAULT 0)",
        "CREATE VIEW v AS SELECT name FROM t",
        "CREATE SEQUENCE counter START 5",
    ]);
    assert_eq!(
        rows(
            &db,
            "SELECT table_name, column_name, ordinal_position, is_nullable, data_type, udt_name, \
             character_maximum_length, numeric_precision, numeric_scale, column_default, \
             is_identity, identity_generation, is_updatable \
             FROM information_schema.columns ORDER BY table_name, ordinal_position"
        ),
        "t|id|1|NO|integer|int4|NULL|32|0|NULL|YES|BY DEFAULT|YES, \
         t|name|2|NO|character varying|varchar|20|NULL|NULL|NULL|NO|NULL|YES, \
         t|price|3|YES|numeric|numeric|NULL|8|2|0.00|NO|NULL|YES, \
         v|name|1|YES|text|text|NULL|NULL|NULL|NULL|NO|NULL|NO"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT sequence_name, data_type, start_value::INT8 FROM information_schema.sequences"
        ),
        "counter|bigint|5"
    );
}

#[test]
fn update_and_delete_return_rows() {
    let db = users();
    let result = run(
        &db,
        "UPDATE users SET age = age + 1 WHERE id < 3 RETURNING id, age * 2 AS twice, name",
    )
    .unwrap();
    assert_eq!(result.columns, ["id", "twice", "name"]);
    let mut found: Vec<_> = result
        .rows
        .iter()
        .map(|row| row.iter().map(show).collect::<Vec<_>>().join("|"))
        .collect();
    found.sort();
    assert_eq!(found, ["1|62|ann", "2|52|bob"]);
    assert_eq!(result.changes, 2);
    // All columns, as they are now.
    assert_eq!(
        rows(&db, "UPDATE users SET score = 4 WHERE id = 4 RETURNING *"),
        "4|dan|NULL|4.0"
    );
    assert_eq!(
        rows(&db, "DELETE FROM users WHERE id = 3 RETURNING name, score"),
        "cat|10.0"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM users"), "3");
    // Nothing to return.
    assert_eq!(
        rows(&db, "DELETE FROM users WHERE id = 99 RETURNING id"),
        ""
    );
}

#[test]
fn the_catalog_has_what_prisma_reads() {
    let db = alter_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, name VARCHAR(10))",
        "CREATE TABLE people (id BIGINT PRIMARY KEY, team INT REFERENCES teams, born DATE)",
        "CREATE INDEX people_born ON people (born, id)",
    ]);
    // The index that visaldb has for the foreign key is not one of PostgreSQL.
    assert_eq!(
        rows(
            &db,
            "SELECT relname FROM pg_class WHERE relkind = 'i' ORDER BY relname"
        ),
        "people_born, people_pkey, teams_pkey"
    );
    // Each column of an index has the default operator class of its type.
    assert_eq!(
        rows(
            &db,
            "SELECT c.relname, o.opcname, o.opcdefault FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid, \
             unnest(i.indclass) WITH ORDINALITY k(class, n) \
             JOIN pg_opclass o ON o.oid = k.class ORDER BY c.relname, k.n"
        ),
        "people_born|date_ops|true, people_born|int8_ops|true, people_pkey|int8_ops|true, \
         teams_pkey|int4_ops|true"
    );
    // Vectors such as indkey count from 0.
    assert_eq!(
        rows(
            &db,
            "SELECT unnest(indkey), generate_subscripts(indkey, 1), array_lower(indkey, 1) \
             FROM pg_index WHERE indexrelid = 'people_born'::regclass"
        ),
        "3|0|0, 1|1|0"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM pg_class WHERE relkind IN ('r', 'v') AND reltype > 0"
        ),
        "2"
    );
}

#[test]
fn a_group_of_one_primary_key_has_the_other_columns() {
    let db = alter_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, name TEXT)",
        "CREATE TABLE people (id INT PRIMARY KEY, team INT)",
        "INSERT INTO teams VALUES (1, 'red'), (2, 'blue'), (3, NULL)",
        "INSERT INTO people VALUES (1, 1), (2, 1), (3, 2)",
    ]);
    assert_eq!(
        rows(
            &db,
            "SELECT teams.id, teams.name, count(people.id) FROM teams \
             LEFT JOIN people ON people.team = teams.id GROUP BY teams.id ORDER BY teams.name"
        ),
        "3|NULL|0, 2|blue|1, 1|red|2"
    );
    // The key of the other table is not one of the groups.
    assert!(
        run(&db, "SELECT teams.id, people.team FROM teams JOIN people ON people.team = teams.id GROUP BY teams.id")
            .unwrap_err()
            .to_string()
            .contains("people.team must be in GROUP BY")
    );
}
