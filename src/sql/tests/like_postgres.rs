//! What the functions return, next to what PostgreSQL 17.12 returned for the same expression.
//!
//! `postgres17.tsv` has an expression, a tab and the answer of PostgreSQL in each line. It
//! was recorded with the time zone UTC:
//!
//! ```text
//! psql --csv -t -c "SET timezone = 'UTC'" -c "SELECT <expression>"
//! ```
//!
//! A new function gets its lines the same way, from a PostgreSQL that runs.

use super::*;

/// Where the answer is another one on purpose, and why.
const DIFFERENT: [(&str, &str); 4] = [
    ("pow(2, 0.5)", "power of a decimal is a real here"),
    ("mod(10, 0.3)", "a number with a point is a real here"),
    ("greatest('a', 'B')", "texts are sorted by their bytes here"),
    (
        "to_timestamp(0.0000005)",
        "half a microsecond goes away from zero here",
    ),
];

#[test]
fn functions_answer_as_postgresql_17_does() {
    let db = Database::new(MemoryStore::new());
    let mut wrong = Vec::new();
    for line in include_str!("postgres17.tsv").lines() {
        let (expression, expected) = line.split_once('\t').unwrap();
        let found = match run(&db, &format!("SELECT {expression}")) {
            Ok(_) => rows(&db, &format!("SELECT {expression}")),
            Err(error) => format!("error: {error}"),
        };
        // A real is written as 2.0 here and as 2 there, -0.0 is 0 there, and true is t.
        let as_number = |text: &str| text.parse::<f64>().ok();
        let is_same = found == expected
            || as_number(&found).is_some() && as_number(&found) == as_number(expected)
            || (found.as_str(), expected) == ("true", "t")
            || (found.as_str(), expected) == ("false", "f");
        let is_known = DIFFERENT.iter().any(|(known, _)| *known == expression);
        if is_same == is_known {
            wrong.push(format!(
                "{expression}\n    PostgreSQL: {expected}\n    here: {found}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
