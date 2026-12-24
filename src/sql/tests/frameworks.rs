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
        // SERIAL is a default, and not an identity column, as in PostgreSQL.
        "t|id|1|NO|integer|int4|NULL|32|0|nextval('t_id_seq'::regclass)|NO|NULL|YES, \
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

#[test]
fn identity_columns_take_the_options_that_drizzle_writes() {
    let db = alter_with(&[
        "CREATE TABLE \"users\" (\
         \"id\" integer PRIMARY KEY GENERATED ALWAYS AS IDENTITY (sequence name \"users_id_seq\" \
         INCREMENT BY 1 MINVALUE 1 MAXVALUE 2147483647 START WITH 1 CACHE 1), \"name\" text)",
        "CREATE TABLE big (id bigint GENERATED BY DEFAULT AS IDENTITY \
         (MAXVALUE 9223372036854775807) PRIMARY KEY, small smallint)",
        "INSERT INTO users (name) VALUES ('ann'), ('bob')",
        "INSERT INTO big (small) VALUES (1)",
    ]);
    assert_eq!(rows(&db, "SELECT id, name FROM users"), "1|ann, 2|bob");
    assert_eq!(rows(&db, "SELECT id FROM big"), "1");
    assert_eq!(
        rows(
            &db,
            "SELECT attidentity FROM pg_attribute WHERE attname = 'id' AND attidentity <> '' ORDER BY 1"
        ),
        "a, d"
    );
    // A column named identity is not one of them.
    alter_with(&["CREATE TABLE t (identity INT, x INT DEFAULT (1))"]);

    // Only what PostgreSQL would choose anyway.
    for (sql, expected) in [
        ("sequence name other_seq", "another name for the sequence"),
        ("START WITH 5", "START WITH"),
        ("MAXVALUE 100", "MAXVALUE"),
        ("MAXVALUE 9223372036854775807", "MAXVALUE"),
        ("INCREMENT BY 2", "count by one"),
        ("OWNED BY t.a", "OWNED BY"),
        ("CACHE", "integer"),
    ] {
        let sql = format!("CREATE TABLE t (a INT GENERATED ALWAYS AS IDENTITY ({sql}))");
        let found = error(&db, &sql);
        assert!(found.contains(expected), "{sql}: {found}");
    }
    // As in ALTER TABLE, and in CREATE SEQUENCE, where the type is BIGINT unless it says.
    alter_with(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "ALTER TABLE p ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY \
         (sequence name p_id_seq MAXVALUE 2147483647)",
        "CREATE SEQUENCE s MAXVALUE 9223372036854775807",
        "CREATE SEQUENCE s2 AS integer MAXVALUE 2147483647",
    ]);
    let db = alter_with(&["CREATE TABLE p (id INT PRIMARY KEY)"]);
    let sql = "ALTER TABLE p ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY (MAXVALUE 32767)";
    assert!(error(&db, sql).contains("MAXVALUE"));
    assert!(error(&db, "CREATE SEQUENCE s MAXVALUE 2147483647").contains("MAXVALUE"));
}

#[test]
fn join_using_compares_the_columns_of_the_same_name() {
    let db = alter_with(&[
        "CREATE TABLE t (a INT, b TEXT, x INT)",
        "CREATE TABLE u (a INT, b TEXT, y INT)",
        "CREATE TABLE v (a INT, z INT)",
        "INSERT INTO t VALUES (1, 'p', 10), (2, 'q', 20), (3, 'r', 30), (NULL, 's', 40)",
        "INSERT INTO u VALUES (1, 'p', 100), (2, 'other', 200), (NULL, 's', 400)",
        "INSERT INTO v VALUES (1, 7), (2, 8)",
    ]);
    for (sql, expected) in [
        // A name without its table is the column of both.
        (
            "SELECT a, x, y FROM t JOIN u USING (a) ORDER BY a",
            "1|10|100, 2|20|200",
        ),
        ("SELECT a, b, x FROM t JOIN u USING (a, b)", "1|p|10"),
        (
            "SELECT a, t.b, u.b FROM t INNER JOIN u USING (a) WHERE a = 2",
            "2|q|other",
        ),
        // In a LEFT JOIN, it is that of the first table, and NULL for the other.
        (
            "SELECT a, u.a, y FROM t LEFT JOIN u USING (a) ORDER BY x",
            "1|1|100, 2|2|200, 3|NULL|NULL, NULL|NULL|NULL",
        ),
        (
            "SELECT a, z FROM t JOIN u USING (a) JOIN v USING (a) ORDER BY a",
            "1|7, 2|8",
        ),
        ("SELECT count(*) FROM t JOIN v USING (a) WHERE a > 1", "1"),
        ("SELECT t.*, y FROM t JOIN u USING (a, b)", "1|p|10|100"),
        (
            "SELECT a FROM t JOIN u USING (A) GROUP BY a ORDER BY a",
            "1, 2",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        ("SELECT * FROM t JOIN u USING (a)", "SELECT *"),
        ("SELECT x FROM t JOIN u USING (y)", "not in the first table"),
        (
            "SELECT x FROM t JOIN u USING (x)",
            "not in the joined table",
        ),
        (
            "SELECT x FROM t JOIN u USING (a) JOIN v USING (b)",
            "joined table",
        ),
        (
            "SELECT x FROM t JOIN u USING (a, x)",
            "not in the joined table",
        ),
        // Without USING, the column is in both.
        ("SELECT a FROM t JOIN u ON t.a = u.a", "more than one table"),
    ] {
        let found = error(&db, sql);
        assert!(found.contains(expected), "{sql}: {found}");
    }
}

#[test]
fn distinct_on_keeps_the_first_row_of_each_key() {
    let db = alter_with(&[
        "CREATE TABLE s (id INT PRIMARY KEY, shop TEXT, item TEXT, price INT)",
        "INSERT INTO s VALUES (1, 'a', 'x', 5), (2, 'a', 'y', 3), (3, 'b', 'x', 9), \
         (4, 'b', 'z', 9), (5, NULL, 'w', 1), (6, 'c', 'v', NULL), (7, 'c', 'u', 2)",
        "CREATE TABLE t (shop TEXT, n INT)",
        "INSERT INTO t VALUES ('a', 1), ('a', 2), ('b', 3)",
    ]);
    for (sql, expected) in [
        // The cheapest item of each shop. NULL is the smallest price, as everywhere here.
        (
            "SELECT DISTINCT ON (shop) shop, item FROM s ORDER BY shop, price, id",
            "NULL|w, a|y, b|x, c|v",
        ),
        (
            "SELECT DISTINCT ON (shop) shop, item FROM s ORDER BY shop DESC, price DESC, id",
            "c|u, b|x, a|x, NULL|w",
        ),
        // Without ORDER BY, by the keys; which row of a key is not certain.
        ("SELECT DISTINCT ON (shop) shop FROM s", "NULL, a, b, c"),
        ("SELECT DISTINCT ON (1) shop FROM s WHERE id < 5", "a, b"),
        (
            "SELECT DISTINCT ON (shop, price) shop, price FROM s WHERE shop = 'b'",
            "b|9",
        ),
        // In any order, before the other terms.
        (
            "SELECT DISTINCT ON (price, shop) shop, item FROM s ORDER BY shop, price, id DESC",
            "NULL|w, a|y, a|x, b|z, c|v, c|u",
        ),
        // A key that is not returned.
        (
            "SELECT DISTINCT ON (price) item FROM s WHERE price IS NOT NULL ORDER BY price, id",
            "w, u, y, x, x",
        ),
        // LIMIT and OFFSET count the rows that are left.
        (
            "SELECT DISTINCT ON (shop) shop, item FROM s ORDER BY shop, price, id \
             LIMIT 2 OFFSET 1",
            "a|y, b|x",
        ),
        (
            "SELECT DISTINCT ON (s.shop) s.shop, n FROM s JOIN t USING (shop) ORDER BY s.shop, n DESC",
            "a|2, b|3",
        ),
        (
            "SELECT count(*) FROM s WHERE EXISTS (SELECT DISTINCT ON (n) n FROM t WHERE t.shop = s.shop)",
            "4",
        ),
        (
            "SELECT DISTINCT ON (shop) shop, count(*) FROM s GROUP BY shop, price ORDER BY shop, count(*) DESC",
            "NULL|1, a|1, b|2, c|1",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for sql in [
        "SELECT DISTINCT ON (shop) shop FROM s ORDER BY price",
        "SELECT DISTINCT ON (shop, price) shop FROM s ORDER BY shop",
        "SELECT DISTINCT ON (shop) shop FROM s ORDER BY price, shop",
    ] {
        let found = error(&db, sql);
        assert!(
            found.contains("must match initial ORDER BY"),
            "{sql}: {found}"
        );
    }
}

#[test]
fn lateral_queries_use_the_tables_before_them() {
    let db = alter_with(&[
        "CREATE TABLE a (id INT PRIMARY KEY, tags TEXT)",
        "INSERT INTO a VALUES (1, '{x,y}'), (2, '{z}'), (3, '{}')",
    ]);
    for (sql, expected) in [
        // A set-returning function can be inside a calculation.
        (
            "SELECT a.id, k.v, k.n FROM a CROSS JOIN LATERAL \
             (SELECT unnest(a.tags), generate_subscripts(a.tags, 1) + 1) AS k(v, n) ORDER BY 1, 3",
            "1|x|2, 1|y|3, 2|z|2",
        ),
        (
            "SELECT id, -generate_subscripts(tags, 1), unnest(tags) FROM a ORDER BY 1, 2",
            "1|-2|y, 1|-1|x, 2|-1|z",
        ),
        // As Drizzle reads the columns of indexes, which count from 0 in `indkey`.
        (
            "SELECT t.relname, k.attnum, k.i FROM pg_class t JOIN pg_index i ON t.oid = i.indrelid \
             CROSS JOIN LATERAL (SELECT unnest(i.indkey), generate_subscripts(i.indkey, 1) + 1) \
             AS k(attnum, i)",
            "a|1|1",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    // Without a table of its own, it would have to run for each row.
    let found = error(
        &db,
        "SELECT k.v FROM a CROSS JOIN LATERAL (SELECT a.id * 10 AS v) AS k",
    );
    assert!(found.contains("depends on a row"), "{found}");
}

#[test]
fn the_catalog_has_what_drizzle_reads() {
    let db = alter_with(&[
        "CREATE TABLE \"users\" (\"id\" integer PRIMARY KEY GENERATED ALWAYS AS IDENTITY \
         (sequence name \"users_id_seq\" INCREMENT BY 1 MINVALUE 1 MAXVALUE 2147483647 START WITH 1 \
         CACHE 1), \"email\" varchar(255) NOT NULL, CONSTRAINT \"users_email_unique\" UNIQUE(\"email\"))",
        "CREATE TABLE posts (id serial PRIMARY KEY NOT NULL, author_id integer NOT NULL, \
         title text NOT NULL)",
        "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) \
         REFERENCES public.users(id) ON DELETE cascade ON UPDATE no action",
        "CREATE UNIQUE INDEX posts_title_idx ON posts USING btree (title)",
    ]);
    for (sql, expected) in [
        (
            "SELECT 'int'::regtype, 'pg_catalog.int8'::regtype, 'character varying'::regtype",
            "23|20|1043",
        ),
        (
            "SELECT 21 = ANY ('{int,int8,int2}'::regtype[]), 25 = ANY ('{int}'::regtype[])",
            "true|false",
        ),
        (
            "SELECT EXISTS (SELECT FROM posts), NOT EXISTS (SELECT FROM posts WHERE id > 1)",
            "false|true",
        ),
        // || comes after + and before =, as in PostgreSQL.
        (
            "SELECT 'ab' = 'a' || 'b', 1 + 2 || 'x', 'x' || 2 * 3",
            "true|3x|x6",
        ),
        // The sequence that each numbered column has in PostgreSQL.
        (
            "SELECT pg_get_serial_sequence('\"public\".\"posts\"', 'id'), \
             pg_get_serial_sequence('users', 'id')::regclass, \
             pg_get_serial_sequence('posts', 'title')",
            "public.posts_id_seq|users_id_seq|NULL",
        ),
        (
            "SELECT 'nextval(''' || pg_get_serial_sequence('posts', 'id')::regclass || '''::regclass)'",
            "nextval('posts_id_seq'::regclass)",
        ),
        (
            "SELECT sequencename, data_type, start_value, max_value, cache_size FROM pg_sequences \
             ORDER BY 1",
            "posts_id_seq|integer|1|2147483647|1, users_id_seq|integer|1|2147483647|1",
        ),
        // SERIAL is a default, an identity column is not.
        (
            "SELECT table_name, column_name, column_default, is_identity, identity_generation, \
             identity_start, identity_increment, identity_maximum, identity_minimum \
             FROM information_schema.columns WHERE column_name = 'id' ORDER BY 1",
            "posts|id|nextval('posts_id_seq'::regclass)|NO|NULL|NULL|NULL|NULL|NULL, \
             users|id|NULL|YES|ALWAYS|1|1|2147483647|1",
        ),
        // A UNIQUE constraint is not the same as a unique index.
        (
            "SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint ORDER BY 1",
            "posts_author_fk|f|FOREIGN KEY (author_id) REFERENCES users(id) ON DELETE CASCADE, \
             posts_pkey|p|PRIMARY KEY (id), users_email_unique|u|UNIQUE (email), \
             users_pkey|p|PRIMARY KEY (id)",
        ),
        (
            "SELECT c.column_name, c.data_type, constraint_type, constraint_name, constraint_schema \
             FROM information_schema.table_constraints tc \
             JOIN information_schema.constraint_column_usage AS ccu \
             USING (constraint_schema, constraint_name) \
             JOIN information_schema.columns AS c ON c.table_schema = tc.constraint_schema \
             AND tc.table_name = c.table_name AND ccu.column_name = c.column_name \
             WHERE tc.table_name = 'users' and constraint_schema = 'public' ORDER BY 4",
            "email|character varying|UNIQUE|users_email_unique|public, \
             id|integer|PRIMARY KEY|users_pkey|public",
        ),
        (
            "SELECT constraint_name, table_name, column_name, ordinal_position, \
             position_in_unique_constraint FROM information_schema.key_column_usage ORDER BY 1",
            "posts_author_fk|posts|author_id|1|1, posts_pkey|posts|id|1|NULL, \
             users_email_unique|users|email|1|NULL, users_pkey|users|id|1|NULL",
        ),
        // Which indexes are those of constraints.
        (
            "SELECT idx.indexrelname AS index_name, idx.relname AS table_name, schemaname, \
             CASE WHEN con.conname IS NOT NULL THEN 1 ELSE 0 END AS generated_by_constraint \
             FROM pg_stat_user_indexes idx \
             LEFT JOIN pg_constraint con ON con.conindid = idx.indexrelid \
             WHERE idx.relname = 'users' and schemaname = 'public' \
             group by index_name, table_name, schemaname, generated_by_constraint ORDER BY 1",
            "users_email_unique|users|public|1, users_pkey|users|public|1",
        ),
        (
            "SELECT DISTINCT ON (t.relname, ic.relname, k.i) t.relname as table_name, \
             ic.relname AS indexname, k.i AS index_order, i.indisunique as is_unique, \
             am.amname as method, coalesce(a.attname, pg_get_indexdef(i.indexrelid, k.i, false)) \
             AS column_name, i.indoption[k.i-1] & 1 = 1 AS descending, opc.opcname \
             FROM pg_class t LEFT JOIN pg_index i ON t.oid = i.indrelid \
             LEFT JOIN pg_class ic ON ic.oid = i.indexrelid \
             CROSS JOIN LATERAL (SELECT unnest(i.indkey), generate_subscripts(i.indkey, 1) + 1) \
             AS k(attnum, i) \
             LEFT JOIN pg_attribute AS a ON i.indrelid = a.attrelid AND k.attnum = a.attnum \
             JOIN pg_namespace c on c.oid = t.relnamespace \
             LEFT JOIN pg_am AS am ON ic.relam = am.oid \
             JOIN pg_opclass opc ON opc.oid = ANY(i.indclass) \
             WHERE c.nspname = 'public' AND t.relname = 'posts'",
            "posts|posts_pkey|1|true|btree|id|false|int4_ops, \
             posts|posts_title_idx|1|true|btree|title|false|text_ops",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    // Both survive when the table is stored again, and DROP CONSTRAINT removes the index.
    run(&db, "ALTER TABLE users RENAME COLUMN email TO mail").unwrap();
    run(&db, "ALTER TABLE posts RENAME COLUMN title TO name").unwrap();
    let sql = "SELECT contype, pg_get_constraintdef(oid) FROM pg_constraint \
               WHERE conname = 'users_email_unique'";
    assert_eq!(rows(&db, sql), "u|UNIQUE (mail)");
    let sql = "SELECT column_default FROM information_schema.columns \
               WHERE table_name = 'posts' AND column_name = 'id'";
    assert_eq!(rows(&db, sql), "nextval('posts_id_seq'::regclass)");
    run(&db, "ALTER TABLE users DROP CONSTRAINT users_email_unique").unwrap();
    let sql = "SELECT count(*) FROM pg_indexes WHERE indexname = 'users_email_unique'";
    assert_eq!(rows(&db, sql), "0");
}

#[test]
fn row_number_counts_the_rows() {
    let db = users();
    // The results are those of PostgreSQL 17.6.
    for (sql, expected) in [
        (
            "SELECT id, row_number() OVER (ORDER BY id DESC) FROM users ORDER BY id",
            "1|4, 2|3, 3|2, 4|1",
        ),
        (
            "SELECT id, row_number() OVER (PARTITION BY age IS NULL ORDER BY id) AS n FROM users ORDER BY id",
            "1|1, 2|2, 3|1, 4|2",
        ),
        (
            "SELECT name FROM (SELECT name, row_number() OVER (PARTITION BY age IS NULL ORDER BY id) AS n FROM users) AS t WHERE n = 1 ORDER BY name",
            "ann, cat",
        ),
        (
            "SELECT id, row_number() OVER (ORDER BY name) AS n FROM users ORDER BY n DESC",
            "4|4, 3|3, 2|2, 1|1",
        ),
        (
            "SELECT id, row_number() OVER (ORDER BY id DESC) AS n FROM users ORDER BY id LIMIT 2 OFFSET 1",
            "2|3, 3|2",
        ),
        (
            "SELECT id, row_number() OVER (ORDER BY id DESC) AS n FROM users ORDER BY 2 LIMIT 1",
            "4|1",
        ),
        (
            "SELECT row_number() OVER (ORDER BY id), row_number() OVER (ORDER BY id DESC) FROM users ORDER BY id",
            "1|4, 2|3, 3|2, 4|1",
        ),
        (
            "SELECT age IS NULL, count(*), row_number() OVER (ORDER BY count(*), age IS NULL) FROM users GROUP BY age IS NULL ORDER BY 1",
            "false|2|1, true|2|2",
        ),
        (
            "SELECT id, row_number() OVER (ORDER BY id) FROM users WHERE id > 2 ORDER BY id",
            "3|1, 4|2",
        ),
        (
            "SELECT count(*) FROM (SELECT row_number() OVER () FROM users) AS t",
            "4",
        ),
        ("SELECT row_number() OVER ()", "1"),
        (
            "SELECT id, (SELECT n FROM (SELECT v.id, row_number() OVER (ORDER BY v.id DESC) AS n FROM users v) AS t WHERE t.id = u.id) FROM users u ORDER BY id",
            "1|4, 2|3, 3|2, 4|1",
        ),
        (
            "SELECT id FROM users u WHERE EXISTS (SELECT row_number() OVER (ORDER BY v.id) FROM users v WHERE v.id = u.id AND v.age = 25)",
            "2",
        ),
        (
            "SELECT a.id, b.id, row_number() OVER (PARTITION BY a.id ORDER BY b.id DESC) FROM users a JOIN users b ON b.id < a.id ORDER BY a.id, b.id",
            "2|1|1, 3|1|2, 3|2|1, 4|1|3, 4|2|2, 4|3|1",
        ),
        (
            "SELECT DISTINCT ON (age IS NULL) id, row_number() OVER (ORDER BY id DESC) FROM users ORDER BY age IS NULL, id",
            "1|4, 3|2",
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "SELECT DISTINCT row_number() OVER () FROM users",
            "DISTINCT with row_number()",
        ),
        (
            "SELECT id FROM users WHERE row_number() OVER () = 1",
            "not a whole column",
        ),
        (
            "SELECT row_number() OVER () + 1 FROM users",
            "not a whole column",
        ),
        ("SELECT rank() OVER () FROM users", "function rank"),
        ("SELECT row_number() FROM users", "without OVER"),
        (
            "SELECT row_number() OVER (ORDER BY id ROWS UNBOUNDED PRECEDING) FROM users",
            "row_number",
        ),
        (
            "SELECT id, row_number() OVER () AS n FROM users GROUP BY n",
            "GROUP BY",
        ),
        (
            "DELETE FROM users RETURNING row_number() OVER ()",
            "RETURNING",
        ),
        (
            "CREATE TABLE d (a INT DEFAULT (row_number() OVER ()))",
            "not a whole column",
        ),
    ] {
        let error = error(&db, sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(rows(&db, "SELECT count(*) FROM users"), "4");
}

#[test]
fn row_number_reads_all_rows_before_a_limit() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (id INT PRIMARY KEY, a INT)").unwrap();
    run(&db, "INSERT INTO t SELECT generate_series, 5000 - generate_series FROM generate_series(1, 5000)").unwrap();
    // More rows than are sorted at once with a limit, and in the order of the primary key.
    let sql = "SELECT id, row_number() OVER (ORDER BY a) FROM t ORDER BY id LIMIT 2";
    assert_eq!(rows(&db, sql), "1|5000, 2|4999");
    let sql = "SELECT id, row_number() OVER (ORDER BY a) AS n FROM t ORDER BY n LIMIT 2 OFFSET 1";
    assert_eq!(rows(&db, sql), "4999|2, 4998|3");
}

#[test]
fn jdbc_can_read_the_columns_of_indexes() {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (a INT, b INT, c TEXT, PRIMARY KEY (b, a))",
        "CREATE INDEX by_c ON t ((lower(c)), a DESC)",
    ] {
        run(&db, sql).unwrap();
    }
    // As JDBC does it: `_pg_expandarray` in the select list, and its fields around that.
    let sql = "SELECT name, position, pg_get_indexdef(oid, position, false), (keys).x, (keys).n FROM (
                   SELECT ci.oid, ci.relname AS name, information_schema._pg_expandarray(i.indkey) AS keys,
                          (information_schema._pg_expandarray(i.indkey)).n AS position
                   FROM pg_index i JOIN pg_class ci ON ci.oid = i.indexrelid
               ) AS t ORDER BY name, position";
    assert_eq!(
        rows(&db, sql),
        "by_c|1|lower(c)|0|1, by_c|2|a|1|2, t_pkey|1|b|2|1, t_pkey|2|a|1|2"
    );
    let sql = "SELECT pg_get_indexdef(oid, 3, false) = '' FROM pg_class WHERE relname = 't_pkey'";
    assert_eq!(rows(&db, sql), "true");
    let sql = "SELECT (current_schemas(true))[1], (current_schemas(true))[2]";
    assert_eq!(rows(&db, sql), "pg_catalog|public");
}
