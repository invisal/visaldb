//! Full-text search: `to_tsvector`, `to_tsquery`, `@@`, and the index that finds rows by their
//! words. The expected results of the functions are what PostgreSQL 17 returns.

use super::*;
use crate::test_util::{Random, for_long, with_seed};

/// Some documents. The first table has a full-text index, the second one has the same rows
/// and none.
fn library() -> Db {
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TABLE docs (id INT PRIMARY KEY, title TEXT, body TEXT)",
        "CREATE TABLE plain (id INT PRIMARY KEY, title TEXT, body TEXT)",
        "CREATE INDEX docs_body ON docs USING gin (to_tsvector('english', body))",
    ] {
        run(&db, sql).unwrap();
    }
    // The other rows make reading all of the table cost more than the index does.
    let filler: Vec<_> = (100..600)
        .map(|id| format!("({id}, 'x', 'filler text number {id}')"))
        .collect();
    let filler = filler.join(", ");
    for table in ["docs", "plain"] {
        let insert = format!(
            "INSERT INTO {table} VALUES
                 (1, 'Cats', 'The fat cat sat on the mat'),
                 (2, 'Rats', 'A fat rat ate the cats'),
                 (3, 'Dogs', 'Dogs are running in the park'),
                 (4, 'Nothing', NULL),
                 (5, 'Empty', ''),
                 (6, 'Mats', 'One mat, two mats, three mats: a catalog of mats'),
                 {filler}"
        );
        run(&db, &insert).unwrap();
    }
    db
}

/// Returns the IDs of the documents whose body matches, without the rows that only fill the
/// table, after checking that the table without an index has the same.
fn found(db: &Db, query: &str) -> String {
    let condition = format!("to_tsvector('english', body) @@ {query}");
    let with_index = format!("SELECT id FROM docs WHERE {condition} ORDER BY id");
    let plan = rows(db, &format!("EXPLAIN {with_index}"));
    let expected = rows(
        db,
        &format!("SELECT id FROM plain WHERE {condition} ORDER BY id"),
    );
    assert_eq!(rows(db, &with_index), expected, "{query}, with {plan}");
    let few = expected.split(", ").filter(|id| id.len() < 3);
    few.collect::<Vec<_>>().join(", ")
}

#[test]
fn a_text_becomes_its_terms() {
    let db = Database::new(MemoryStore::new());
    for (sql, expected) in [
        ("to_tsvector('english', 'The Fat Rats')", "'fat':2 'rat':3"),
        ("to_tsvector('The Fat Rats')", "'fat':2 'rat':3"),
        (
            "to_tsvector('simple', 'The Fat Rats')",
            "'fat':2 'rats':3 'the':1",
        ),
        ("to_tsvector('english'::regconfig, 'running')", "'run':1"),
        ("to_tsvector('pg_catalog.english', 'running')", "'run':1"),
        ("to_tsvector('english', NULL)", "NULL"),
        ("to_tsvector('english', '')", ""),
        ("'b:2 a:1'::tsvector", "'a':1 'b':2"),
        ("to_tsquery('english', 'fat & rats')", "'fat' & 'rat'"),
        ("to_tsquery('fat | !rats:*')", "'fat' | !'rat':*"),
        ("to_tsquery('simple', 'The <-> Rats')", "'the' <-> 'rats'"),
        (
            "plainto_tsquery('english', 'The Fat Rats')",
            "'fat' & 'rat'",
        ),
        (
            "phraseto_tsquery('english', 'fat and the rats')",
            "'fat' <3> 'rat'",
        ),
        (
            "websearch_to_tsquery('english', '\"fat rats\" or cat -dog')",
            "'fat' <-> 'rat' | 'cat' & !'dog'",
        ),
        ("to_tsquery('english', 'the')", ""),
        ("'a & (b | c)'::tsquery", "'a' & ( 'b' | 'c' )"),
        ("CAST('Fat' AS tsquery)", "'Fat'"),
    ] {
        assert_eq!(rows(&db, &format!("SELECT {sql}")), expected, "{sql}");
    }
}

#[test]
fn a_document_matches_a_query_without_an_index() {
    let db = Database::new(MemoryStore::new());
    for (condition, expected) in [
        (
            "to_tsvector('english', 'The fat cats') @@ to_tsquery('english', 'cat')",
            "true",
        ),
        (
            "to_tsvector('english', 'The fat cats') @@ to_tsquery('english', 'cat & dog')",
            "false",
        ),
        (
            "to_tsquery('english', 'cat') @@ to_tsvector('english', 'The fat cats')",
            "true",
        ),
        (
            "to_tsvector('simple', 'The fat cats') @@ to_tsquery('simple', 'cat')",
            "false",
        ),
        ("to_tsvector('fat cats') @@ 'cat'", "true"),
        ("to_tsvector('fat cats') @@ 'cats'", "false"),
        ("to_tsvector('fat cats') @@ 'fat <-> cat'::tsquery", "true"),
        ("'fat:1 cat:3'::tsvector @@ 'fat <-> cat'", "false"),
        (
            "to_tsvector('fat cats') @@ phraseto_tsquery('the fat cat')",
            "true",
        ),
        ("to_tsvector('fat cats') @@ to_tsquery('the')", "false"),
        ("to_tsvector('fat cats') @@ NULL", "NULL"),
        ("to_tsvector(NULL) @@ to_tsquery('cat')", "NULL"),
        ("NOT to_tsvector('fat cats') @@ to_tsquery('dog')", "true"),
    ] {
        assert_eq!(
            rows(&db, &format!("SELECT {condition}")),
            expected,
            "{condition}"
        );
    }
}

#[test]
fn what_is_not_a_document_or_a_query_is_refused() {
    let db = library();
    for (sql, expected) in [
        (
            "SELECT body @@ 'cat' FROM docs",
            "not supported: @@ without to_tsvector(...) for its document",
        ),
        (
            "SELECT ts_rank(body, 'cat') FROM docs",
            "not supported: ts_rank without to_tsvector(...) for its document",
        ),
        (
            "SELECT to_tsvector('german', body) FROM docs",
            "not supported: the text search configuration \"german\", there are simple and english",
        ),
        (
            "SELECT to_tsvector(title, body) FROM docs",
            "not supported: a text search configuration that is not written as a text",
        ),
        (
            "SELECT to_tsvector(id) FROM docs",
            "invalid query: a function of full-text search needs a text, not INTEGER",
        ),
        (
            "SELECT to_tsvector('a', 'b', 'c')",
            "invalid query: to_tsvector has the wrong number of arguments",
        ),
        (
            "SELECT to_tsquery('fat &')",
            "invalid query: syntax error in tsquery \"fat &\"",
        ),
        (
            "SELECT to_tsvector('a') @@ 'fat &'",
            "invalid query: syntax error in tsquery \"fat &\"",
        ),
        (
            "SELECT 'a:x'::tsvector",
            "invalid query: \"a:x\" is not a tsvector",
        ),
        (
            "SELECT to_tsquery('a:B')",
            "not supported: the weight B in a tsquery",
        ),
        (
            "SELECT to_tsvector('a') || to_tsvector('b')",
            "not supported: || for a tsvector or a tsquery",
        ),
        (
            "SELECT setweight(to_tsvector('a'), 'A')",
            "not supported: function setweight",
        ),
        // These work on texts, and a tsvector is one here. PostgreSQL counts the terms.
        (
            "SELECT length(to_tsvector('a b'))",
            "not supported: this function for a tsvector or a tsquery",
        ),
        (
            "SELECT upper('a & b'::tsquery)",
            "not supported: this function for a tsvector or a tsquery",
        ),
        (
            "SELECT * FROM unnest('a:1 b:2'::tsvector)",
            "not supported: unnest of a tsvector",
        ),
        (
            "CREATE INDEX i ON docs USING gin (body)",
            "invalid table: a full-text index needs to_tsvector(...) of a text",
        ),
        (
            "CREATE INDEX i ON docs USING gin (lower(body))",
            "invalid table: a full-text index needs to_tsvector(...) of a text",
        ),
        (
            "CREATE UNIQUE INDEX i ON docs USING gin (to_tsvector('english', body))",
            "not supported: a full-text index that is unique, has a condition or has several columns",
        ),
        (
            "CREATE INDEX i ON docs USING gin (to_tsvector('english', body)) WHERE id > 1",
            "not supported: a full-text index that is unique, has a condition or has several columns",
        ),
        (
            "CREATE INDEX docs_body ON docs USING gin (to_tsvector('simple', body))",
            "index \"docs_body\" already exists",
        ),
        (
            "CREATE INDEX docs_body ON docs (title)",
            "index \"docs_body\" already exists",
        ),
    ] {
        assert_eq!(error(&db, sql), expected, "{sql}");
    }
}

#[test]
fn an_index_finds_the_rows_with_some_words() {
    let db = library();
    for (query, expected) in [
        ("to_tsquery('english', 'cat')", "1, 2"),
        ("to_tsquery('english', 'cats')", "1, 2"),
        ("to_tsquery('english', 'fat & cat')", "1, 2"),
        ("to_tsquery('english', 'fat & mat')", "1"),
        ("to_tsquery('english', 'rat | dog')", "2, 3"),
        ("to_tsquery('english', 'run')", "3"),
        ("to_tsquery('english', 'fat & !rat')", "1"),
        ("to_tsquery('english', '!fat')", "3, 5, 6"),
        ("to_tsquery('english', 'cat:*')", "1, 2, 6"),
        ("to_tsquery('english', 'ca:* | mat')", "1, 2, 6"),
        ("to_tsquery('english', 'fat <-> cat')", "1"),
        ("to_tsquery('english', 'fat <-> rat')", "2"),
        ("to_tsquery('english', 'cat <-> fat')", ""),
        ("to_tsquery('english', 'unicorn')", ""),
        ("to_tsquery('english', 'the')", ""),
        ("plainto_tsquery('english', 'the mats of the catalog')", "6"),
        ("phraseto_tsquery('english', 'sat on the mat')", "1"),
        (
            "websearch_to_tsquery('english', '\"fat rat\" or park')",
            "2, 3",
        ),
        ("websearch_to_tsquery('english', 'fat -rat')", "1"),
        ("'fat & cat'", "1, 2"),
        ("'fat & cats'", ""),
        ("NULL", ""),
    ] {
        assert_eq!(found(&db, query), expected, "{query}");
    }
    check_integrity(&db);
}

#[test]
fn the_planner_uses_the_index_when_it_can() {
    let db = library();
    let plan = |condition: &str| {
        rows(
            &db,
            &format!("EXPLAIN SELECT id FROM docs WHERE {condition}"),
        )
    };
    let by_index = "search docs by full-text index docs_body, about";
    for condition in [
        "to_tsvector('english', body) @@ to_tsquery('english', 'cat')",
        "to_tsvector(body) @@ to_tsquery('cat')",
        "to_tsquery('english', 'cat') @@ to_tsvector('english', body)",
        "to_tsvector('english', body) @@ 'cat'",
        "to_tsvector('english', body) @@ plainto_tsquery('english', 'fat cats')",
        "to_tsvector('english', body) @@ to_tsquery('english', 'cat') AND id > 2",
        "to_tsvector('english', body) @@ to_tsquery('english', 'cat & !dog')",
    ] {
        assert!(plan(condition).contains(by_index), "{}", plan(condition));
    }
    let both = plan("to_tsvector('english', body) @@ to_tsquery('english', 'cat | dog')");
    assert!(both.contains(by_index), "{both}");
    // Of two words that both have to be there, the one that fewer rows have.
    let rare = plan("to_tsvector('english', body) @@ to_tsquery('english', 'filler & cat')");
    assert!(rare.contains("about 2 rows"), "{rare}");
    for condition in [
        // Other documents than those of the index.
        "to_tsvector('simple', body) @@ to_tsquery('simple', 'cat')",
        "to_tsvector('english', title) @@ to_tsquery('english', 'cat')",
        // Most rows match, or any row can.
        "to_tsvector('english', body) @@ to_tsquery('english', '!cat')",
        "to_tsvector('english', body) @@ to_tsquery('english', 'cat | !dog')",
        "NOT to_tsvector('english', body) @@ to_tsquery('english', 'cat')",
    ] {
        assert!(
            plan(condition).contains("read all of docs"),
            "{}",
            plan(condition)
        );
    }
    let never = plan("to_tsvector('english', body) @@ to_tsquery('english', 'the')");
    assert!(never.contains("the condition is never true"), "{never}");
}

#[test]
fn the_index_alone_answers_what_needs_no_phrase() {
    let db = library();
    let read = |query: &str, select: &str| {
        let sql = format!(
            "SELECT {select} FROM docs WHERE to_tsvector('english', body) @@ to_tsquery('english', '{query}')"
        );
        let before = crate::rows_read::rows_read();
        let found = rows(&db, &sql);
        (found, crate::rows_read::rows_read() - before)
    };
    // Counted from the entries, and no row is read.
    for (query, count) in [
        ("cat", "2"),
        ("filler", "500"),
        ("fat & cat", "2"),
        ("fat & !rat", "1"),
        ("cat | dog | filler", "503"),
        ("ma:*", "2"),
        ("filler & !text", "0"),
    ] {
        assert_eq!(read(query, "count(*)"), (count.to_owned(), 0), "{query}");
    }
    // Only the rows that match are read.
    assert_eq!(read("fat & mat", "id"), ("1".to_owned(), 1));
    assert_eq!(
        read("filler & number & (cat | 123)", "id"),
        ("123".to_owned(), 1)
    );
    // A phrase needs the rows that have its terms.
    assert_eq!(read("fat <-> cat", "count(*)"), ("1".to_owned(), 2));
    assert_eq!(
        read("filler <-> text & cat", "count(*)"),
        ("0".to_owned(), 0)
    );
}

#[test]
fn a_row_is_found_once_whatever_its_words() {
    let db = library();
    let all = "to_tsvector('english', body) @@ to_tsquery('english', 'cat | fat | mat | rat')";
    assert_eq!(
        rows(&db, &format!("SELECT count(*) FROM docs WHERE {all}")),
        "3"
    );
    assert_eq!(
        rows(&db, &format!("SELECT id FROM docs WHERE {all} ORDER BY id")),
        "1, 2, 6"
    );
    assert_eq!(
        rows(
            &db,
            &format!("SELECT id FROM docs WHERE {all} ORDER BY id LIMIT 1 OFFSET 1")
        ),
        "2"
    );
    let start = "to_tsvector('english', body) @@ to_tsquery('english', 'ma:* | ca:* | catalog')";
    assert_eq!(
        rows(&db, &format!("SELECT count(*) FROM docs WHERE {start}")),
        "3"
    );
    let either =
        format!("{all} OR to_tsvector('english', body) @@ to_tsquery('english', 'dog | cat')");
    assert_eq!(
        rows(&db, &format!("SELECT count(*) FROM docs WHERE {either}")),
        "4"
    );
    let sum = format!("SELECT sum(id) FROM docs WHERE {all} AND id <> 2");
    assert_eq!(rows(&db, &sum), "7");
}

#[test]
fn the_index_follows_the_rows() {
    let db = library();
    let cat = "to_tsquery('english', 'cat')";
    let unicorn = "to_tsquery('english', 'unicorn')";
    for sql in [
        "INSERT INTO $ VALUES (7, 'New', 'A unicorn and a cat')",
        "UPDATE $ SET body = 'Only unicorns now' WHERE id = 1",
        "UPDATE $ SET body = NULL WHERE id = 2",
        "UPDATE $ SET title = 'Same body' WHERE id = 6",
        "UPDATE $ SET body = 'It is a cat' WHERE id = 4",
        "UPDATE $ SET id = id + 10 WHERE id >= 6",
        "DELETE FROM $ WHERE id = 3",
    ] {
        for table in ["docs", "plain"] {
            run(&db, &sql.replace('$', table)).unwrap();
        }
        check_integrity(&db);
    }
    assert_eq!(found(&db, cat), "4, 17");
    assert_eq!(found(&db, unicorn), "1, 17");
    assert_eq!(found(&db, "to_tsquery('english', 'dog')"), "");
    for table in ["docs", "plain"] {
        // A statement that finds its rows by their words.
        let update = format!(
            "UPDATE {table} SET body = body || ' and a dog'
             WHERE to_tsvector('english', body) @@ to_tsquery('english', 'cat | unicorn')"
        );
        assert_eq!(run(&db, &update).unwrap().changes, 3);
        let delete = format!(
            "DELETE FROM {table} WHERE to_tsvector('english', body) @@ to_tsquery('english', 'mat:*')"
        );
        assert_eq!(run(&db, &delete).unwrap().changes, 1);
    }
    check_integrity(&db);
    assert_eq!(found(&db, "to_tsquery('english', 'dog')"), "1, 4, 17");
    assert_eq!(found(&db, "to_tsquery('english', 'mat')"), "");
}

#[test]
fn an_index_is_filled_and_dropped() {
    let db = library();
    run(&db, "CREATE INDEX ON docs USING gin (to_tsvector('simple', title || ' ' || coalesce(body, '')))").unwrap();
    check_integrity(&db);
    let titles =
        "to_tsvector('simple', title || ' ' || coalesce(body, '')) @@ to_tsquery('simple', $)";
    let by_title = |query: &str| {
        let sql = format!(
            "SELECT id FROM docs WHERE {} ORDER BY id",
            titles.replace('$', query)
        );
        let plan = rows(&db, &format!("EXPLAIN {sql}"));
        assert!(
            plan.contains("by full-text index docs_to_tsvector_idx"),
            "{plan}"
        );
        rows(&db, &sql)
    };
    assert_eq!(by_title("'nothing'"), "4");
    assert_eq!(by_title("'cats'"), "1, 2");
    assert_eq!(by_title("'the & mat'"), "1");

    run(&db, "DROP INDEX docs_body").unwrap();
    check_integrity(&db);
    let plan = rows(
        &db,
        "EXPLAIN SELECT id FROM docs WHERE to_tsvector('english', body) @@ 'cat'",
    );
    assert!(plan.contains("read all of docs"), "{plan}");
    assert_eq!(
        rows(
            &db,
            "SELECT id FROM docs WHERE to_tsvector('english', body) @@ 'cat'"
        ),
        "1, 2"
    );
    assert_eq!(by_title("'cats'"), "1, 2");
    assert_eq!(
        error(&db, "DROP INDEX docs_body"),
        "index \"docs_body\" not found"
    );
    run(&db, "DROP TABLE docs").unwrap();
    check_integrity(&db);
}

#[test]
fn an_index_follows_changes_of_the_table() {
    let db = library();
    run(
        &db,
        "CREATE INDEX docs_title ON docs USING gin (to_tsvector('simple', title))",
    )
    .unwrap();
    for sql in [
        "ALTER TABLE docs ADD COLUMN note TEXT",
        "ALTER TABLE docs RENAME COLUMN body TO content",
        "ALTER TABLE docs ALTER COLUMN content TYPE VARCHAR(100)",
        "ALTER TABLE docs RENAME TO papers",
    ] {
        run(&db, sql).unwrap();
        check_integrity(&db);
    }
    let cats = "SELECT id FROM papers WHERE to_tsvector('english', content) @@ 'cat' ORDER BY id";
    let plan = rows(&db, &format!("EXPLAIN {cats}"));
    assert!(plan.contains("by full-text index docs_body"), "{plan}");
    assert_eq!(rows(&db, cats), "1, 2");
    run(
        &db,
        "INSERT INTO papers VALUES (9, 'Late', 'A late cat', 'x')",
    )
    .unwrap();
    assert_eq!(rows(&db, cats), "1, 2, 9");
    // The index goes with its column.
    run(&db, "ALTER TABLE papers DROP COLUMN content").unwrap();
    check_integrity(&db);
    let titles = "SELECT id FROM papers WHERE to_tsvector('simple', title) @@ 'late'";
    let plan = rows(&db, &format!("EXPLAIN {titles}"));
    assert!(plan.contains("by full-text index docs_title"), "{plan}");
    assert_eq!(rows(&db, titles), "9");
    run(
        &db,
        "CREATE INDEX docs_body ON papers USING gin (to_tsvector('simple', title))",
    )
    .unwrap();
}

#[test]
fn a_query_can_be_a_parameter() {
    let db = library();
    let find = db
        .prepare("SELECT id FROM docs WHERE to_tsvector('english', body) @@ to_tsquery('english', $1) ORDER BY id")
        .unwrap();
    let written = db
        .prepare("SELECT id FROM docs WHERE to_tsvector('english', body) @@ $1 ORDER BY id")
        .unwrap();
    let ids = |prepared, query: &str| {
        let result = wait(db.run(MAIN_BRANCH, prepared, &[Value::Text(query.to_owned())]));
        let rows = result.unwrap().rows;
        rows.iter()
            .map(|row| show(&row[0]))
            .collect::<Vec<_>>()
            .join(", ")
    };
    assert_eq!(ids(&find, "cats"), "1, 2");
    assert_eq!(ids(&find, "fat & mats"), "1");
    assert_eq!(ids(&written, "cat"), "1, 2");
    assert_eq!(ids(&written, "cats"), "");
    let explain = db
        .prepare(
            "EXPLAIN SELECT id FROM docs WHERE to_tsvector('english', body) @@ plainto_tsquery($1)",
        )
        .unwrap();
    let plan = wait(db.run(MAIN_BRANCH, &explain, &[Value::Text("rats".into())])).unwrap();
    let plan = show(&plan.rows[0][0]);
    assert!(plan.contains("by full-text index docs_body"), "{plan}");
}

#[test]
fn the_catalog_shows_the_index() {
    let db = library();
    assert_eq!(
        rows(
            &db,
            "SELECT indexdef FROM pg_indexes WHERE indexname = 'docs_body'"
        ),
        "CREATE INDEX docs_body ON public.docs USING gin (to_tsvector('english', body))"
    );
    let method = "SELECT amname FROM pg_class c JOIN pg_am a ON a.oid = c.relam
                  WHERE c.relname = 'docs_body'";
    assert_eq!(rows(&db, method), "gin");
    let size = rows(
        &db,
        "SELECT pg_relation_size('docs_body') > 0, pg_indexes_size('docs') > 0",
    );
    assert_eq!(size, "true|true");
    // What it shows makes the same index again.
    let definition = rows(
        &db,
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'docs_body'",
    );
    run(&db, "DROP INDEX docs_body").unwrap();
    run(&db, &definition).unwrap();
    assert_eq!(found(&db, "to_tsquery('english', 'run')"), "3");
    check_integrity(&db);
}

#[test]
fn rows_have_a_rank() {
    let db = library();
    let ranked =
        "SELECT id, ts_rank(to_tsvector('english', body), to_tsquery('english', 'mat')) AS rank
                  FROM docs WHERE to_tsvector('english', body) @@ to_tsquery('english', 'mat')
                  ORDER BY rank DESC, id";
    assert_eq!(rows(&db, ranked), "6|0.08654518, 1|0.06079271");
    for (sql, expected) in [
        (
            "ts_rank(to_tsvector('english', 'a fat cat sat on a mat and ate a fat rat'), to_tsquery('english', 'fat & rat'))",
            "0.13493292",
        ),
        (
            "ts_rank(to_tsvector('english', 'a fat cat sat on a mat and ate a fat rat'), to_tsquery('english', 'fat | rat'))",
            "0.0683918",
        ),
        (
            "ts_rank('fat:2,11 cat:3 rat:12'::tsvector, 'fat & rat', 1)",
            "0.058112446",
        ),
        (
            "ts_rank('fat:2,11 cat:3 rat:12'::tsvector, 'fat & rat', 2 | 32)",
            "0.032632433",
        ),
        ("ts_rank(to_tsvector('cats'), to_tsquery('dog'))", "0.0"),
        ("ts_rank(to_tsvector('cats'), to_tsquery('the'))", "0.0"),
        ("ts_rank(to_tsvector(NULL), to_tsquery('dog'))", "NULL"),
    ] {
        assert_eq!(rows(&db, &format!("SELECT {sql}")), expected, "{sql}");
    }
}

#[test]
fn a_headline_shows_where_the_words_are() {
    let db = library();
    let headline = "SELECT ts_headline('english', body, to_tsquery('english', 'cat')) FROM docs WHERE id < 3 ORDER BY id";
    assert_eq!(
        rows(&db, headline),
        "The fat <b>cat</b> sat on the mat, A fat rat ate the <b>cats</b>"
    );
    for (sql, expected) in [
        (
            "ts_headline('The fat cats', to_tsquery('cat'))",
            "The fat <b>cats</b>",
        ),
        (
            "ts_headline('simple', 'The fat cats', 'cat')",
            "The fat cats",
        ),
        (
            "ts_headline('The fat cats', to_tsquery('cat'), 'StartSel=[, StopSel=]')",
            "The fat [cats]",
        ),
        (
            "ts_headline('english', 'The fat cats', plainto_tsquery('fat cat'), 'StartSel=<, StopSel=>')",
            "The <fat> <cats>",
        ),
        (
            "ts_headline('english'::regconfig, 'The fat cats', 'cat')",
            "The fat <b>cats</b>",
        ),
        ("ts_headline(NULL, to_tsquery('cat'))", "NULL"),
    ] {
        assert_eq!(rows(&db, &format!("SELECT {sql}")), expected, "{sql}");
    }
    let wrong = error(&db, "SELECT ts_headline('x', 'cat', 'Colour=red')");
    assert_eq!(wrong, "invalid query: ts_headline has no option \"colour\"");
}

#[test]
fn a_search_works_in_a_join() {
    let db = library();
    run(&db, "CREATE TABLE notes (doc INT, note TEXT)").unwrap();
    run(
        &db,
        "INSERT INTO notes VALUES (1, 'first'), (2, 'second'), (2, 'again'), (3, 'third')",
    )
    .unwrap();
    let sql = "SELECT note FROM notes JOIN docs ON docs.id = notes.doc
               WHERE to_tsvector('english', docs.body) @@ to_tsquery('english', 'fat | cat | rat')
               ORDER BY note";
    assert_eq!(rows(&db, sql), "again, first, second");
    let from_docs = "SELECT docs.id, count(*) FROM docs JOIN notes ON docs.id = notes.doc
                     WHERE to_tsvector('english', body) @@ to_tsquery('english', 'fat | cat | rat')
                     GROUP BY docs.id ORDER BY docs.id";
    assert_eq!(rows(&db, from_docs), "1|1, 2|2");
    let inside = "SELECT title FROM docs WHERE id IN (
                      SELECT id FROM docs WHERE to_tsvector('english', body) @@ 'run'
                  )";
    assert_eq!(rows(&db, inside), "Dogs");
}

#[test]
fn rows_with_the_same_words_do_not_conflict() {
    let db = library();
    let (mut one, mut other) = (db.connect(MAIN_BRANCH), db.connect(MAIN_BRANCH));
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(one.execute(
        "INSERT INTO docs VALUES (10, 'x', 'a fat cat on a mat')",
        &[],
    ))
    .unwrap();
    wait(other.execute(
        "INSERT INTO docs VALUES (11, 'y', 'the fat cat and the mat')",
        &[],
    ))
    .unwrap();
    wait(one.execute("COMMIT", &[])).unwrap();
    assert_eq!(found_only(&db, "'fat & cat'"), "1, 2, 10, 11");

    // But one that searched for a word and then wrote must know of a new row with it.
    wait(one.execute("BEGIN", &[])).unwrap();
    let search = "SELECT count(*) FROM docs WHERE to_tsvector('english', body) @@ 'unicorn'";
    wait(one.execute(search, &[])).unwrap();
    wait(one.execute("INSERT INTO docs VALUES (12, 'z', 'no such animal')", &[])).unwrap();
    wait(other.execute("INSERT INTO docs VALUES (13, 'u', 'a unicorn')", &[])).unwrap();
    let result = wait(one.execute("COMMIT", &[]));
    assert!(matches!(result, Err(Error::Conflict { .. })), "{result:?}");
    // And not of one with other words.
    wait(one.execute("BEGIN", &[])).unwrap();
    wait(one.execute(search, &[])).unwrap();
    wait(one.execute("INSERT INTO docs VALUES (12, 'z', 'no such animal')", &[])).unwrap();
    wait(other.execute("INSERT INTO docs VALUES (14, 'u', 'a horse')", &[])).unwrap();
    wait(one.execute("COMMIT", &[])).unwrap();
    check_integrity(&db);
}

fn found_only(db: &Db, query: &str) -> String {
    let sql =
        format!("SELECT id FROM docs WHERE to_tsvector('english', body) @@ {query} ORDER BY id");
    rows(db, &sql)
}

#[test]
fn other_scripts_and_long_words_are_searched() {
    let db = Database::new(MemoryStore::new());
    run(&db, "CREATE TABLE t (id INT PRIMARY KEY, body TEXT)").unwrap();
    run(
        &db,
        "CREATE INDEX t_body ON t USING gin (to_tsvector('simple', body))",
    )
    .unwrap();
    let long = "x".repeat(300);
    let many = "word ".repeat(20_000);
    let insert = format!(
        "INSERT INTO t VALUES (1, 'Caf\u{e9} M\u{dc}NCHEN \u{4e1c}\u{4eac} \u{43c}\u{43e}\u{441}\u{43a}\u{432}\u{430}'),
             (2, '{long} short'), (3, '{many}end'), (4, 'don''t first_name O\u{2019}Neil')"
    );
    run(&db, &insert).unwrap();
    check_integrity(&db);
    let find = |query: &str| {
        let sql = format!(
            "SELECT id FROM t WHERE to_tsvector('simple', body) @@ plainto_tsquery('simple', '{query}')"
        );
        rows(&db, &sql)
    };
    assert_eq!(find("caf\u{e9}"), "1");
    assert_eq!(find("m\u{fc}nchen"), "1");
    assert_eq!(find("\u{41c}\u{41e}\u{421}\u{41a}\u{412}\u{410}"), "1");
    assert_eq!(find("\u{4eac}"), "1");
    assert_eq!(find("short"), "2");
    // Too long to be a term, in the document and in the query.
    assert_eq!(find(&long), "");
    assert_eq!(find("end word"), "3");
    assert_eq!(find("name"), "4");
    assert_eq!(find("neil don"), "4");
}

const WORDS: [&str; 12] = [
    "cat", "cats", "dog", "running", "runs", "the", "fat", "mat", "catalog", "a", "rat", "dogma",
];

/// Makes the same random changes to a table with a full-text index and to one without, and
/// compares what random queries find in both. Returns how many of the queries used the index.
fn an_index_answers_like_no_index(seed: u64, steps: usize) -> usize {
    let mut random = Random::from_seed(seed);
    let db = Database::new(MemoryStore::new());
    let config = ["english", "simple"][random.below(2)];
    for sql in [
        "CREATE TABLE docs (id INT PRIMARY KEY, body TEXT, n INT)".to_owned(),
        "CREATE TABLE plain (id INT PRIMARY KEY, body TEXT, n INT)".to_owned(),
        format!("CREATE INDEX docs_body ON docs USING gin (to_tsvector('{config}', body))"),
    ] {
        run(&db, &sql).unwrap();
    }
    // Rows without the words, so that the index is often the cheapest way.
    let filler: Vec<_> = (1000..1300)
        .map(|id| format!("({id}, 'zebra {id}', 0)"))
        .collect();
    for table in ["docs", "plain"] {
        run(
            &db,
            &format!("INSERT INTO {table} VALUES {}", filler.join(", ")),
        )
        .unwrap();
    }
    let mut by_index = 0;
    let document = |random: &mut Random| -> String {
        if random.below(12) == 0 {
            return "NULL".to_owned();
        }
        let words = (0..random.below(9)).map(|_| WORDS[random.below(WORDS.len())]);
        format!("'{}'", words.collect::<Vec<_>>().join(" "))
    };
    fn query(random: &mut Random, depth: usize) -> String {
        let word = WORDS[random.below(WORDS.len())];
        match random.below(if depth > 2 { 3 } else { 9 }) {
            0 | 1 => word.to_owned(),
            2 => format!("{}:*", &word[..1 + random.below(word.len())]),
            3 => format!("!{}", query(random, depth + 1)),
            4 | 5 => format!(
                "({} & {})",
                query(random, depth + 1),
                query(random, depth + 1)
            ),
            6 | 7 => format!(
                "({} | {})",
                query(random, depth + 1),
                query(random, depth + 1)
            ),
            _ => {
                let distance = ["<->", "<2>"][random.below(2)];
                format!(
                    "({} {distance} {})",
                    query(random, depth + 1),
                    query(random, depth + 1)
                )
            }
        }
    }
    for step in 0..steps {
        let id = random.below(40);
        let change = match random.below(10) {
            0..=4 => format!(
                "INSERT INTO $ VALUES ({id}, {}, {step}) ON CONFLICT DO NOTHING",
                document(&mut random)
            ),
            5 | 6 => format!(
                "UPDATE $ SET body = {} WHERE id = {id}",
                document(&mut random)
            ),
            7 => format!("UPDATE $ SET id = id + 100 WHERE id = {id}"),
            8 => format!("UPDATE $ SET n = n + 1, body = body || ' fat' WHERE id < {id}"),
            _ => format!(
                "DELETE FROM $ WHERE id BETWEEN {id} AND {}",
                id + random.below(4)
            ),
        };
        for table in ["docs", "plain"] {
            let sql = change.replace('$', table);
            // A new ID can be one that there is already.
            match run(&db, &sql) {
                Ok(_) | Err(Error::DuplicateKey(_)) => {}
                Err(error) => panic!("{sql}: {error}"),
            }
        }
        let wanted = query(&mut random, 0);
        let function = match config {
            "simple" => format!("to_tsquery('simple', '{wanted}')"),
            _ => ["to_tsquery('english', '$')", "'$'::tsquery"][random.below(2)]
                .replace('$', &wanted),
        };
        let condition = format!("to_tsvector('{config}', body) @@ {function}");
        let shape = match random.below(4) {
            0 => "SELECT count(*) FROM $ WHERE #".to_owned(),
            1 => "SELECT id, n FROM $ WHERE # ORDER BY id DESC LIMIT 3 OFFSET 1".to_owned(),
            2 => format!(
                "SELECT id FROM $ WHERE # OR n = {} ORDER BY id",
                random.below(steps)
            ),
            _ => "SELECT id, body FROM $ WHERE # ORDER BY id".to_owned(),
        };
        let select = shape.replace('#', &condition);
        let plan = rows(&db, &format!("EXPLAIN {}", select.replace('$', "docs")));
        by_index += usize::from(plan.contains("by full-text index"));
        let with_index = rows(&db, &select.replace('$', "docs"));
        let without = rows(&db, &select.replace('$', "plain"));
        assert_eq!(with_index, without, "{select} at step {step}, with {plan}");
    }
    check_integrity(&db);
    by_index
}

#[test]
fn an_index_gives_the_rows_that_reading_all_gives() {
    let by_index = (0..40).map(|seed| with_seed(seed, || an_index_answers_like_no_index(seed, 60)));
    let by_index: usize = by_index.sum();
    // Of 2,400 queries. Without this, a planner that never takes the index would pass.
    assert!(by_index > 600, "{by_index}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn an_index_gives_the_rows_that_reading_all_gives_with_new_seeds() {
    for_long(|seed| {
        an_index_answers_like_no_index(seed, 150);
    });
}
