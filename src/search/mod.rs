//! Full-text search: finds the documents that have some words, whatever form the words have
//! there. See `docs/internals/06-full-text-search.md`.
//!
//! This knows nothing of tables, trees or SQL. It turns a text into terms, and says whether
//! the terms of a document match a query.
//!
//! ```text
//! "The Fat Rats"   -> words      The | Fat | Rats        see `words`
//!                  -> terms      fat at 2, rat at 3      lower case, no "the", no ending
//! ```
//!
//! How a word becomes a term is the choice of a [`Config`], and a query must make its terms
//! as the documents made theirs.

mod headline;
mod query;
mod rank;
mod stem;
mod vector;
mod words;

pub use headline::{Options, headline};
pub use query::{Lookup, Query};
pub use rank::rank;
pub use vector::Vector;

/// A number that changes when the same text gets other terms than before, because the
/// rules for words changed. An index says which rules made its entries, as a query with
/// other rules would not find them.
pub const RULES: u32 = 1;

/// Words that are longer are not terms. No one searches for them, and a key has a limit.
const MAX_TERM_SIZE: usize = 255;

/// The words of English that are in nearly every text, and so help no search. This is the
/// list of PostgreSQL.
const STOP_WORDS: [&str; 127] = [
    "i",
    "me",
    "my",
    "myself",
    "we",
    "our",
    "ours",
    "ourselves",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
    "he",
    "him",
    "his",
    "himself",
    "she",
    "her",
    "hers",
    "herself",
    "it",
    "its",
    "itself",
    "they",
    "them",
    "their",
    "theirs",
    "themselves",
    "what",
    "which",
    "who",
    "whom",
    "this",
    "that",
    "these",
    "those",
    "am",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "have",
    "has",
    "had",
    "having",
    "do",
    "does",
    "did",
    "doing",
    "a",
    "an",
    "the",
    "and",
    "but",
    "if",
    "or",
    "because",
    "as",
    "until",
    "while",
    "of",
    "at",
    "by",
    "for",
    "with",
    "about",
    "against",
    "between",
    "into",
    "through",
    "during",
    "before",
    "after",
    "above",
    "below",
    "to",
    "from",
    "up",
    "down",
    "in",
    "out",
    "on",
    "off",
    "over",
    "under",
    "again",
    "further",
    "then",
    "once",
    "here",
    "there",
    "when",
    "where",
    "why",
    "how",
    "all",
    "any",
    "both",
    "each",
    "few",
    "more",
    "most",
    "other",
    "some",
    "such",
    "no",
    "nor",
    "not",
    "only",
    "own",
    "same",
    "so",
    "than",
    "too",
    "very",
    "s",
    "t",
    "can",
    "will",
    "just",
    "don",
    "should",
    "now",
];

/// How words become terms. The names are those of PostgreSQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Config {
    /// Every word, in lower case.
    Simple,
    /// Without the most common words, and without endings: "running" and "runs" are "run".
    English,
}

impl Config {
    /// What a function uses that is not told which one.
    pub const DEFAULT: Self = Self::English;

    /// Returns the configuration with this name, as PostgreSQL knows it.
    pub fn named(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        match name.strip_prefix("pg_catalog.").unwrap_or(&name) {
            "simple" => Some(Self::Simple),
            "english" => Some(Self::English),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::English => "english",
        }
    }

    /// These numbers are stored, so they must never change.
    pub fn code(self) -> i64 {
        match self {
            Self::Simple => 1,
            Self::English => 2,
        }
    }

    pub fn from_code(code: i64) -> Option<Self> {
        [Self::Simple, Self::English]
            .into_iter()
            .find(|each| each.code() == code)
    }

    /// Returns the term of a word, or nothing for a word that is left out.
    pub fn term(self, word: &str) -> Option<String> {
        let word = word.to_lowercase();
        if word.len() > MAX_TERM_SIZE {
            return None;
        }
        match self {
            Self::Simple => Some(word),
            Self::English if STOP_WORDS.contains(&word.as_str()) => None,
            // A word with a digit is a number or a code, and has no ending.
            Self::English if word.contains(|letter: char| letter.is_numeric()) => Some(word),
            Self::English => Some(stem::stem(&word)).filter(|stem| !stem.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_has_the_names_of_postgresql() {
        assert_eq!(Config::named("english"), Some(Config::English));
        assert_eq!(Config::named("pg_catalog.Simple"), Some(Config::Simple));
        assert_eq!(Config::named("german"), None);
        for config in [Config::Simple, Config::English] {
            assert_eq!(Config::named(config.name()), Some(config));
            assert_eq!(Config::from_code(config.code()), Some(config));
        }
        assert_eq!(Config::from_code(0), None);
    }

    #[test]
    fn a_word_becomes_a_term() {
        assert_eq!(Config::English.term("Running").as_deref(), Some("run"));
        assert_eq!(Config::English.term("The"), None);
        assert_eq!(Config::English.term("B2B").as_deref(), Some("b2b"));
        assert_eq!(Config::Simple.term("The").as_deref(), Some("the"));
        assert_eq!(Config::Simple.term(&"x".repeat(300)), None);
        assert!(Config::Simple.term(&"x".repeat(255)).is_some());
    }
}
