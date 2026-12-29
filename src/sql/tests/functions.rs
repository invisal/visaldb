//! The functions for numbers, for the parts of a time and for texts, through SQL: what type
//! each one gives, and that an index, a check and a view can have them. What each returns for
//! each value is tested in `scalar.rs` and `text.rs`.

use super::*;

fn with_rows() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, price DECIMAL(10,2), r REAL, name TEXT, \
         at TIMESTAMPTZ, d DATE)",
        "INSERT INTO t VALUES \
         (1, 12.345, 2.5, 'ada lovelace', '2026-12-29 14:05:09.5+00', '2024-03-03'), \
         (2, -7.5, -1.5, 'bob', '2021-01-03 00:00:00+00', '2021-01-03'), \
         (3, NULL, NULL, NULL, NULL, NULL)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    db
}

#[test]
fn a_number_in_the_statement_is_rounded_as_a_decimal() {
    let db = with_rows();
    // A half goes away from zero for a decimal, and to the even number for a real.
    let sql = "SELECT round(2.5), round(-2.5), round(1.567, 2), trunc(1.99), floor(-1.5), \
               ceil(1.2), ceiling(1.2), round(2.5::real), round(7)";
    assert_eq!(rows(&db, sql), "3|-3|1.57|1|-2|2|2|2.0|7.0");
    let sql = "SELECT id, round(price), round(price, 1), floor(price), ceil(r), round(r), \
               round(price, id) FROM t ORDER BY id";
    assert_eq!(
        rows(&db, sql),
        "1|12|12.4|12|3.0|2.0|12.4, 2|-8|-7.5|-8|-1.0|-2.0|-7.50, 3|NULL|NULL|NULL|NULL|NULL|NULL"
    );
    let sql = "SELECT power(2, 10), pow(2.5, 2), sqrt(16), mod(7, 3)";
    assert_eq!(rows(&db, sql), "1024.0|6.25|4.0|1");
    let sql = "SELECT greatest(1, 2.5, NULL), least('b', 'a'), greatest(id, 2), least(d, d) \
               FROM t WHERE id = 1";
    assert_eq!(rows(&db, sql), "2.5|a|2|2024-03-03");
}

#[test]
fn a_time_has_parts_and_becomes_a_text() {
    let db = with_rows();
    let sql = "SELECT extract(year FROM at), extract(dow FROM at), extract(epoch FROM at), \
               EXTRACT(SECOND FROM at), date_part('week', d), extract(hour FROM d) \
               FROM t ORDER BY id";
    assert_eq!(
        rows(&db, sql),
        "2026|2|1798553109.500000|9.500000|9.0|0, 2021|0|1609632000.000000|0.000000|53.0|0, \
         NULL|NULL|NULL|NULL|NULL|NULL"
    );
    let sql = "SELECT to_char(at, 'YYYY-MM-DD HH24:MI:SS TZ'), to_char(d, 'FMDay, FMDD Mon YYYY') \
               FROM t WHERE id = 1";
    assert_eq!(rows(&db, sql), "2026-12-29 14:05:09 UTC|Sunday, 3 Mar 2024");
    // A text in the statement is read as a time.
    let sql = "SELECT extract(year FROM '2020-05-05'), to_timestamp(0), to_timestamp(1.5)";
    assert_eq!(
        rows(&db, sql),
        "2020|1970-01-01 00:00:00+00|1970-01-01 00:00:01.5+00"
    );
}

#[test]
fn texts_have_more_functions() {
    let db = with_rows();
    let sql = "SELECT md5('abc'), split_part('a,b,c', ',', 2), lpad('7', 3, '0'), \
               rpad('a', 3, '-') || '|', initcap(name), reverse(name), repeat('ab', 2) \
               FROM t WHERE id = 1";
    assert_eq!(
        rows(&db, sql),
        "900150983cd24fb0d6963f7d28e17f72|b|007|a--||Ada Lovelace|ecalevol ada|abab"
    );
}

#[test]
fn what_a_function_cannot_take_is_refused() {
    let db = with_rows();
    let cases = [
        ("SELECT round('a')", "cannot calculate with TEXT"),
        (
            "SELECT round(1, 2, 3)",
            "round has the wrong number of arguments",
        ),
        (
            "SELECT round(1.5, 1.5)",
            "how many digits to round to must be an integer",
        ),
        (
            "SELECT sqrt(-1)",
            "cannot take the square root of a negative number",
        ),
        ("SELECT to_char(12.5, '999')", "to_char of a number"),
        (
            "SELECT extract(fortnight FROM at) FROM t",
            "EXTRACT of fortnight",
        ),
        (
            "SELECT date_part(name, at) FROM t",
            "date_part needs a part",
        ),
        (
            "SELECT extract(year FROM id) FROM t",
            "a part of a time needs a time, not INTEGER",
        ),
        (
            "SELECT floor(at) FROM t",
            "cannot calculate with TIMESTAMPTZ",
        ),
        (
            "SELECT greatest(1, 'a')",
            "GREATEST cannot be both INTEGER and TEXT",
        ),
        ("SELECT split_part('a', ',', 0)", "must not be 0"),
        (
            "SELECT random(1)",
            "random has the wrong number of arguments",
        ),
    ];
    for (sql, expected) in cases {
        let error = run(&db, sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn a_random_number_is_new_for_each_row_and_cannot_be_in_an_index() {
    let db = with_rows();
    assert_eq!(rows(&db, "SELECT random() >= 0 AND random() < 1"), "true");
    let sql = "SELECT count(DISTINCT random()) FROM generate_series(1, 50) AS g(i)";
    assert_eq!(rows(&db, sql), "50");
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM (SELECT id FROM t ORDER BY random()) AS x"
        ),
        "3"
    );
    let error = run(&db, "CREATE INDEX t_r ON t ((random()))").unwrap_err();
    assert!(error.to_string().contains("random value"), "{error}");
}

#[test]
fn an_index_a_check_and_a_view_can_have_them() {
    let db = with_rows();
    for sql in [
        "CREATE INDEX t_year ON t ((extract(year FROM at)))",
        "CREATE INDEX t_many ON t ((round(price)), (to_char(at, 'YYYY-MM')), (md5(name)))",
        "ALTER TABLE t ADD CONSTRAINT near CHECK (round(price) > -100)",
        "CREATE VIEW v AS SELECT id, round(price, 1) AS p, date_part('year', at) AS y FROM t",
        "UPDATE t SET price = price + 1, at = to_timestamp(0) WHERE id = 2",
        "DELETE FROM t WHERE id = 3",
        // Enough rows in another year that the index is worth reading.
        "INSERT INTO t SELECT i, 1, 1, 'n' || i, to_timestamp(946684800 + i), NULL \
         FROM generate_series(10, 500) AS g(i)",
    ] {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let plan = rows(
        &db,
        "EXPLAIN SELECT id FROM t WHERE extract(year FROM at) = 1970",
    );
    assert!(plan.contains("index t_year"), "{plan}");
    assert_eq!(
        rows(&db, "SELECT id FROM t WHERE extract(year FROM at) = 1970"),
        "2"
    );
    assert_eq!(
        rows(&db, "SELECT id FROM t WHERE extract(year FROM at) = 2021"),
        ""
    );
    assert_eq!(
        rows(
            &db,
            "SELECT id FROM t WHERE md5(name) = md5('bob') AND round(price) = -7 \
                           AND to_char(at, 'YYYY-MM') = '1970-01'"
        ),
        "2"
    );
    assert_eq!(
        rows(&db, "SELECT * FROM v WHERE id < 10 ORDER BY id"),
        "1|12.4|2026.0, 2|-6.5|1970.0"
    );
    let error = run(&db, "UPDATE t SET price = -500 WHERE id = 1").unwrap_err();
    assert!(error.to_string().contains("near"), "{error}");
    check_integrity(&db);
}
