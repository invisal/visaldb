//! The words of a document, as `to_tsvector` returns them.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fmt,
    ops::Bound,
};

use super::{Config, words::words};
use crate::{Error, Result};

/// The highest position that a word can have. Later ones all have this one.
pub const MAX_POSITION: u16 = 16383;

/// How many positions are kept for one term. More add nothing to a search.
pub const MAX_POSITIONS: usize = 256;

/// The terms of a document, each with the positions of its words, counted from 1. Words that
/// the configuration leaves out are counted too, so that the distance between two words
/// stays right.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Vector {
    /// The positions are sorted. They are empty for a term that was written without any.
    terms: BTreeMap<String, Vec<u16>>,
    /// How many words the document has, with those that were left out.
    length: u32,
}

/// The terms of the words that this thread saw last, for each configuration. Most words of a
/// text were in the texts before it, and finding the term of a word again takes far longer
/// than looking it up here: the word is made lower case, looked for among the words to leave
/// out, and its ending is taken off.
#[derive(Default)]
struct Remembered(HashMap<Box<str>, Option<Box<str>>>);

/// When a thread remembers this many words, it forgets them all. A text with only new words,
/// such as numbers, would otherwise fill the memory.
const MAX_REMEMBERED: usize = 1 << 15;
/// Longer words are not remembered. They are rare, and large.
const MAX_REMEMBERED_SIZE: usize = 40;

thread_local! {
    static REMEMBERED: RefCell<[Remembered; 2]> = RefCell::default();
}

impl Remembered {
    /// Returns what `Config::term` returns for a word as it is written.
    fn term(&mut self, config: Config, word: &str) -> Option<Cow<'_, str>> {
        if word.len() > MAX_REMEMBERED_SIZE {
            return config.term(word).map(Cow::Owned);
        }
        if !self.0.contains_key(word) {
            if self.0.len() >= MAX_REMEMBERED {
                self.0.clear();
            }
            let term = config.term(word).map(String::into_boxed_str);
            self.0.insert(word.into(), term);
        }
        self.0.get(word)?.as_deref().map(Cow::Borrowed)
    }
}

impl Vector {
    /// Returns the terms of a text.
    pub fn of(config: Config, text: &str) -> Self {
        let mut vector = Self::default();
        let mut count: u32 = 0;
        REMEMBERED.with_borrow_mut(|remembered| {
            let remembered = &mut remembered[config as usize];
            for (_, word) in words(text) {
                count = count.saturating_add(1);
                if let Some(term) = remembered.term(config, word) {
                    vector.add(&term, count);
                }
            }
        });
        vector.length = count;
        vector
    }

    /// Adds a word at a position, which must not be before those of the words so far.
    pub(super) fn add(&mut self, term: &str, position: u32) {
        self.length = self.length.max(position);
        let position = position.min(MAX_POSITION.into()) as u16;
        let positions = match self.terms.get_mut(term) {
            Some(positions) => positions,
            None => self.terms.entry(term.to_owned()).or_default(),
        };
        if positions.len() < MAX_POSITIONS && positions.last() != Some(&position) {
            positions.push(position);
        }
    }

    /// Reads what `Display` writes, and what PostgreSQL accepts as a `tsvector`: terms with or
    /// without quotes, and with or without positions.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::InvalidQuery(format!("{text:?} is not a tsvector"));
        let mut vector = Self::default();
        let mut rest = text.trim_start();
        while !rest.is_empty() {
            let (term, after) = read_term(rest).ok_or_else(invalid)?;
            if term.is_empty() {
                return Err(invalid());
            }
            let positions = vector.terms.entry(term).or_default();
            rest = after;
            if let Some(after) = rest.strip_prefix(':') {
                rest = after;
                loop {
                    let digits =
                        rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                    let position: u32 = rest[..digits].parse().map_err(|_| invalid())?;
                    if position == 0 {
                        return Err(invalid());
                    }
                    positions.push(position.min(MAX_POSITION.into()) as u16);
                    rest = &rest[digits..];
                    if let Some(weight) = rest.chars().next().filter(|c| "ABCabc".contains(*c)) {
                        let reason = format!("the weight {weight} in a tsvector");
                        return Err(Error::Unsupported(reason));
                    }
                    rest = rest.strip_prefix(['D', 'd']).unwrap_or(rest);
                    match rest.strip_prefix(',') {
                        Some(after) => rest = after,
                        None => break,
                    }
                }
            }
            if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                return Err(invalid());
            }
            rest = rest.trim_start();
        }
        for positions in vector.terms.values_mut() {
            positions.sort_unstable();
            positions.dedup();
            positions.truncate(MAX_POSITIONS);
            let last = positions.last().copied().unwrap_or(0);
            vector.length = vector.length.max(last.into());
        }
        Ok(vector)
    }

    /// Returns the terms in their order, each with its positions.
    pub fn terms(&self) -> impl Iterator<Item = (&str, &[u16])> {
        let terms = self.terms.iter();
        terms.map(|(term, positions)| (term.as_str(), positions.as_slice()))
    }

    /// Returns how many different terms there are.
    pub fn count(&self) -> usize {
        self.terms.len()
    }

    /// Returns how many words the document has.
    pub fn length(&self) -> u32 {
        self.length
    }

    /// Returns the positions of a term, if the document has it.
    pub fn positions(&self, term: &str) -> Option<&[u16]> {
        self.terms.get(term).map(Vec::as_slice)
    }

    /// Returns the terms that start with this.
    pub fn starting_with<'v>(
        &'v self,
        start: &'v str,
    ) -> impl Iterator<Item = (&'v str, &'v [u16])> {
        let terms = self
            .terms
            .range::<str, _>((Bound::Included(start), Bound::Unbounded));
        let terms = terms.take_while(move |(term, _)| term.starts_with(start));
        terms.map(|(term, positions)| (term.as_str(), positions.as_slice()))
    }
}

/// Reads a term at the start of a text. Returns it and what comes after.
pub(super) fn read_term(text: &str) -> Option<(String, &str)> {
    let mut term = String::new();
    let mut letters = text.char_indices();
    if text.starts_with('\'') {
        letters.next();
        loop {
            match letters.next()? {
                (_, '\'') => match letters.clone().next() {
                    Some((_, '\'')) => {
                        letters.next();
                        term.push('\'');
                    }
                    Some((end, _)) => return Some((term, &text[end..])),
                    None => return Some((term, "")),
                },
                (_, '\\') => term.push(letters.next()?.1),
                (_, letter) => term.push(letter),
            }
        }
    }
    loop {
        match letters.next() {
            Some((_, '\\')) => term.push(letters.next()?.1),
            Some((end, letter))
                if letter.is_whitespace()
                    || matches!(letter, ':' | '&' | '|' | '!' | '(' | ')' | '<') =>
            {
                return Some((term, &text[end..]));
            }
            Some((_, letter)) => term.push(letter),
            None => return Some((term, "")),
        }
    }
}

/// Writes a term in quotes, as PostgreSQL does.
pub(super) fn write_term(f: &mut fmt::Formatter<'_>, term: &str) -> fmt::Result {
    f.write_str("'")?;
    for letter in term.chars() {
        match letter {
            '\'' => f.write_str("''")?,
            '\\' => f.write_str("\\\\")?,
            letter => write!(f, "{letter}")?,
        }
    }
    f.write_str("'")
}

impl fmt::Display for Vector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (number, (term, positions)) in self.terms.iter().enumerate() {
            if number > 0 {
                f.write_str(" ")?;
            }
            write_term(f, term)?;
            for (number, position) in positions.iter().enumerate() {
                f.write_str(if number == 0 { ":" } else { "," })?;
                write!(f, "{position}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn english(text: &str) -> String {
        Vector::of(Config::English, text).to_string()
    }

    #[test]
    fn a_text_becomes_its_terms_with_positions() {
        // As PostgreSQL 17 returns them.
        assert_eq!(english("The Fat Rats"), "'fat':2 'rat':3");
        assert_eq!(
            english("a fat cat sat on a mat and ate a fat rat"),
            "'ate':9 'cat':3 'fat':2,11 'mat':7 'rat':12 'sat':4"
        );
        assert_eq!(english("3.14 caf\u{e9}s"), "'3.14':1 'caf\u{e9}':2");
        assert_eq!(english(""), "");
        assert_eq!(english("the and of"), "");
        let simple = Vector::of(Config::Simple, "The Fat Rats").to_string();
        assert_eq!(simple, "'fat':2 'rats':3 'the':1");
    }

    #[test]
    fn positions_have_limits() {
        let long = "x ".repeat(20_000) + "last";
        let vector = Vector::of(Config::Simple, &long);
        assert_eq!(vector.length(), 20_001);
        assert_eq!(vector.positions("x").unwrap().len(), MAX_POSITIONS);
        assert_eq!(vector.positions("last").unwrap(), [MAX_POSITION]);
    }

    #[test]
    fn what_is_written_can_be_read() {
        for text in ["", "'fat':2 'rat':3", "'a''b':1,5 'c\\\\d':2", "'x'"] {
            assert_eq!(Vector::parse(text).unwrap().to_string(), text);
        }
        let vector = Vector::parse("  b:2  a:3,1D 'c d'  ").unwrap();
        assert_eq!(vector.to_string(), "'a':1,3 'b':2 'c d'");
        assert_eq!(vector.length(), 3);
    }

    #[test]
    fn a_wrong_vector_is_an_error() {
        for text in ["a:", "a:0", "a:x", "'a", "a:1x", "':1", "a:1,"] {
            assert!(Vector::parse(text).is_err(), "{text}");
        }
        let weight = Vector::parse("a:1A");
        assert!(matches!(weight, Err(Error::Unsupported(_))));
    }

    #[test]
    fn terms_are_found_by_their_start() {
        let vector = Vector::parse("car:1 cart:2 cat:3 dog:4").unwrap();
        let found: Vec<_> = vector.starting_with("car").map(|(term, _)| term).collect();
        assert_eq!(found, ["car", "cart"]);
        assert_eq!(vector.starting_with("x").count(), 0);
    }
}
