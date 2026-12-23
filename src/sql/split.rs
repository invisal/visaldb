/// Returns where the first statement of `sql` ends, after its semicolon. Returns `None`
/// if there is no semicolon, except in text, names and comments.
///
/// With this, a text with several statements can run one after another. It does not check
/// anything else, so the statement can still be wrong.
pub fn statement_end(sql: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut position = 0;
    while position < bytes.len() {
        let rest = &sql[position..];
        let length = match bytes[position] {
            b';' => return Some(position + 1),
            // In a pair of quotes, '' starts another text right away, which is the same.
            quote @ (b'\'' | b'"' | b'`') => after(&rest[1..], char::from(quote))? + 1,
            // Otherwise it is a name.
            b'[' if is_array(&sql[..position]) => 1,
            b'[' => after(rest, ']')?,
            b'$' if !follows_name(&sql[..position])
                && let Some(quote) = dollar_quote(rest) =>
            {
                2 * quote.len() + rest[quote.len()..].find(quote)?
            }
            b'-' if rest.starts_with("--") => after(rest, '\n')?,
            b'/' if rest.starts_with("/*") => rest[2..].find("*/")? + 4,
            // All special characters are ASCII, so others can be skipped whole.
            _ => rest.chars().next().map_or(1, char::len_utf8),
        };
        position += length;
    }
    None
}

/// Returns whether a `[` after this text starts the values of an `ARRAY[1, 2]`, and not a
/// name.
pub fn is_array(before: &str) -> bool {
    let before = before.trim_end().as_bytes();
    let start = before.len().saturating_sub(5);
    before[start..].eq_ignore_ascii_case(b"array")
}

/// Returns the `$$` or `$name$` that the text starts with, which starts a text up to the same
/// one again. `$1` is a parameter.
fn dollar_quote(text: &str) -> Option<&str> {
    let end = 1 + text[1..].find('$')?;
    let name = &text[1..end];
    let is_name = !name.starts_with(|first: char| first.is_ascii_digit())
        && name
            .chars()
            .all(|each| each.is_alphanumeric() || each == '_');
    is_name.then_some(&text[..=end])
}

/// Returns whether a `$` after this text is a part of a name, such as `a$b`.
fn follows_name(before: &str) -> bool {
    before.ends_with(|last: char| last.is_alphanumeric() || last == '_' || last == '$')
}

fn after(text: &str, end: char) -> Option<usize> {
    text.find(end).map(|position| position + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first_semicolon_outside_of_text() {
        for first in [
            "SELECT 1;",
            ";",
            "SELECT 'a;b', 'it''s;' FROM t;",
            "SELECT \"a;b\", `;`, [;] FROM t;",
            "SELECT 1 -- it's; \n + 2;",
            "SELECT /* ; ' */ 4 / 2 - 1;",
            "SELECT 'សួស្តី;' AS ភាសា;",
            "SELECT a = ANY (ARRAY['];', 'b']);",
            "CREATE FUNCTION f() AS $$ BEGIN a; 'b; $x$ END; $$ LANGUAGE x;",
            "CREATE FUNCTION f() AS $body$ $$;$$ $ ; $body$;",
            "SELECT $1, $2;",
            "SELECT a$b, c$ FROM t;",
        ] {
            let both = format!("{first} SELECT ';' ;");
            assert_eq!(statement_end(&both), Some(first.len()), "{first}");
        }
        for open in [
            "",
            "SELECT 1",
            "SELECT ';",
            "SELECT 1 -- ;",
            "/* ;",
            "[;",
            "''';",
            "$$ ; $x$",
        ] {
            assert_eq!(statement_end(open), None, "{open}");
        }
    }
}
