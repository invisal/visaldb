//! Full-text indexes: which rows have which words.
//!
//! ```text
//! [index ID][term][primary key columns]  -> how often the row has the term
//! [index ID][NULL][primary key columns]  -> how many words the document of the row has
//! ```
//!
//! The document of a row is a text that is calculated from it, such as `title || ' ' || body`.
//! `crate::search` turns it into terms. A row has one entry for each of its terms, so its
//! keys are those of an index on one column that has many values for a row, and its rows
//! are read like those of any other index. A row whose document is NULL has no entries.
//!
//! Every entry is written without reading another one, so two transactions that add rows
//! with the same words do not conflict.
//!
//! The entries of a term are in the order of the primary key. So the rows that match a query
//! such as `a & (b | c) & !d` are found from the entries alone, by going through the entries of
//! its terms together, see `Search::find`. Only a phrase needs the text of the rows, as the
//! entries do not say where a term is.
//!
//! Nothing reads the numbers yet. They are there so that the rank of a row can come from
//! the index one day, without building it again.

use std::{cmp::Ordering, sync::Arc};

use super::{
    Index, Table, UnknownFields, Value,
    fields::{DAMAGED, Fields, Writer, blob},
    key::{encode_value as encode_key_value, skip_value},
    prefix_range,
    table::IndexTexts,
};
use crate::{
    Error, Result,
    btree::{Finder, MAX_KEY_SIZE, Order, Reader},
    search::{Config, Query, RULES, Vector},
    sql,
};

/// When a term has this many times more rows than there are left to check, each of those is
/// looked up in its entries. Otherwise all its entries are read.
const LOOKUP_RATIO: u64 = 8;

/// The primary keys of rows, as they are at the end of an entry, in the order of the tree
/// and each once.
pub type Keys = Vec<Box<[u8]>>;

/// The rows that a part of a query finds.
enum Set {
    Rows(Keys),
    /// All rows of the table but these.
    AllBut(Keys),
}

fn merge(left: Keys, right: Keys, keep: impl Fn(bool, bool) -> bool) -> Keys {
    let mut merged = Vec::new();
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
    loop {
        let order = match (left.peek(), right.peek()) {
            (None, None) => return merged,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(left), Some(right)) => left.cmp(right),
        };
        let (in_left, in_right) = (order.is_le(), order.is_ge());
        let key = match in_left {
            true => left.next(),
            false => None,
        };
        let key = match in_right {
            true => right.next().or(key),
            false => key,
        };
        if keep(in_left, in_right) {
            merged.extend(key);
        }
    }
}

impl Set {
    fn not(self) -> Self {
        match self {
            Set::Rows(keys) => Set::AllBut(keys),
            Set::AllBut(keys) => Set::Rows(keys),
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Set::Rows(a), Set::Rows(b)) => Set::Rows(merge(a, b, |a, b| a && b)),
            (Set::Rows(a), Set::AllBut(b)) | (Set::AllBut(b), Set::Rows(a)) => {
                Set::Rows(merge(a, b, |a, b| a && !b))
            }
            (Set::AllBut(a), Set::AllBut(b)) => Set::AllBut(merge(a, b, |a, b| a || b)),
        }
    }

    fn or(self, other: Self) -> Self {
        self.not().and(other.not()).not()
    }
}

/// A full-text index, as `CREATE INDEX ... USING gin (to_tsvector('english', body))` makes
/// it.
#[derive(Clone, Debug, PartialEq)]
pub struct Search {
    /// What it has like an index: its ID and name, and one column, which is the computed
    /// value `to_tsvector(...)` of the table. The other fields are not used.
    pub index: Index,
    pub config: Config,
    /// The rules that made the terms of its entries, see `search::RULES`. With other rules,
    /// a query would look for terms that the entries do not have.
    pub rules: u32,
    /// The text of a row that is searched.
    document: Arc<sql::Expression>,
    /// What a newer version has stored about it, see `fields`.
    pub unknown: UnknownFields,
}

impl Search {
    /// The table must have the computed value of the index.
    pub(super) fn new(
        index: Index,
        table: &Table,
        rules: u32,
        unknown: UnknownFields,
    ) -> Result<Self> {
        let no_document = || {
            let reason = "a full-text index needs to_tsvector(...) of a text";
            Error::InvalidTable(reason.to_owned())
        };
        let [column] = index.columns[..] else {
            return Err(no_document());
        };
        let computed = column.checked_sub(table.columns.len());
        let computed = computed.and_then(|position| table.computed.get(position));
        let computed = computed.ok_or_else(no_document)?;
        let (config, document) =
            sql::searched_document(computed.expression()).ok_or_else(no_document)?;
        if rules != RULES {
            let name = &index.name;
            let reason = format!(
                "the full-text index {name:?} was made by another version, with other rules for words"
            );
            return Err(Error::Unsupported(reason));
        }
        Ok(Self {
            index,
            config,
            rules,
            document: Arc::new(document.clone()),
            unknown,
        })
    }

    /// Looks up the document again, after the columns of the table changed.
    pub(super) fn rebound(&self, table: &Table) -> Result<Self> {
        Self::new(self.index.clone(), table, self.rules, self.unknown.clone())
    }

    /// Returns the text of its `to_tsvector(...)`, as in SQL.
    pub fn text<'t>(&self, table: &'t Table) -> &'t str {
        &table.key_column(self.index.columns[0]).name
    }

    /// Returns the rows that can match a query, from the entries alone, or `None` if those
    /// are most rows of the table, as for `!a`: see `Query::is_bounded`. Without a phrase in
    /// the query, these are exactly the rows that match.
    pub async fn find(&self, reader: &impl Reader, query: &Query) -> Result<Option<Keys>> {
        match self.rows_of(reader, query, false).await? {
            Set::Rows(keys) => Ok(Some(keys)),
            Set::AllBut(_) => Ok(None),
        }
    }

    /// Returns the start of the keys of the entries of a term, or of all terms that start
    /// with a text.
    fn term_key(&self, text: &str, is_prefix: bool) -> Vec<u8> {
        let mut key = self.index.key_of([&Value::Text(text.to_owned())]);
        if is_prefix {
            // Without the end of the text.
            key.truncate(key.len() - 2);
        }
        key
    }

    /// Returns the rows that have a term, or one that starts with a text.
    async fn rows_with(&self, reader: &impl Reader, text: &str, is_prefix: bool) -> Result<Keys> {
        let start = self.term_key(text, is_prefix);
        let mut cursor = reader
            .scan(prefix_range(start.clone()), Order::Ascending)
            .await?;
        let mut keys: Keys = Vec::new();
        let primary_key = |key: &[u8]| -> Result<Box<[u8]>> {
            if !is_prefix {
                return Ok(key[start.len()..].into());
            }
            // The rest of the term has any length.
            let mut rest = &key[self.index.key_of([]).len()..];
            skip_value(&mut rest)?;
            Ok(rest.into())
        };
        loop {
            while let Some((key, _)) = cursor.next_loaded(true) {
                keys.push(primary_key(key)?);
            }
            match cursor.next().await? {
                Some(entry) => keys.push(primary_key(entry.key())?),
                None => break,
            }
        }
        if is_prefix {
            // A row is there once for each of the terms, and they are sorted by term first.
            keys.sort_unstable();
            keys.dedup();
        }
        Ok(keys)
    }

    /// Keeps the rows that have a term, or those that do not have it, by looking each up.
    async fn keep(
        &self,
        reader: &impl Reader,
        keys: Keys,
        term: &str,
        with_term: bool,
    ) -> Result<Keys> {
        let start = self.term_key(term, false);
        let mut finder = Finder::default();
        let mut kept = Vec::with_capacity(keys.len());
        let mut entry = start.clone();
        for key in keys {
            entry.truncate(start.len());
            entry.extend_from_slice(&key);
            let found = reader.read_near(&mut finder, &entry, |_| Ok(())).await?;
            if found.is_some() == with_term {
                kept.push(key);
            }
        }
        Ok(kept)
    }

    /// Returns the rows that a query finds. In a phrase, these are the rows that have its
    /// terms anywhere, see `Query::is_bounded`.
    async fn rows_of(&self, reader: &impl Reader, query: &Query, in_phrase: bool) -> Result<Set> {
        Ok(match query {
            Query::Term { text, is_prefix } => {
                Set::Rows(self.rows_with(reader, text, *is_prefix).await?)
            }
            // What is found for a phrase are the rows that can have it, see there. All
            // rows can be without it.
            Query::Not(inner) if in_phrase || inner.has_phrase() => Set::AllBut(Vec::new()),
            Query::Not(inner) => Box::pin(self.rows_of(reader, inner, false)).await?.not(),
            Query::Or(left, right) => {
                let left = Box::pin(self.rows_of(reader, left, in_phrase)).await?;
                left.or(Box::pin(self.rows_of(reader, right, in_phrase)).await?)
            }
            Query::And(..) | Query::Phrase(..) => {
                Box::pin(self.rows_of_all(reader, query, in_phrase)).await?
            }
        })
    }

    /// Returns the rows that all sides of an AND find. The term with the fewest rows is read
    /// first. For a term with far more rows than are left then, each of those is looked up,
    /// so `rare & common` does not read all entries of the common term.
    async fn rows_of_all(
        &self,
        reader: &impl Reader,
        query: &Query,
        in_phrase: bool,
    ) -> Result<Set> {
        // The sides: a term with whether rows must have it, or another query.
        fn sides<'q>(query: &'q Query, in_phrase: bool, found: &mut Vec<(&'q Query, bool)>) {
            match query {
                Query::And(left, right) => {
                    sides(left, in_phrase, found);
                    sides(right, in_phrase, found);
                }
                Query::Phrase(left, right, _) => {
                    sides(left, true, found);
                    sides(right, true, found);
                }
                other => found.push((other, in_phrase)),
            }
        }
        let mut all = Vec::new();
        sides(query, in_phrase, &mut all);
        // How many entries each term has, about. The others come last.
        let mut counted = Vec::with_capacity(all.len());
        for (side, in_phrase) in all {
            let term = match side {
                Query::Term {
                    text,
                    is_prefix: false,
                } => Some((text.as_str(), true)),
                Query::Not(inner) if !in_phrase => match &**inner {
                    Query::Term {
                        text,
                        is_prefix: false,
                    } => Some((text.as_str(), false)),
                    _ => None,
                },
                _ => None,
            };
            let count = match term {
                Some((text, _)) => {
                    let range = prefix_range(self.term_key(text, false));
                    reader.estimate(&range).await?
                }
                None => u64::MAX,
            };
            counted.push((count, term, side, in_phrase));
        }
        // Terms that rows must have first, the smallest first. Then those that they must not
        // have, which can only be looked up when there are rows.
        counted.sort_by_key(|(count, term, ..)| (!matches!(term, Some((_, true))), *count));
        let mut rows: Option<Set> = None;
        for (count, term, side, in_phrase) in counted {
            rows = Some(match (rows, term) {
                (Some(Set::Rows(keys)), Some((term, with_term)))
                    if count / LOOKUP_RATIO > keys.len() as u64 =>
                {
                    Set::Rows(self.keep(reader, keys, term, with_term).await?)
                }
                (None, _) => self.rows_of(reader, side, in_phrase).await?,
                (Some(rows), _) => rows.and(self.rows_of(reader, side, in_phrase).await?),
            });
        }
        Ok(rows.unwrap_or(Set::AllBut(Vec::new())))
    }

    /// Returns the keys and values of all entries of a row, sorted by key. The row must be
    /// as the table stores it.
    pub(super) fn entries(&self, table: &Table, row: &[Value]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let document = self.document.evaluate(row)?;
        let Value::Text(document) = &*document else {
            return Ok(Vec::new());
        };
        let vector = Vector::of(self.config, document);
        let mut primary_key = Vec::new();
        for column in &table.primary_key {
            encode_key_value(&mut primary_key, &row[*column]);
        }
        let entry = |term: &Value, number: u64| {
            let mut key = self.index.key_of([term]);
            key.extend_from_slice(&primary_key);
            if key.len() > MAX_KEY_SIZE {
                return Err(Error::KeyTooLarge(key.len()));
            }
            Ok((key, encode_number(number)))
        };
        let mut entries = vec![entry(&Value::Null, vector.length().into())?];
        for (term, positions) in vector.terms() {
            let count = positions.len().max(1) as u64;
            entries.push(entry(&Value::Text(term.to_owned()), count)?);
        }
        // Terms are in the order of their bytes, as their keys are.
        debug_assert!(entries.is_sorted_by(|a, b| a.0 < b.0));
        Ok(entries)
    }

    /// ```text
    /// Search:   0 an index, see there | 1 configuration, see `Config::code`
    ///           | 2 number of the rules for words
    /// ```
    pub(super) fn encode(&self, table: &Table) -> Value {
        let mut fields = Writer::new(&self.unknown);
        fields.add(0, self.index.encode(table));
        fields.add(1, Value::Integer(self.config.code()));
        fields.add(2, Value::Integer(self.rules.into()));
        Value::Blob(fields.finish())
    }

    /// Returns what is stored. `new` makes the index of it once the table has its computed
    /// values.
    pub(super) fn decode(
        bytes: &[u8],
        column_count: usize,
        table: &str,
    ) -> Result<(Index, IndexTexts, u32, UnknownFields)> {
        let mut fields = Fields::open(bytes)?;
        let index = fields.take(0).ok_or(DAMAGED)?;
        let config = fields.integer(1)?.ok_or(DAMAGED)?;
        let rules = fields.integer(2)?.ok_or(DAMAGED)?;
        let unknown = fields.finish(table)?;
        let (index, texts) = Index::decode(&blob(index)?, column_count, table)?;
        // The configuration is also in the text of the index, which is what is used.
        Config::from_code(config).ok_or(DAMAGED)?;
        let rules = u32::try_from(rules).map_err(|_| DAMAGED)?;
        Ok((index, texts, rules, unknown))
    }
}

/// Encodes a number in as few bytes as it needs: 7 bits in each, and the highest bit says
/// that more follow.
fn encode_number(mut number: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while number >= 0x80 {
        bytes.push(number as u8 | 0x80);
        number >>= 7;
    }
    bytes.push(number as u8);
    bytes
}

/// Reads what `encode_number` wrote. Only the test does so today: no query reads the values
/// yet. Ranking from the index will.
#[cfg(test)]
fn decode_number(bytes: &[u8]) -> Option<u64> {
    let mut number: u64 = 0;
    for (position, byte) in bytes.iter().enumerate() {
        let bits = u64::from(byte & 0x7f).checked_shl(7 * position as u32)?;
        number |= bits;
        if byte & 0x80 == 0 {
            return (position + 1 == bytes.len()).then_some(number);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_come_back_as_they_were() {
        for number in [
            0,
            1,
            127,
            128,
            300,
            16383,
            16384,
            u64::from(u32::MAX),
            u64::MAX,
        ] {
            assert_eq!(decode_number(&encode_number(number)), Some(number));
        }
        assert_eq!(encode_number(5), [5]);
        assert_eq!(encode_number(300).len(), 2);
        assert_eq!(decode_number(&[]), None);
        assert_eq!(decode_number(&[0x80]), None);
        assert_eq!(decode_number(&[1, 1]), None);
    }
}
