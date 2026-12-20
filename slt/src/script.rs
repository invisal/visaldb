//! Reads the test files of sqllogictest, as described at
//! <https://www.sqlite.org/sqllogictest/doc/trunk/about.wiki>.

/// The name that `skipif` and `onlyif` can use for us. No file knows it, so we get what is
/// meant for every database.
const NAME: &str = "visaldb";

pub struct Record<'t> {
    pub line: usize,
    pub sql: String,
    pub expected: Expected<'t>,
}

pub enum Expected<'t> {
    Success,
    Error,
    Rows {
        /// A letter for each column: `I` for integers, `R` for reals and `T` for text.
        types: &'t str,
        sort: Sort,
        /// One value on each line, or the number of values and their hash.
        values: Vec<&'t str>,
    },
}

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    None,
    Rows,
    Values,
}

/// Returns the statements and queries that are meant for us.
pub fn parse(text: &str) -> Result<Vec<Record<'_>>, String> {
    let mut records = Vec::new();
    let mut lines = text.lines().map(str::trim_end).enumerate();
    let mut is_skipped = false;
    while let Some((number, line)) = lines.next() {
        // Comments can also follow a command.
        let line = line.split('#').next().unwrap_or_default();
        let words: Vec<_> = line.split_whitespace().collect();
        let expected = match words[..] {
            [] | ["hash-threshold", _] => continue,
            ["skipif", name] => {
                is_skipped |= name == NAME;
                continue;
            }
            ["onlyif", name] => {
                is_skipped |= name != NAME;
                continue;
            }
            ["halt"] if is_skipped => {
                is_skipped = false;
                continue;
            }
            ["halt"] => break,
            ["statement", "ok"] => Expected::Success,
            ["statement", "error"] => Expected::Error,
            ["query", types, ref options @ ..] => Expected::Rows {
                types,
                sort: match options.first() {
                    None | Some(&"nosort") => Sort::None,
                    Some(&"rowsort") => Sort::Rows,
                    Some(&"valuesort") => Sort::Values,
                    Some(other) => return Err(format!("line {}: {other}?", number + 1)),
                },
                values: Vec::new(),
            },
            _ => return Err(format!("line {}: {line}?", number + 1)),
        };
        let mut record = Record {
            line: number + 1,
            sql: String::new(),
            expected,
        };
        let mut has_values = false;
        for (_, line) in lines.by_ref() {
            match &mut record.expected {
                _ if line.is_empty() => break,
                Expected::Rows { values, .. } if has_values => values.push(line),
                _ if line == "----" => has_values = true,
                _ => {
                    record.sql.push_str(line);
                    record.sql.push('\n');
                }
            }
        }
        if !std::mem::take(&mut is_skipped) {
            records.push(record);
        }
    }
    Ok(records)
}
