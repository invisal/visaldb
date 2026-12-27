//! The functions and the operator of full-text search, as in PostgreSQL: `to_tsvector`,
//! `to_tsquery` and its relatives, `@@`, `ts_rank` and `ts_headline`.
//!
//! A `tsvector` and a `tsquery` are no types of their own here. Both are texts, written as
//! PostgreSQL shows them, like `'fat':2 'rat':3` and `'fat' & 'rat'`. So `@@` and `ts_rank`
//! need to see where their document comes from: they want `to_tsvector(...)` itself, or a
//! cast to `tsvector`, and not just any text.

use super::Expression;
use crate::{
    Result,
    relational::Value,
    search::{Config, Options, Query, Vector, headline, rank},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SearchFunction {
    /// `to_tsvector(document)`: the terms of a text.
    Vector(Config),
    /// `text::tsvector`: terms that are written as such already.
    ReadVector,
    /// `to_tsquery(text)` and its relatives: what to look for.
    Query(Words, Config),
    /// `text::tsquery`: a query that is written as such already.
    ReadQuery,
    /// `vector @@ query`: whether the document matches.
    Matches,
    /// `ts_rank(vector, query [, normalization])`: how well it matches.
    Rank,
    /// `ts_headline(document, query [, options])`: a part of the document, with the words of
    /// the query marked.
    Headline(Config),
}

/// How the text of a query is read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Words {
    /// `to_tsquery`: words with `&`, `|`, `!` and `<->` between them.
    Operators,
    /// `plainto_tsquery`: words that all have to be there.
    All,
    /// `phraseto_tsquery`: words that follow each other.
    Phrase,
    /// `websearch_to_tsquery`: as people write into a search box.
    Web,
}

impl SearchFunction {
    /// Returns the function with this name of PostgreSQL, with the default configuration.
    pub fn named(name: &str) -> Option<Self> {
        let config = Config::DEFAULT;
        Some(match name {
            "to_tsvector" => Self::Vector(config),
            "to_tsquery" => Self::Query(Words::Operators, config),
            "plainto_tsquery" => Self::Query(Words::All, config),
            "phraseto_tsquery" => Self::Query(Words::Phrase, config),
            "websearch_to_tsquery" => Self::Query(Words::Web, config),
            "ts_rank" => Self::Rank,
            "ts_headline" => Self::Headline(config),
            _ => return None,
        })
    }

    /// Returns the same function with another configuration, if it has one.
    pub fn with(self, config: Config) -> Self {
        match self {
            Self::Vector(_) => Self::Vector(config),
            Self::Query(words, _) => Self::Query(words, config),
            Self::Headline(_) => Self::Headline(config),
            other => other,
        }
    }

    /// Returns whether the result is a `tsvector`.
    pub fn is_vector(self) -> bool {
        matches!(self, Self::Vector(_) | Self::ReadVector)
    }

    /// Returns whether the result is a `tsquery`.
    pub fn is_query(self) -> bool {
        matches!(self, Self::Query(..) | Self::ReadQuery)
    }

    /// Calculates the function for a row. The types of the arguments were checked before.
    pub fn call(self, arguments: &[Expression], row: &[Value]) -> Result<Value> {
        let text = |position: usize| -> Result<Option<String>> {
            let Some(argument) = arguments.get(position) else {
                return Ok(None);
            };
            Ok(match argument.evaluate(row)?.into_owned() {
                Value::Text(text) => Some(text),
                _ => None,
            })
        };
        Ok(match self {
            Self::Vector(config) => match text(0)? {
                Some(document) => Value::Text(Vector::of(config, &document).to_string()),
                None => Value::Null,
            },
            Self::ReadVector => match text(0)? {
                Some(written) => Value::Text(Vector::parse(&written)?.to_string()),
                None => Value::Null,
            },
            Self::Query(words, config) => {
                let Some(written) = text(0)? else {
                    return Ok(Value::Null);
                };
                let query = match words {
                    Words::Operators => Query::of(config, &written)?,
                    Words::All => Query::plain(config, &written),
                    Words::Phrase => Query::phrase(config, &written),
                    Words::Web => Query::web(config, &written),
                };
                Value::Text(query.map(|query| query.to_string()).unwrap_or_default())
            }
            Self::ReadQuery => match text(0)? {
                Some(written) => {
                    let query = Query::parse(&written)?;
                    Value::Text(query.map(|query| query.to_string()).unwrap_or_default())
                }
                None => Value::Null,
            },
            Self::Matches => {
                let Some(query) = text(1)? else {
                    return Ok(Value::Null);
                };
                let Some(vector) = vector_of(&arguments[0], row)? else {
                    return Ok(Value::Null);
                };
                // A query without terms matches nothing.
                let query = Query::parse(&query)?;
                Value::Boolean(query.is_some_and(|query| query.matches(&vector)))
            }
            Self::Rank => {
                let normalization = match arguments.get(2) {
                    Some(argument) => match *argument.evaluate(row)? {
                        Value::Integer(normalization) => normalization,
                        _ => return Ok(Value::Null),
                    },
                    None => 0,
                };
                let Some(query) = text(1)? else {
                    return Ok(Value::Null);
                };
                let Some(vector) = vector_of(&arguments[0], row)? else {
                    return Ok(Value::Null);
                };
                let rank = match Query::parse(&query)? {
                    Some(query) => rank(&vector, &query, normalization),
                    None => 0.0,
                };
                // PostgreSQL has 32 bits for it. This is the number that it would show.
                Value::Real(rank.to_string().parse().unwrap_or(0.0))
            }
            Self::Headline(config) => {
                let options = match arguments.get(2) {
                    Some(_) => match text(2)? {
                        Some(options) => Options::parse(&options)?,
                        None => return Ok(Value::Null),
                    },
                    None => Options::default(),
                };
                let (Some(document), Some(query)) = (text(0)?, text(1)?) else {
                    return Ok(Value::Null);
                };
                let query = Query::parse(&query)?;
                Value::Text(headline(config, &document, query.as_ref(), &options))
            }
        })
    }
}

/// Returns the terms of a document, or `None` for NULL. That of `to_tsvector` is not written
/// as a text first.
fn vector_of(expression: &Expression, row: &[Value]) -> Result<Option<Vector>> {
    if let Some((config, document)) = searched_document(expression) {
        return Ok(match &*document.evaluate(row)? {
            Value::Text(document) => Some(Vector::of(config, document)),
            _ => None,
        });
    }
    Ok(match &*expression.evaluate(row)? {
        Value::Text(written) => Some(Vector::parse(written)?),
        _ => None,
    })
}

/// Returns the configuration and the document of `to_tsvector(document)`, if the expression
/// is that.
pub(crate) fn searched_document(expression: &Expression) -> Option<(Config, &Expression)> {
    match expression {
        Expression::Search(SearchFunction::Vector(config), arguments) => {
            Some((*config, arguments.first()?))
        }
        _ => None,
    }
}
