//! COPY ... FROM STDIN: adds the rows that a client sends as plain text, without a statement
//! for each of them. This is also how `pg_dump` writes them.
//!
//! In the text format, there is a tab between columns, `\N` is NULL, and special characters
//! are written with a backslash. In CSV, a text can be in quotes, and nothing is NULL.

use std::collections::BTreeSet;

use super::{
    check::Checks,
    execute::{Given, change, triggers::Firing},
    expression::read_text,
    prepared::Known,
};
use crate::{
    Error, Result,
    btree::WriteTxn,
    relational::{Defaults, Event, Table, Value, rows},
    store::PageStore,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Copy {
    pub table: String,
    /// Empty for all.
    pub columns: Vec<String>,
    pub format: Format,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Format {
    pub is_csv: bool,
    pub delimiter: u8,
    /// Stands for NULL, but not in quotes.
    pub null: String,
    /// The first line has the names of the columns. They are not checked.
    pub has_header: bool,
    /// Only in CSV, like `escape`, which is before a quote inside of quotes.
    pub quote: u8,
    pub escape: u8,
}

impl Copy {
    pub fn positions(&self, table: &Table) -> Result<Vec<usize>> {
        match self.columns.is_empty() {
            true => Ok((0..table.visible_columns().len()).collect()),
            false => table.positions(&self.columns),
        }
    }
}

/// Most memory for what a transaction has changed, as all of it stays there until the commit.
/// Short rows with several indexes need many times the size of their text.
const MAX_CHANGED: usize = 512 << 20;

/// Adds all rows of `data`, and returns how many these are.
pub async fn run<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    copy: &Copy,
    data: &[u8],
    known: &Known,
    given: Given<'_>,
) -> Result<u64> {
    run_limited(txn, copy, data, known, given, MAX_CHANGED).await
}

async fn run_limited<S: PageStore>(
    txn: &mut WriteTxn<'_, S>,
    copy: &Copy,
    data: &[u8],
    known: &Known,
    given: Given<'_>,
    max_changed: usize,
) -> Result<u64> {
    let table = known.table(txn, &copy.table).await?;
    let positions = copy.positions(&table)?;
    let now = txn.started().into();
    let defaults = Defaults::new(&table, now);
    let checks = Checks::new(txn, &table, known)?;
    let mut parents = Vec::new();
    for foreign_key in &table.foreign_keys {
        let parent = known.table(txn, &foreign_key.parent).await?;
        parents.push((foreign_key, parent, BTreeSet::new()));
    }

    let mut firing = Firing::new(known, given);
    let triggers = firing.begin(txn, &table, Event::Insert, &[]).await?;
    let mut records = Records::new(data, &copy.format);
    let mut fields = Vec::new();
    let mut count = 0;
    while records.next(&mut fields)? {
        let line = records.start_line;
        let in_line = |error| in_line(line, error);
        if fields.len() != positions.len() {
            return Err(in_line(Error::WrongValueCount {
                expected: positions.len(),
                found: fields.len(),
            }));
        }
        let mut row = defaults.row(&positions)?;
        for (position, field) in positions.iter().zip(fields.drain(..)) {
            row[*position] = match field {
                Some(text) => read_text(text, &table.columns[*position]).map_err(in_line)?,
                None => Value::Null,
            };
        }
        let row = change::before_insert(txn, &firing, &triggers, row).await;
        let Some(row) = row.map_err(in_line)? else {
            continue;
        };
        let row = rows::insert(txn, &table, row).await.map_err(in_line)?;
        checks.row(&row).map_err(in_line)?;
        firing
            .changed(&triggers, None, Some(&row))
            .map_err(in_line)?;
        for (foreign_key, parent, keys) in &mut parents {
            rows::add_parent_key(&table, foreign_key, parent, &row, keys)?;
        }
        if txn.changed_bytes() > max_changed {
            return Err(Error::TransactionTooLarge);
        }
        count += 1;
    }
    // After all rows, as they can refer to each other.
    for (foreign_key, parent, keys) in parents {
        rows::check_parent_keys(txn, foreign_key, &parent, keys).await?;
    }
    firing.end(triggers);
    firing.finish(txn).await?;
    Ok(count)
}

fn in_line(line: u64, error: Error) -> Error {
    match error {
        // The line has nothing to do with it.
        Error::Canceled(_) => error,
        error => Error::InCopy {
            line,
            error: Box::new(error),
        },
    }
}

/// The error is what is wrong with the data.
type Read<T> = std::result::Result<T, &'static str>;

/// A column of a line, or `None` for NULL.
type Field = Option<String>;

struct Records<'a> {
    data: &'a [u8],
    format: &'a Format,
    position: usize,
    /// Counted from 1.
    line: u64,
    /// Where the last record started, as one can have several lines.
    start_line: u64,
}

impl<'a> Records<'a> {
    fn new(data: &'a [u8], format: &'a Format) -> Self {
        Self {
            data,
            format,
            position: 0,
            line: 1,
            start_line: 1,
        }
    }

    /// Puts the columns of the next record into `fields`. Returns false at the end.
    fn next(&mut self, fields: &mut Vec<Field>) -> Result<bool> {
        if self.position == 0 && self.format.has_header && !self.read(fields)? {
            return Ok(false);
        }
        self.read(fields)
    }

    fn read(&mut self, fields: &mut Vec<Field>) -> Result<bool> {
        fields.clear();
        self.start_line = self.line;
        let rest = &self.data[self.position..];
        // A line with only this is the end. Some clients send it, but it is not needed.
        let is_end = |rest: &[u8]| matches!(rest, [] | [b'\n', ..] | [b'\r', b'\n', ..]);
        if rest.is_empty() || rest.strip_prefix(b"\\.").is_some_and(is_end) {
            return Ok(false);
        }
        let result = match self.format.is_csv {
            true => self.read_csv(fields),
            false => self.read_text(fields),
        };
        result.map_err(|reason| {
            in_line(
                self.start_line,
                Error::InvalidQuery(format!("invalid COPY data: {reason}")),
            )
        })?;
        Ok(true)
    }

    fn take(&mut self) -> Option<u8> {
        let byte = self.data.get(self.position)?;
        self.position += 1;
        self.line += u64::from(*byte == b'\n');
        Some(*byte)
    }

    /// Removes the next byte if it is the one.
    fn take_if(&mut self, wanted: impl Fn(u8) -> bool) -> Option<u8> {
        let next = self.data.get(self.position).copied();
        next.filter(|byte| wanted(*byte))?;
        self.take()
    }

    /// Returns whether the line ends with this byte, and removes the rest of its end.
    fn ends_line(&mut self, byte: u8) -> Read<bool> {
        match byte {
            b'\n' => Ok(true),
            b'\r' if self.take_if(|next| next == b'\n').is_some() => Ok(true),
            b'\r' => Err("a carriage return must be written as \\r, or be in quotes in CSV"),
            _ => Ok(false),
        }
    }

    fn read_text(&mut self, fields: &mut Vec<Field>) -> Read<()> {
        loop {
            let start = self.position;
            let mut field = Vec::new();
            let is_last = loop {
                let end = self.position;
                let Some(byte) = self.take() else {
                    break (end, true);
                };
                if byte == b'\\' {
                    self.read_escaped(&mut field);
                } else if byte == self.format.delimiter {
                    break (end, false);
                } else if self.ends_line(byte)? {
                    break (end, true);
                } else {
                    field.push(byte);
                }
            };
            let (end, is_last) = is_last;
            // As it is written: `\\N` is a text.
            let is_null = self.data[start..end] == *self.format.null.as_bytes();
            fields.push(match is_null {
                true => None,
                false => Some(text(field)?),
            });
            if is_last {
                return Ok(());
            }
        }
    }

    /// Reads what comes after a backslash.
    fn read_escaped(&mut self, field: &mut Vec<u8>) {
        let is_octal = |byte| matches!(byte, b'0'..=b'7');
        let is_hex = |byte: u8| byte.is_ascii_hexdigit();
        let digit = |byte: u8| char::from(byte).to_digit(16).unwrap_or(0) as u8;
        field.push(match self.take() {
            None => b'\\',
            Some(b'b') => 8,
            Some(b'f') => 12,
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'v') => 11,
            Some(first) if is_octal(first) => {
                let mut value = digit(first);
                for _ in 0..2 {
                    if let Some(next) = self.take_if(is_octal) {
                        value = value.wrapping_mul(8) | digit(next);
                    }
                }
                value
            }
            Some(b'x') => match self.take_if(is_hex) {
                Some(high) => match self.take_if(is_hex) {
                    Some(low) => digit(high) << 4 | digit(low),
                    None => digit(high),
                },
                None => b'x',
            },
            // Also a line break or the delimiter.
            Some(other) => other,
        });
    }

    fn read_csv(&mut self, fields: &mut Vec<Field>) -> Read<()> {
        let (quote, escape) = (self.format.quote, self.format.escape);
        loop {
            let mut field = Vec::new();
            let (mut in_quotes, mut had_quotes) = (false, false);
            let is_last = loop {
                let Some(byte) = self.take() else {
                    if in_quotes {
                        return Err("a quote has no end");
                    }
                    break true;
                };
                if in_quotes {
                    if byte == escape
                        && let Some(next) = self.take_if(|next| next == quote || next == escape)
                    {
                        field.push(next);
                    } else if byte == quote {
                        in_quotes = false;
                    } else {
                        field.push(byte);
                    }
                } else if byte == quote {
                    (in_quotes, had_quotes) = (true, true);
                } else if byte == self.format.delimiter {
                    break false;
                } else if self.ends_line(byte)? {
                    break true;
                } else {
                    field.push(byte);
                }
            };
            let is_null = !had_quotes && field == self.format.null.as_bytes();
            fields.push(match is_null {
                true => None,
                false => Some(text(field)?),
            });
            if is_last {
                return Ok(());
            }
        }
    }
}

fn text(bytes: Vec<u8>) -> Read<String> {
    let text = String::from_utf8(bytes).map_err(|_| "text is not valid UTF-8")?;
    match text.contains('\0') {
        true => Err("a text cannot have a zero byte"),
        false => Ok(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: Format = Format {
        is_csv: false,
        delimiter: b'\t',
        null: String::new(),
        has_header: false,
        quote: b'"',
        escape: b'"',
    };

    fn read(data: &[u8], format: &Format) -> Result<Vec<Vec<Field>>> {
        let mut records = Records::new(data, format);
        let (mut all, mut fields) = (Vec::new(), Vec::new());
        while records.next(&mut fields)? {
            all.push(fields.clone());
        }
        Ok(all)
    }

    /// Shows NULL as `~`, and puts `|` between columns and `/` between records.
    fn show(data: &str, format: &Format) -> String {
        let show = |record: Vec<Field>| {
            let fields = record.into_iter();
            let fields = fields.map(|field| field.unwrap_or_else(|| "~".into()));
            fields.collect::<Vec<_>>().join("|")
        };
        let records =
            read(data.as_bytes(), format).unwrap_or_else(|error| panic!("{data}: {error}"));
        records.into_iter().map(show).collect::<Vec<_>>().join("/")
    }

    #[test]
    fn text_is_read_like_in_postgres() {
        let format = Format {
            null: "\\N".into(),
            ..TEXT
        };
        for (data, expected) in [
            ("", ""),
            ("a\tb\n", "a|b"),
            ("a\tb\nc\t", "a|b/c|"),
            ("a\r\nb\r\n", "a/b"),
            ("\\N\t\\\\N\tN\t\\N\n", "~|\\N|N|~"),
            ("\\N1\n", "N1"),
            ("\n\n", "/"),
            ("a\\tb\\nc\\\\d\\be\n", "a\tb\nc\\d\u{8}e"),
            ("a\\\tb\\\nc\n", "a\tb\nc"),
            ("\\101\\x42\\x4g\\7a\\xg\\q\n", "AB\u{4}g\u{7}axgq"),
            ("\\303\\251\n", "é"),
            ("a\n\\.\nb\n", "a"),
            ("a\n\\.", "a"),
            ("\\.a\n", ".a"),
            ("a\\", "a\\"),
            ("\"a\"\t'b'\n", "\"a\"|'b'"),
        ] {
            assert_eq!(show(data, &format), expected, "{data:?}");
        }
        for data in [&b"a\rb\n"[..], b"\xff\n", b"\\377\n", b"\\0\n"] {
            assert!(read(data, &format).is_err(), "{data:?}");
        }
    }

    #[test]
    fn csv_is_read_like_in_postgres() {
        let format = Format {
            is_csv: true,
            delimiter: b',',
            ..TEXT
        };
        for (data, expected) in [
            ("a,b\n", "a|b"),
            ("a,,\"\"\n", "a|~|"),
            ("\"a,\"\"b\"\"\nc\",d\r\ne,f", "a,\"b\"\nc|d/e|f"),
            ("a\"b,c\"d\n", "ab,cd"),
            (" a , b \n", " a | b "),
            ("a\\nb\n", "a\\nb"),
            ("\"\\.\"\na\n\\.\nb\n", "\\./a"),
        ] {
            assert_eq!(show(data, &format), expected, "{data:?}");
        }
        let other = Format {
            delimiter: b';',
            null: "NULL".into(),
            has_header: true,
            quote: b'\'',
            escape: b'\\',
            ..format.clone()
        };
        let data = "id;'na\nme'\nNULL;'NULL'\n;'it\\'s \\\\ \\n'\n";
        assert_eq!(show(data, &other), "~|NULL/|it's \\ \\n");
        for data in ["\"a", "a\rb"] {
            assert!(read(data.as_bytes(), &format).is_err(), "{data:?}");
        }
        let error = read(b"\"a\n\n\",b\nc,\"d", &format)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("line 4: "), "{error}");
    }

    #[test]
    fn long_texts_stay_whole() {
        let value = "ស\\\t\"".repeat(10_000);
        let written = value.replace('\\', "\\\\").replace('\t', "\\\t");
        assert_eq!(show(&written, &TEXT), value);
    }

    #[test]
    fn too_many_changes_fail() {
        let database = crate::Database::new(crate::store::MemoryStore::new());
        crate::test_util::run(async {
            let sql = "CREATE TABLE t (id INT PRIMARY KEY)";
            database
                .execute(crate::store::MAIN_BRANCH, sql, &[])
                .await
                .unwrap();
            let mut txn = database.write(crate::store::MAIN_BRANCH).await.unwrap();
            let copy = Copy {
                table: "t".into(),
                columns: Vec::new(),
                format: TEXT,
            };
            let rows = |ids: std::ops::Range<u32>| {
                let rows: String = ids.map(|id| format!("{id}\n")).collect();
                rows.into_bytes()
            };
            let known = Known::default();
            let limit = 1 << 20;
            let given = Given {
                parameters: &[],
                variables: None,
                session: &Default::default(),
                messages: &Default::default(),
                depth: 0,
            };
            let few = rows(0..1_000);
            let count = run_limited(&mut txn, &copy, &few, &known, given, limit).await;
            assert_eq!(count.unwrap(), 1_000);
            let many = rows(1_000..1_000_000);
            let error = run_limited(&mut txn, &copy, &many, &known, given, limit).await;
            assert!(matches!(error, Err(Error::TransactionTooLarge)));
        });
    }
}
