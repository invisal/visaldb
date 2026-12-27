//! What to look for in a document, as `to_tsquery` returns it.

use std::fmt;

use super::{
    Config,
    vector::{Vector, read_term, write_term},
    words::words,
};
use crate::{Error, Result};

/// The largest distance that two words of a phrase can have.
const MAX_DISTANCE: u16 = 16384;

/// How many ways to use an index a query can have, and how many terms each. A query with
/// more is checked for each row.
const MAX_WAYS: usize = 8;
const MAX_LOOKUPS: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub enum Query {
    /// The document has this term, or one that starts with it.
    Term {
        text: String,
        is_prefix: bool,
    },
    Not(Box<Query>),
    And(Box<Query>, Box<Query>),
    Or(Box<Query>, Box<Query>),
    /// The second one comes this many words after the first.
    Phrase(Box<Query>, Box<Query>, u16),
}

/// A term to look for in an index.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Lookup {
    pub text: String,
    pub is_prefix: bool,
}

/// A query as it was written. Words that the configuration leaves out are still there.
enum Written {
    Found(Query),
    /// Nothing to look for, as for "the" in English.
    LeftOut,
    Not(Box<Written>),
    And(Box<Written>, Box<Written>),
    Or(Box<Written>, Box<Written>),
    Phrase(Box<Written>, Box<Written>, u16),
}

fn invalid(text: &str) -> Error {
    Error::InvalidQuery(format!("syntax error in tsquery {text:?}"))
}

/// Returns the terms of a text with their positions, counted from 1.
fn terms(config: Option<Config>, text: &str) -> Vec<(u16, String)> {
    let Some(config) = config else {
        return match text.is_empty() {
            true => Vec::new(),
            false => vec![(1, text.to_owned())],
        };
    };
    let words = words(text).zip(1..=MAX_DISTANCE);
    let terms = words.filter_map(|((_, word), position)| Some((position, config.term(word)?)));
    terms.collect()
}

/// Returns a query for terms that follow each other at these positions.
fn phrase_of(terms: Vec<(u16, String)>, is_prefix: bool) -> Written {
    let mut found: Option<(u16, Query)> = None;
    for (position, text) in terms {
        let term = Query::Term { text, is_prefix };
        found = Some(match found {
            None => (position, term),
            Some((last, before)) => {
                let phrase = Query::Phrase(Box::new(before), Box::new(term), position - last);
                (position, phrase)
            }
        });
    }
    found.map_or(Written::LeftOut, |(_, query)| Written::Found(query))
}

fn all_of(queries: impl IntoIterator<Item = Query>) -> Option<Query> {
    let join = |all, next| Query::And(Box::new(all), Box::new(next));
    queries.into_iter().reduce(join)
}

fn any_of(queries: impl IntoIterator<Item = Query>) -> Option<Query> {
    let join = |all, next| Query::Or(Box::new(all), Box::new(next));
    queries.into_iter().reduce(join)
}

/// Reads the operators of a query: `&`, `|`, `!`, `<->`, `<2>` and parentheses.
struct Parser<'t> {
    whole: &'t str,
    rest: &'t str,
    /// Without one, the terms are taken as they are written.
    config: Option<Config>,
    depth: usize,
}

impl Parser<'_> {
    fn take(&mut self, start: &str) -> bool {
        let rest = self.rest.trim_start();
        match rest.strip_prefix(start) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn any(&mut self) -> Result<Written> {
        let mut left = self.all()?;
        while self.take("|") {
            left = Written::Or(Box::new(left), Box::new(self.all()?));
        }
        Ok(left)
    }

    fn all(&mut self) -> Result<Written> {
        let mut left = self.phrase()?;
        while self.take("&") {
            left = Written::And(Box::new(left), Box::new(self.phrase()?));
        }
        Ok(left)
    }

    fn phrase(&mut self) -> Result<Written> {
        let mut left = self.one()?;
        while let Some(distance) = self.distance()? {
            left = Written::Phrase(Box::new(left), Box::new(self.one()?), distance);
        }
        Ok(left)
    }

    /// Reads `<->` or `<2>`, if that is next.
    fn distance(&mut self) -> Result<Option<u16>> {
        if !self.take("<") {
            return Ok(None);
        }
        let end = self.rest.find('>').ok_or_else(|| invalid(self.whole))?;
        let distance = match self.rest[..end].trim() {
            "-" => 1,
            number => number.parse().map_err(|_| invalid(self.whole))?,
        };
        self.rest = &self.rest[end + 1..];
        if distance > MAX_DISTANCE {
            return Err(invalid(self.whole));
        }
        Ok(Some(distance))
    }

    fn one(&mut self) -> Result<Written> {
        self.depth += 1;
        if self.depth > 200 {
            return Err(Error::Unsupported(
                "a tsquery that is nested so deeply".into(),
            ));
        }
        let found = if self.take("!") {
            Written::Not(Box::new(self.one()?))
        } else if self.take("(") {
            let inside = self.any()?;
            if !self.take(")") {
                return Err(invalid(self.whole));
            }
            inside
        } else {
            self.term()?
        };
        self.depth -= 1;
        Ok(found)
    }

    fn term(&mut self) -> Result<Written> {
        let rest = self.rest.trim_start();
        let (text, mut rest) = read_term(rest).ok_or_else(|| invalid(self.whole))?;
        if text.is_empty() {
            return Err(invalid(self.whole));
        }
        let mut is_prefix = false;
        if let Some(flags) = rest.strip_prefix(':') {
            let end = flags.find(|flag: char| !flag.is_ascii_alphabetic() && flag != '*');
            let end = end.unwrap_or(flags.len());
            for flag in flags[..end].chars() {
                match flag {
                    '*' => is_prefix = true,
                    'A'..='D' | 'a'..='d' => {
                        let reason = format!("the weight {flag} in a tsquery");
                        return Err(Error::Unsupported(reason));
                    }
                    _ => return Err(invalid(self.whole)),
                }
            }
            rest = &flags[end..];
        }
        self.rest = rest;
        Ok(phrase_of(terms(self.config, &text), is_prefix))
    }
}

impl Written {
    /// Takes out what was left out. Returns what remains, and how many words are missing
    /// at its start and at its end, which a phrase around it adds to its distance.
    fn cleaned(self) -> (Option<Query>, u16, u16) {
        match self {
            Written::Found(query) => (Some(query), 0, 0),
            Written::LeftOut => (None, 0, 0),
            Written::Not(inner) => match inner.cleaned().0 {
                Some(inner) => (Some(Query::Not(Box::new(inner))), 0, 0),
                None => (None, 0, 0),
            },
            Written::And(left, right) => {
                let (left, right) = (left.cleaned(), right.cleaned());
                Self::joined(left, right, |left, right| Query::And(left, right))
            }
            Written::Or(left, right) => {
                let (left, right) = (left.cleaned(), right.cleaned());
                Self::joined(left, right, |left, right| Query::Or(left, right))
            }
            Written::Phrase(left, right, distance) => {
                let (left, left_start, left_end) = left.cleaned();
                let (right, right_start, right_end) = right.cleaned();
                let add = |a: u16, b: u16| a.saturating_add(b).min(MAX_DISTANCE);
                match (left, right) {
                    (None, None) => {
                        let all = add(add(left_start, distance), right_start);
                        (None, all, all)
                    }
                    (None, Some(right)) => {
                        let start = add(add(left_start, distance), right_start);
                        (Some(right), start, right_end)
                    }
                    (Some(left), None) => {
                        let end = add(add(left_end, distance), right_end);
                        (Some(left), left_start, end)
                    }
                    (Some(left), Some(right)) => {
                        let distance = add(add(distance, left_end), right_start);
                        let phrase = Query::Phrase(Box::new(left), Box::new(right), distance);
                        (Some(phrase), left_start, right_end)
                    }
                }
            }
        }
    }

    fn joined(
        (left, left_start, left_end): (Option<Query>, u16, u16),
        (right, right_start, right_end): (Option<Query>, u16, u16),
        join: impl Fn(Box<Query>, Box<Query>) -> Query,
    ) -> (Option<Query>, u16, u16) {
        match (left, right) {
            (None, None) => (None, left_start.max(right_start), left_end.max(right_end)),
            (None, Some(right)) => (Some(right), right_start, right_end),
            (Some(left), None) => (Some(left), left_start, left_end),
            (Some(left), Some(right)) => (Some(join(Box::new(left), Box::new(right))), 0, 0),
        }
    }
}

impl Query {
    /// Reads a query with operators, as `to_tsquery` does. Each term is a word that is
    /// changed like the words of a document. Returns nothing if no term is left, which
    /// matches no document.
    pub fn of(config: Config, text: &str) -> Result<Option<Self>> {
        Self::read(Some(config), text)
    }

    /// Reads a query as `Display` writes it, and as a `tsquery` is written in PostgreSQL.
    /// The terms are taken as they are.
    pub fn parse(text: &str) -> Result<Option<Self>> {
        Self::read(None, text)
    }

    fn read(config: Option<Config>, text: &str) -> Result<Option<Self>> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        let mut parser = Parser {
            whole: text,
            rest: text,
            config,
            depth: 0,
        };
        let written = parser.any()?;
        if !parser.rest.trim().is_empty() {
            return Err(invalid(text));
        }
        Ok(written.cleaned().0)
    }

    /// Returns a query for documents with all words of a text, as `plainto_tsquery` does.
    pub fn plain(config: Config, text: &str) -> Option<Self> {
        let terms = terms(Some(config), text).into_iter();
        all_of(terms.map(|(_, text)| Query::Term {
            text,
            is_prefix: false,
        }))
    }

    /// Returns a query for documents with the words of a text one after the other, as
    /// `phraseto_tsquery` does.
    pub fn phrase(config: Config, text: &str) -> Option<Self> {
        phrase_of(terms(Some(config), text), false).cleaned().0
    }

    /// Reads what people write into a search box, as `websearch_to_tsquery` does: words that
    /// all have to be there, `"a phrase"`, `or`, and `-` before what must not be there. No
    /// text is an error.
    pub fn web(config: Config, text: &str) -> Option<Self> {
        // Each list has what must all be there, and one list is enough.
        let mut sides: Vec<Vec<Query>> = vec![Vec::new()];
        let mut rest = text.trim_start();
        let mut is_negated = false;
        while !rest.is_empty() {
            let found;
            if let Some(after) = rest.strip_prefix('"') {
                let end = after.find('"').unwrap_or(after.len());
                found = phrase_of(terms(Some(config), &after[..end]), false)
                    .cleaned()
                    .0;
                rest = after.get(end + 1..).unwrap_or("");
            } else if let Some(after) = rest.strip_prefix('-')
                && !is_negated
            {
                is_negated = !after.starts_with(char::is_whitespace);
                rest = after.trim_start();
                continue;
            } else {
                let end = rest.find(|c: char| c.is_whitespace() || c == '"');
                let end = end.unwrap_or(rest.len());
                let word = &rest[..end];
                rest = &rest[end..];
                if word.eq_ignore_ascii_case("or") && !is_negated {
                    let has_more = !rest.trim().is_empty();
                    if has_more && sides.last().is_some_and(|side| !side.is_empty()) {
                        sides.push(Vec::new());
                    }
                    rest = rest.trim_start();
                    continue;
                }
                found = phrase_of(terms(Some(config), word), false).cleaned().0;
            }
            if let (Some(found), Some(side)) = (found, sides.last_mut()) {
                side.push(match is_negated {
                    true => Query::Not(Box::new(found)),
                    false => found,
                });
            }
            is_negated = false;
            rest = rest.trim_start();
        }
        any_of(sides.into_iter().filter_map(all_of))
    }

    /// Returns whether a document matches.
    pub fn matches(&self, vector: &Vector) -> bool {
        match self {
            Query::Term { text, is_prefix } => match is_prefix {
                true => vector.starting_with(text).next().is_some(),
                false => vector.positions(text).is_some(),
            },
            Query::Not(inner) => !inner.matches(vector),
            Query::And(left, right) => left.matches(vector) && right.matches(vector),
            Query::Or(left, right) => left.matches(vector) || right.matches(vector),
            Query::Phrase(..) => {
                let places = self.places(vector);
                places.is_negated || !places.positions.is_empty()
            }
        }
    }

    /// Returns where in a document this part of a phrase is.
    fn places(&self, vector: &Vector) -> Places {
        match self {
            Query::Term { text, is_prefix } => {
                let mut positions: Vec<u32> = match is_prefix {
                    true => {
                        let found = vector.starting_with(text);
                        found
                            .flat_map(|(_, positions)| positions)
                            .map(|p| u32::from(*p))
                            .collect()
                    }
                    false => {
                        let found = vector.positions(text).unwrap_or_default();
                        found.iter().map(|p| u32::from(*p)).collect()
                    }
                };
                positions.sort_unstable();
                positions.dedup();
                Places {
                    positions,
                    is_negated: false,
                }
            }
            Query::Not(inner) => {
                let mut places = inner.places(vector);
                places.is_negated = !places.is_negated;
                places
            }
            Query::And(left, right) => left.places(vector).and(right.places(vector)),
            Query::Or(left, right) => left.places(vector).or(right.places(vector)),
            Query::Phrase(left, right, distance) => {
                let mut left = left.places(vector);
                for position in &mut left.positions {
                    *position += u32::from(*distance);
                }
                left.and(right.places(vector))
            }
        }
    }

    /// Returns ways to find the documents that can match in an index: a document that
    /// matches has at least one term of each list, so the terms of any one list are enough.
    /// There is none for a query such as `!a`, which most documents match.
    pub fn lookups(&self) -> Vec<Vec<Lookup>> {
        match self {
            Query::Term { text, is_prefix } => vec![vec![Lookup {
                text: text.clone(),
                is_prefix: *is_prefix,
            }]],
            Query::Not(_) => Vec::new(),
            Query::And(left, right) | Query::Phrase(left, right, _) => {
                let mut ways = left.lookups();
                ways.extend(right.lookups());
                ways.sort_by_key(Vec::len);
                ways.dedup();
                ways.truncate(MAX_WAYS);
                ways
            }
            Query::Or(left, right) => {
                let (left, right) = (left.lookups(), right.lookups());
                let mut ways = Vec::new();
                for (one, other) in left
                    .iter()
                    .flat_map(|one| right.iter().map(move |o| (one, o)))
                {
                    let mut both = [one.as_slice(), other.as_slice()].concat();
                    both.sort();
                    both.dedup();
                    if both.len() <= MAX_LOOKUPS && ways.len() < MAX_WAYS {
                        ways.push(both);
                    }
                }
                ways
            }
        }
    }

    /// Returns whether the terms of a document are not enough to say whether it matches:
    /// a phrase also asks where they are.
    pub fn has_phrase(&self) -> bool {
        match self {
            Query::Term { .. } => false,
            Query::Not(inner) => inner.has_phrase(),
            Query::Phrase(..) => true,
            Query::And(left, right) | Query::Or(left, right) => {
                left.has_phrase() || right.has_phrase()
            }
        }
    }

    /// Returns whether the documents that can match are some that have certain terms. The
    /// other queries, such as `!a` and `a | !b`, match all documents but some. `in_phrase`
    /// says that the query is a part of a phrase, where `!a` says nothing about the terms of
    /// the document: `a <-> !b` matches one with a `b` somewhere else.
    pub fn is_bounded(&self, in_phrase: bool) -> bool {
        match self {
            Query::Term { .. } => true,
            // The terms only say which documents can have a phrase. So they do not say
            // which have none.
            Query::Not(inner) if in_phrase || inner.has_phrase() => false,
            Query::Not(inner) => !inner.is_bounded(false),
            Query::And(left, right) => left.is_bounded(in_phrase) || right.is_bounded(in_phrase),
            Query::Or(left, right) => left.is_bounded(in_phrase) && right.is_bounded(in_phrase),
            Query::Phrase(left, right, _) => left.is_bounded(true) || right.is_bounded(true),
        }
    }

    /// Returns each term once, in the order of their texts.
    pub fn terms(&self) -> Vec<Lookup> {
        fn collect(query: &Query, found: &mut Vec<Lookup>) {
            match query {
                Query::Term { text, is_prefix } => found.push(Lookup {
                    text: text.clone(),
                    is_prefix: *is_prefix,
                }),
                Query::Not(inner) => collect(inner, found),
                Query::And(left, right)
                | Query::Or(left, right)
                | Query::Phrase(left, right, _) => {
                    collect(left, found);
                    collect(right, found);
                }
            }
        }
        let mut found = Vec::new();
        collect(self, &mut found);
        found.sort();
        found.dedup_by(|a, b| a.text == b.text);
        found
    }

    /// How strongly the operator binds, as in PostgreSQL.
    fn priority(&self) -> u8 {
        match self {
            Query::Or(..) => 1,
            Query::And(..) => 2,
            Query::Phrase(..) => 3,
            Query::Not(_) | Query::Term { .. } => 4,
        }
    }

    fn write(&self, f: &mut fmt::Formatter<'_>, around: u8, after_phrase: bool) -> fmt::Result {
        let (left, right, operator) = match self {
            Query::Term { text, is_prefix } => {
                write_term(f, text)?;
                return f.write_str(if *is_prefix { ":*" } else { "" });
            }
            Query::Not(inner) => {
                f.write_str("!")?;
                return inner.write(f, self.priority(), false);
            }
            Query::And(left, right) => (left, right, " & ".to_owned()),
            Query::Or(left, right) => (left, right, " | ".to_owned()),
            Query::Phrase(left, right, 1) => (left, right, " <-> ".to_owned()),
            Query::Phrase(left, right, distance) => (left, right, format!(" <{distance}> ")),
        };
        let is_phrase = matches!(self, Query::Phrase(..));
        let needs_parentheses = self.priority() < around || is_phrase && after_phrase;
        if needs_parentheses {
            f.write_str("( ")?;
        }
        left.write(f, self.priority(), false)?;
        f.write_str(&operator)?;
        right.write(f, self.priority(), is_phrase)?;
        if needs_parentheses {
            f.write_str(" )")?;
        }
        Ok(())
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, 0, false)
    }
}

/// Positions in a document. If negated, these are all positions but those in the list.
struct Places {
    /// Sorted, and each only once.
    positions: Vec<u32>,
    is_negated: bool,
}

impl Places {
    fn and(self, other: Self) -> Self {
        let has = |list: &[u32], position: &u32| list.binary_search(position).is_ok();
        match (self.is_negated, other.is_negated) {
            (false, false) => Self {
                positions: self
                    .positions
                    .into_iter()
                    .filter(|p| has(&other.positions, p))
                    .collect(),
                is_negated: false,
            },
            (false, true) => Self {
                positions: self
                    .positions
                    .into_iter()
                    .filter(|p| !has(&other.positions, p))
                    .collect(),
                is_negated: false,
            },
            (true, false) => other.and(self),
            (true, true) => Self {
                positions: merged(self.positions, other.positions),
                is_negated: true,
            },
        }
    }

    fn or(self, other: Self) -> Self {
        let has = |list: &[u32], position: &u32| list.binary_search(position).is_ok();
        match (self.is_negated, other.is_negated) {
            (false, false) => Self {
                positions: merged(self.positions, other.positions),
                is_negated: false,
            },
            (false, true) => Self {
                positions: other
                    .positions
                    .into_iter()
                    .filter(|p| !has(&self.positions, p))
                    .collect(),
                is_negated: true,
            },
            (true, false) => other.or(self),
            (true, true) => Self {
                positions: self
                    .positions
                    .into_iter()
                    .filter(|p| has(&other.positions, p))
                    .collect(),
                is_negated: true,
            },
        }
    }
}

fn merged(mut one: Vec<u32>, other: Vec<u32>) -> Vec<u32> {
    one.extend(other);
    one.sort_unstable();
    one.dedup();
    one
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(query: Option<Query>) -> String {
        query.map(|query| query.to_string()).unwrap_or_default()
    }

    fn english(text: &str) -> String {
        show(Query::of(Config::English, text).unwrap())
    }

    // The expected texts in these tests are what PostgreSQL 17 returns.

    #[test]
    fn a_query_is_read_with_its_operators() {
        assert_eq!(
            english("(fat | rats) & !cat:* <-> dogs"),
            "( 'fat' | 'rat' ) & !'cat':* <-> 'dog'"
        );
        assert_eq!(english("fat&rats"), "'fat' & 'rat'");
        assert_eq!(english("'fat rats' | cat"), "'fat' <-> 'rat' | 'cat'");
        assert_eq!(english("a_b:* <3> c"), "'b':* <3> 'c'");
        assert_eq!(english("  "), "");
    }

    #[test]
    fn a_written_query_is_read_as_it_is() {
        for (text, expected) in [
            ("!a & ( b | c ) <2> d:*", "!'a' & ( 'b' | 'c' ) <2> 'd':*"),
            ("a & b | c", "'a' & 'b' | 'c'"),
            ("a & (b | c)", "'a' & ( 'b' | 'c' )"),
            ("!(a & b)", "!( 'a' & 'b' )"),
            ("(a | b) <-> c", "( 'a' | 'b' ) <-> 'c'"),
            ("a <-> (b <-> c)", "'a' <-> ( 'b' <-> 'c' )"),
            ("(a <-> b) <-> c", "'a' <-> 'b' <-> 'c'"),
            ("a & (b & c)", "'a' & 'b' & 'c'"),
            ("'The Cat''s' & x\\&y", "'The Cat''s' & 'x&y'"),
            ("!!a", "!!'a'"),
        ] {
            let query = Query::parse(text).unwrap().unwrap();
            assert_eq!(query.to_string(), expected);
            let again = Query::parse(expected).unwrap().unwrap();
            assert_eq!(again.to_string(), expected);
        }
    }

    #[test]
    fn a_wrong_query_is_an_error() {
        for text in [
            "a &",
            "& a",
            "a b",
            "(a",
            "a)",
            "a <x> b",
            "a <",
            "!",
            "a:x",
            "a <99999> b",
            "()",
        ] {
            assert!(Query::parse(text).is_err(), "{text}");
        }
        assert!(matches!(Query::parse("a:B"), Err(Error::Unsupported(_))));
    }

    #[test]
    fn words_that_are_left_out_leave_the_query() {
        assert_eq!(english("the & fat"), "'fat'");
        assert_eq!(english("fat | the"), "'fat'");
        assert_eq!(english("!the & fat"), "'fat'");
        assert_eq!(english("the | a"), "");
        assert_eq!(english("fat <-> the <-> rat"), "'fat' <2> 'rat'");
        assert_eq!(english("the <-> fat <-> rat"), "'fat' <-> 'rat'");
        assert_eq!(english("fat <-> (the | a) <-> rat"), "'fat' <2> 'rat'");
    }

    #[test]
    fn plain_text_becomes_a_query() {
        let plain = |text| show(Query::plain(Config::English, text));
        assert_eq!(plain("The Fat Rats"), "'fat' & 'rat'");
        assert_eq!(plain("the"), "");
        assert_eq!(plain("fat & (rats | !x)"), "'fat' & 'rat' & 'x'");
        let phrase = |text| show(Query::phrase(Config::English, text));
        assert_eq!(phrase("fat and the rats"), "'fat' <3> 'rat'");
        assert_eq!(phrase("The Fat Rats"), "'fat' <-> 'rat'");
        assert_eq!(phrase("of the"), "");
    }

    #[test]
    fn a_search_box_becomes_a_query() {
        let web = |text| show(Query::web(Config::English, text));
        assert_eq!(
            web("\"fat rats\" or cat -dog"),
            "'fat' <-> 'rat' | 'cat' & !'dog'"
        );
        assert_eq!(web("fat rats"), "'fat' & 'rat'");
        assert_eq!(
            web("\"supernovae stars\" -crab"),
            "'supernova' <-> 'star' & !'crab'"
        );
        assert_eq!(
            web("signal -\"segmentation fault\""),
            "'signal' & !( 'segment' <-> 'fault' )"
        );
        assert_eq!(web("cat or"), "'cat'");
        assert_eq!(web("or cat"), "'cat'");
        assert_eq!(web("cat OR dog or bird"), "'cat' | 'dog' | 'bird'");
        assert_eq!(web("\"unclosed phrase"), "'unclos' <-> 'phrase'");
        assert_eq!(web("the -of \"\" - & | !"), "");
    }

    fn matches(vector: &str, query: &str) -> bool {
        let vector = Vector::parse(vector).unwrap();
        Query::parse(query).unwrap().unwrap().matches(&vector)
    }

    #[test]
    fn a_document_matches_a_query() {
        let cat = "fat:2 cat:3 sat:4 mat:7";
        assert!(matches(cat, "cat"));
        assert!(!matches(cat, "dog"));
        assert!(matches(cat, "cat & mat"));
        assert!(!matches(cat, "cat & dog"));
        assert!(matches(cat, "dog | mat"));
        assert!(matches(cat, "!dog"));
        assert!(!matches(cat, "!cat"));
        assert!(matches(cat, "ca:*"));
        assert!(!matches(cat, "at:*"));
        assert!(matches(cat, "(dog | fat) & !rat"));
    }

    #[test]
    fn a_phrase_needs_the_words_at_the_right_distance() {
        let cat = "fat:2,11 cat:3 sat:4 mat:7 rat:12";
        assert!(matches(cat, "fat <-> cat"));
        assert!(!matches(cat, "cat <-> fat"));
        assert!(matches(cat, "fat <-> cat <-> sat"));
        assert!(matches(cat, "fat <2> sat"));
        assert!(!matches(cat, "fat <-> sat"));
        assert!(matches(cat, "sat <3> mat"));
        assert!(matches(cat, "fat <-> (cat | rat)"));
        assert!(matches(cat, "fa:* <-> ra:*"));
        // A rat that does not follow "cat", and a fat one that is no cat.
        assert!(matches(cat, "!cat <-> rat"));
        assert!(!matches(cat, "!fat <-> rat"));
        assert!(matches(cat, "fat <-> !cat"));
        assert!(!matches("fat:2 cat:3", "fat <-> !cat"));
        // Without positions, nobody knows.
        assert!(!matches("fat cat", "fat <-> cat"));
        assert!(matches("fat cat", "fat & cat"));
    }

    #[test]
    fn the_terms_of_one_list_find_all_documents_that_match() {
        let lookups = |text: &str| {
            let ways = Query::parse(text).unwrap().unwrap().lookups();
            let show = |lookup: &Lookup| match lookup.is_prefix {
                true => format!("{}*", lookup.text),
                false => lookup.text.clone(),
            };
            let ways = ways
                .iter()
                .map(|way| way.iter().map(show).collect::<Vec<_>>().join("+"));
            ways.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(lookups("a"), "a");
        assert_eq!(lookups("a & b"), "a b");
        assert_eq!(lookups("a <-> b:*"), "a b*");
        assert_eq!(lookups("a | b"), "a+b");
        assert_eq!(lookups("(a | b) & c"), "c a+b");
        assert_eq!(lookups("(a & b) | c"), "a+c b+c");
        assert_eq!(lookups("a & !b"), "a");
        assert_eq!(lookups("!a"), "");
        assert_eq!(lookups("a | !b"), "");
        assert_eq!(lookups("!a <-> b"), "b");
    }
}
